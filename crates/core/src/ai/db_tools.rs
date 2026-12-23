//! AI 自己查数据用的三个工具:列出表、查看表结构、执行只读查询。
//!
//! 只读查询两道关:静态判定必须是只读语句([`is_read_only`]),再在数据库强制只读的会话里执行
//! (PG / MySQL 服务端限时)。写操作不提供工具:模型只能在回复里以 SQL 代码块给出,
//! 由用户在卡片上确认后执行。

use crate::ai::agent::{ToolFuture, ToolOutput, ToolRunner, ToolSpec};
use crate::core::connection::DbKind;
use crate::pg::client::QueryResult;
use crate::service;
use crate::sql::risk::is_read_only;
use crate::AppState;
use regex::Regex;
use std::sync::LazyLock;
use rust_i18n::t;
use serde_json::{json, Value};

/// 查询结果最多带回界面的行数。
pub const UI_ROWS: u32 = 200;
/// 交给模型的行数上限。
const MODEL_ROWS: usize = 50;
/// 交给模型的文本总长上限(字符)。
const MODEL_CHARS: usize = 6000;
/// 单个单元格交给模型的长度上限。
const CELL_CHARS: usize = 200;
/// 单条查询的服务端限时。
const QUERY_TIMEOUT_MS: u32 = 30_000;
/// 表清单交给模型的上限。
const MAX_TABLES: usize = 500;

pub const LIST_TABLES: &str = "list_tables";
pub const DESCRIBE_TABLE: &str = "describe_table";
pub const RUN_QUERY: &str = "run_query";

/// 工具定义(说明用英文:各家模型对英文工具说明最稳)。
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: LIST_TABLES.into(),
            description: "List all tables (and views) in the current database.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        ToolSpec {
            name: DESCRIBE_TABLE.into(),
            description: "Show the columns (name, type, nullable, primary key, default, comment) and indexes of one table.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "table": { "type": "string", "description": "Table name" } },
                "required": ["table"],
            }),
        },
        ToolSpec {
            name: RUN_QUERY.into(),
            description: format!(
                "Run ONE read-only SQL statement (SELECT / WITH … SELECT / SHOW / EXPLAIN without ANALYZE) and get the rows back. \
                 The session is read-only: INSERT, UPDATE, DELETE, DDL and other writes are rejected. \
                 At most {MODEL_ROWS} rows are returned to you; use aggregates, WHERE and LIMIT to keep results small. \
                 To change data, do not use this tool: write the statement in a ```sql code block in your reply for the user to confirm."
            ),
            parameters: json!({
                "type": "object",
                "properties": { "sql": { "type": "string", "description": "A single read-only SQL statement" } },
                "required": ["sql"],
            }),
        },
    ]
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// 查询结果 → 给模型的文本:制表符分隔,行数与总长都有上限,超出注明。
pub fn result_for_model(r: &QueryResult, capped: bool) -> String {
    if r.columns.is_empty() {
        return format!("OK, {} rows affected", r.affected.unwrap_or(0));
    }
    let mut out = format!("{} row(s){}\n", r.rows.len(), if capped { " or more (capped)" } else { "" });
    out.push_str(&r.columns.join("\t"));
    let mut shown = 0;
    for row in &r.rows {
        let line: Vec<String> = row.iter().map(|c| c.as_deref().map(|v| cut(v, CELL_CHARS)).unwrap_or_else(|| "NULL".into())).collect();
        let line = line.join("\t");
        if shown >= MODEL_ROWS || out.len() + line.len() > MODEL_CHARS {
            out.push_str(&format!("\n… {} more row(s) not shown", r.rows.len() - shown));
            break;
        }
        out.push('\n');
        out.push_str(&line);
        shown += 1;
    }
    out
}

/// 在某个连接上执行工具。
pub struct DbTools<'a> {
    pub state: &'a AppState,
    pub kind: DbKind,
    pub id: String,
    /// 能否读数据(run_query)。生产库在设置未允许时为 false:只给表结构,数据不发给服务商。
    pub allow_data: bool,
    /// 查询走辅助会话(PG):不碰用户编辑器的会话与未提交事务。外部 AI 客户端(MCP)用。
    pub aux_session: bool,
}

/// 按是否允许读数据给出工具:不允许时不提供 run_query。
pub fn specs_for(allow_data: bool) -> Vec<ToolSpec> {
    specs().into_iter().filter(|s| allow_data || s.name != RUN_QUERY).collect()
}

fn fail(msg: String) -> ToolOutput {
    ToolOutput {
        for_model: format!("Error: {msg}"),
        ok: false,
        summary: msg.clone(),
        detail: json!({ "error": msg }),
    }
}

impl DbTools<'_> {
    async fn list_tables(&self) -> ToolOutput {
        match service::list_objects(self.state, &self.kind, &self.id).await {
            Ok(names) => ToolOutput {
                for_model: if names.is_empty() {
                    "(no tables)".into()
                } else {
                    let mut s = names.iter().take(MAX_TABLES).cloned().collect::<Vec<_>>().join("\n");
                    if names.len() > MAX_TABLES {
                        s.push_str(&format!("\n… {} more", names.len() - MAX_TABLES));
                    }
                    s
                },
                ok: true,
                summary: t!("ai.tool.tables", n = names.len()).to_string(),
                detail: json!({ "tables": names }),
            },
            Err(e) => fail(e.display()),
        }
    }

    async fn describe_table(&self, args: &Value) -> ToolOutput {
        let Some(table) = args.get("table").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
            return fail(t!("ai.tool.missing_arg", arg = "table").to_string());
        };
        match service::table_detail(self.state, &self.kind, &self.id, table).await {
            Ok(d) => {
                let mut s = format!("Table {table}\nColumns:");
                for c in &d.columns {
                    s.push_str(&format!(
                        "\n- {} {}{}{}{}{}",
                        c.name,
                        c.data_type,
                        if c.is_pk { " PRIMARY KEY" } else { "" },
                        if c.not_null { " NOT NULL" } else { "" },
                        c.default.as_deref().map(|v| format!(" DEFAULT {v}")).unwrap_or_default(),
                        c.comment.as_deref().filter(|v| !v.is_empty()).map(|v| format!(" -- {v}")).unwrap_or_default(),
                    ));
                }
                if !d.indexes.is_empty() {
                    s.push_str("\nIndexes:");
                    for i in &d.indexes {
                        s.push_str(&format!(
                            "\n- {} ({}){}",
                            i.name,
                            i.columns,
                            if i.is_primary { " PRIMARY" } else if i.is_unique { " UNIQUE" } else { "" }
                        ));
                    }
                }
                ToolOutput {
                    for_model: s,
                    ok: true,
                    summary: t!("ai.tool.columns", table = table, n = d.columns.len()).to_string(),
                    detail: json!({ "table": table, "columns": d.columns, "indexes": d.indexes }),
                }
            }
            Err(e) => fail(e.display()),
        }
    }

    async fn run_query(&self, args: &Value) -> ToolOutput {
        let Some(sql) = args.get("sql").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
            return fail(t!("ai.tool.missing_arg", arg = "sql").to_string());
        };
        let sql = sql.trim_end_matches(';').trim();
        // 辅助会话(MCP)另放行带引号标识符的单条 SELECT:写入由数据库只读会话拒绝
        let read = if self.aux_session { crate::sql::risk::is_single_read(sql) } else { is_read_only(sql) };
        if !read {
            let msg = t!("ai.tool.not_read_only").to_string();
            return ToolOutput {
                for_model: "Error: run_query only accepts a single read-only statement. To change data, put the SQL in a ```sql code block in your reply so the user can review and run it.".into(),
                ok: false,
                summary: msg.clone(),
                detail: json!({ "sql": sql, "error": msg }),
            };
        }
        let result = if self.aux_session {
            service::query_meta_read_only_timeout(self.state, &self.kind, &self.id, sql, UI_ROWS, QUERY_TIMEOUT_MS).await
        } else {
            service::query_read_only_timeout(self.state, &self.kind, &self.id, sql, UI_ROWS, QUERY_TIMEOUT_MS).await
        };
        match result {
            Ok(mut r) => {
                let capped = r.rows.len() as u32 >= UI_ROWS;
                // 敏感列在交给模型(以及界面上的工具结果)之前遮罩:在 core 里强制,不依赖界面
                let policy = crate::mask::policy(self.state, &self.id);
                let table = crate::mask::source_table(sql);
                let masked = policy.mask_result(table.as_deref(), &r.columns, &mut r.rows);
                let mut for_model = result_for_model(&r, capped);
                if masked {
                    for_model.push_str("\n(Some columns are masked by the user's privacy settings; do not try to recover or guess the original values.)");
                }
                ToolOutput {
                    for_model,
                    ok: true,
                    summary: if capped {
                        t!("ai.tool.rows_capped", n = r.rows.len()).to_string()
                    } else {
                        t!("ai.tool.rows", n = r.rows.len()).to_string()
                    },
                    detail: json!({ "sql": sql, "columns": r.columns, "rows": r.rows, "capped": capped, "masked": masked }),
                }
            }
            Err(e) => {
                let msg = e.display();
                // 开着遮罩时,报错里带出的数据值(类型转换失败的原值、唯一键冲突的 Key (…)=(…))
                // 不交给模型:摘要也会进对话历史,一并去掉;界面上的详情保留原文
                let told = if crate::mask::policy(self.state, &self.id).enabled { redact_error(&msg, sql) } else { msg.clone() };
                ToolOutput {
                    for_model: format!("Error: {told}"),
                    ok: false,
                    summary: told,
                    detail: json!({ "sql": sql, "error": msg }),
                }
            }
        }
    }
}

/// 去掉报错里可能是数据值的部分,给模型看:引号里的内容除非在 SQL 里原样出现过(表名、列名、
/// 语句里的字面量)都换成 `…`;值里可能带引号或换行,所以从这个引号一直换到同种引号最后一次出现处
/// (没有就到结尾)。`Key (email)=(alice@x.com)` 这类括号里的键值也换掉。最后只留第一行
/// (DETAIL / HINT 常带整行数据)。
pub fn redact_error(msg: &str, sql: &str) -> String {
    /// `word` 在 SQL 里作为完整的词出现(前后不是字母、数字、下划线):短值碰巧是某个词的一部分时不算
    fn appears_as_word(sql: &str, word: &str) -> bool {
        let ident = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        !word.is_empty()
            && sql.match_indices(word).any(|(at, _)| {
                !ident(sql[..at].chars().next_back()) && !ident(sql[at + word.len()..].chars().next())
            })
    }
    static KEY_VALUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\)=\(.*").unwrap());
    let msg = KEY_VALUE.replace_all(msg, ")=(…)");
    let bytes = msg.as_bytes();
    let mut out = String::new();
    let (mut i, mut last) = (0, 0);
    while i < bytes.len() {
        let q = bytes[i];
        if !matches!(q, b'"' | b'\'' | b'`') {
            i += 1;
            continue;
        }
        let q = q as char;
        if let Some(close) = msg[i + 1..].find(q).map(|j| i + 1 + j) {
            let inner = &msg[i + 1..close];
            if !inner.contains('\n') && appears_as_word(sql, inner) {
                i = close + 1;
                continue;
            }
        }
        let end = msg[i + 1..].rfind(q).map_or(msg.len(), |j| i + 1 + j + 1);
        out.push_str(&msg[last..i]);
        out.extend([q, '…', q]);
        (i, last) = (end, end);
    }
    out.push_str(&msg[last..]);
    out.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_end().to_string()
}

impl ToolRunner for DbTools<'_> {
    fn run<'a>(&'a self, name: &'a str, args: &'a Value) -> ToolFuture<'a> {
        Box::pin(async move {
            match name {
                LIST_TABLES => self.list_tables().await,
                DESCRIBE_TABLE => self.describe_table(args).await,
                RUN_QUERY if !self.allow_data => fail(t!("ai.tool.prod_data_off").to_string()),
                RUN_QUERY => self.run_query(args).await,
                other => fail(t!("ai.tool.unknown", name = other).to_string()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_error_hides_values() {
        let sql = "SELECT CAST(email AS integer) FROM users";
        assert_eq!(
            redact_error("invalid input syntax for type integer: \"alice@x.com\"", sql),
            "invalid input syntax for type integer: \"…\""
        );
        let dup = "duplicate key value violates unique constraint \"users_email_key\"\nDETAIL: Key (email)=(alice@x.com) already exists.";
        assert_eq!(redact_error(dup, "INSERT INTO users_email_key"), "duplicate key value violates unique constraint \"users_email_key\"");
        assert_eq!(redact_error("Key (email)=(a@b.c) conflicts", "x"), "Key (email)=(…)");
        // SQL 里出现过的名字保留,模型还能据此改写语句
        assert_eq!(redact_error("column \"nme\" does not exist", "SELECT nme FROM t"), "column \"nme\" does not exist");
        assert_eq!(redact_error("Duplicate entry 'bob' for key 'PRIMARY'", "INSERT"), "Duplicate entry '…'");
        // 值里带换行、带引号:整段换掉,不留尾巴
        assert_eq!(redact_error("invalid input syntax for type integer: \"张三\n北京路1号\"", "SELECT 1"), "invalid input syntax for type integer: \"…\"");
        assert_eq!(redact_error("invalid input syntax for type integer: \"12\" Main St\"", "SELECT 1"), "invalid input syntax for type integer: \"…\"");
        assert_eq!(redact_error("bad value: \"unterminated", "SELECT 1"), "bad value: \"…\"");
        // 值只是 SQL 里某个词的一部分:照样去掉
        assert_eq!(redact_error("invalid input syntax for type integer: \"Li\"", "SELECT CAST(name AS integer) FROM Lists"), "invalid input syntax for type integer: \"…\"");
    }

    fn result(rows: usize, width: usize) -> QueryResult {
        QueryResult {
            columns: vec!["id".into(), "name".into()],
            rows: (0..rows).map(|i| vec![Some(i.to_string()), Some("x".repeat(width))]).collect(),
            affected: None,
        }
    }

    #[test]
    fn small_results_are_complete() {
        let s = result_for_model(&result(3, 4), false);
        assert!(s.starts_with("3 row(s)\nid\tname\n0\txxxx"));
        assert!(!s.contains("more row"));
    }

    #[test]
    fn rows_and_size_are_capped() {
        let s = result_for_model(&result(120, 4), false);
        assert!(s.contains("… 70 more row(s) not shown"), "{s}");
        let s = result_for_model(&result(40, 500), true);
        assert!(s.len() < MODEL_CHARS + 400, "{}", s.len());
        assert!(s.contains("more row(s) not shown"));
        assert!(s.starts_with("40 row(s) or more (capped)"));
        // 单元格截断
        assert!(!s.contains(&"x".repeat(CELL_CHARS + 1)));
    }

    #[test]
    fn statements_without_columns_report_affected() {
        let r = QueryResult { columns: vec![], rows: vec![], affected: Some(2) };
        assert_eq!(result_for_model(&r, false), "OK, 2 rows affected");
    }

    #[test]
    fn data_off_hides_and_refuses_run_query() {
        let names: Vec<_> = specs_for(false).into_iter().map(|s| s.name).collect();
        assert_eq!(names, [LIST_TABLES, DESCRIBE_TABLE]);
        assert_eq!(specs_for(true).len(), 3);
        // 模型硬调也拒绝,不碰数据库
        let dir = std::env::temp_dir().join(format!("datum-dbtools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState::new(dir.clone());
        let tools = DbTools { state: &st, kind: DbKind::Sqlite, id: "nope".into(), allow_data: false, aux_session: false };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let out = rt.block_on(tools.run(RUN_QUERY, &json!({ "sql": "SELECT 1" })));
        assert!(!out.ok);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn specs_are_well_formed() {
        let s = specs();
        assert_eq!(s.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), [LIST_TABLES, DESCRIBE_TABLE, RUN_QUERY]);
        assert!(s.iter().all(|t| t.parameters["type"] == "object"));
    }
}
