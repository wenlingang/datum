//! SQL 文本工具:格式化、拆语句、风险检查、拼分页 SQL 等(纯计算,同步)。

use crate::runtime::{from, spawn};
use datum_core::core::connection::DbKind;
use datum_core::sql::risk::{self, RiskFinding, RiskLevel};
use datum_core::sql::{Dialect, build, format, stmt};
use nsh_core::JsonValue;
use nsh_core::prelude::*;

fn dialect(kind: &str) -> Result<Dialect, String> {
    let k: DbKind = from(JsonValue::String(kind.to_string()), "kind")?;
    Dialect::from_kind(&k).ok_or_else(|| format!("{kind} 没有 SQL 方言"))
}

/// 切分语句用的方言:没有 SQL 方言的(Redis)按 PG,切分不会因此报错。
fn dialect_or_pg(kind: &str) -> Dialect {
    dialect(kind).unwrap_or(Dialect::Pg)
}

/// 一条风险命中 → `{ sql, level: "danger" | "warning", kind, object }`。
fn finding_json(f: RiskFinding) -> serde_json::Map<String, JsonValue> {
    let v = serde_json::json!({
        "sql": f.sql,
        "level": match f.level {
            RiskLevel::Danger => "danger",
            RiskLevel::Warning => "warning",
        },
        "kind": f.kind,
        "object": f.object,
    });
    match v {
        JsonValue::Object(m) => m,
        _ => unreachable!(),
    }
}

/// 风险检查结果 → `[{ sql, level, kind, object }]`。
pub(crate) fn findings_json(findings: Vec<RiskFinding>) -> JsonValue {
    JsonValue::Array(findings.into_iter().map(|f| JsonValue::Object(finding_json(f))).collect())
}

/// 风险检查;`strict` 见 `Sql.analyze`。
fn review(doc: &str, strict: bool) -> JsonValue {
    findings_json(if strict { risk::analyze_sql_strict(doc) } else { risk::analyze_sql(doc) })
}

/// 同 [`review`],每条另带 `schemaChange` / `assessOnly`(见 `Sql.analyzeMysql`)。
fn review_mysql(doc: &str, strict: bool) -> JsonValue {
    JsonValue::Array(
        risk::analyze_sql_mysql(doc, strict)
            .into_iter()
            .map(|m| {
                let mut o = finding_json(m.finding);
                o.insert("schemaChange".into(), m.schema_change.into());
                o.insert("assessOnly".into(), m.assess_only.into());
                JsonValue::Object(o)
            })
            .collect(),
    )
}

/// SQL 文本工具。
#[module]
pub struct Sql;

#[module]
impl Sql {
    /// 格式化 SQL。
    pub fn format(sql: String) -> String {
        format::format_sql(&sql)
    }

    /// 把文档拆成语句(去掉空语句)。
    pub fn statements(doc: String, kind: String) -> Vec<String> {
        stmt::statements(&doc, dialect_or_pg(&kind))
    }

    /// 光标(字符偏移)所在的语句。
    pub fn current_statement(doc: String, caret: u32, kind: String) -> String {
        // TSX 给的是 UTF-16 偏移,core 要字节偏移
        let byte = utf16_to_byte(&doc, caret as usize);
        stmt::current_statement(&doc, byte, dialect_or_pg(&kind))
    }

    /// 是否为返回结果集的查询语句。
    pub fn is_query(sql: String) -> bool {
        stmt::is_query(&sql)
    }

    /// 是否整段只读(免确认执行的前提)。
    pub fn is_read_only(doc: String) -> bool {
        risk::is_read_only(&doc)
    }

    /// 一条 Redis 命令会不会改数据(写操作记录只记写命令;认不出的按会写处理)。
    pub fn redis_may_write(cmd: String) -> bool {
        datum_core::rds::lua::command_may_write(&cmd)
    }

    /// SQL 风险检查:破坏性语句清单。`strict`(prod 连接)时带 WHERE 的 UPDATE / DELETE 也列出。
    pub fn analyze(doc: String, strict: bool) -> JsonValue {
        review(&doc, strict)
    }

    /// MySQL 连接的风险检查:同 `analyze`,另把改表结构的语句(ALTER TABLE、CREATE / DROP INDEX … ON、
    /// OPTIMIZE TABLE)也列出,每条多带 `schemaChange`(要做锁表 / 重建评估)与 `assessOnly`
    /// (只因改表结构才列出,非 prod 连接评估为高风险时才需要确认)。
    pub fn analyze_mysql(doc: String, strict: bool) -> JsonValue {
        review_mysql(&doc, strict)
    }

    /// 整份脚本从严审查(导入到 prod 前),在后台线程上算:几万条语句时不冻住界面。
    /// `mysql` 时同 `analyze_mysql`,否则同 `analyze`。
    pub async fn review_script(doc: String, mysql: bool) -> Result<JsonValue, String> {
        spawn(async move { if mysql { review_mysql(&doc, true) } else { review(&doc, true) } }).await
    }

    /// Redis 命令风险检查。`strict`(prod 连接)时可能写入的命令也列出。
    pub fn analyze_redis(cmd: String, strict: bool) -> JsonValue {
        findings_json(risk::analyze_redis(&cmd, strict))
    }

    /// Lua 脚本的静态检查:`{ commands, writes, dangerous, unknown, dynamic, mayWrite }`。
    pub fn analyze_lua(script: String) -> JsonValue {
        serde_json::to_value(datum_core::rds::lua::analyze(&script)).unwrap_or(JsonValue::Null)
    }

    /// KEYS 的集群槽:`{ slots: [{ key, slot }], same }`。
    pub fn key_slots(keys: Vec<String>) -> JsonValue {
        serde_json::to_value(datum_core::rds::lua::check_slots(&keys)).unwrap_or(JsonValue::Null)
    }

    /// 带方言转义的标识符。
    pub fn ident(name: String, kind: String) -> Result<String, String> {
        Ok(build::ident(&name, dialect(&kind)?))
    }

    /// 带方言转义的字符串字面量。
    pub fn literal(value: String, kind: String) -> Result<String, String> {
        Ok(build::literal(&value, dialect(&kind)?))
    }

    /// 分页浏览一张表的 SQL;`sort_col` 给定时按它排序。
    pub fn page_sql(
        table: String,
        page: u32,
        page_size: u32,
        kind: String,
        sort_col: Option<String>,
        descending: Option<bool>,
    ) -> Result<String, String> {
        let d = dialect(&kind)?;
        let sort = sort_col
            .as_deref()
            .map(|c| (c, descending.unwrap_or(false)));
        Ok(build::page_sql(&table, page as usize, page_size as usize, d, sort))
    }

    /// SQL 里的 `:name` 参数(去重,按第一次出现的顺序)。
    pub fn find_params(sql: String) -> Vec<String> {
        datum_core::sql::params::find_params(&sql)
    }

    /// 代入参数值:`values` 为 `{ 名字: 值 }`;数字原样、NULL 为空值,其余写成转义后的字符串。
    pub fn bind_params(sql: String, values: JsonValue, kind: String) -> Result<String, String> {
        let d = dialect(&kind)?;
        let values: std::collections::HashMap<String, String> = from(values, "values")?;
        Ok(datum_core::sql::params::bind_params(&sql, &values, d))
    }

    /// 从 SQL 里猜主表名(结果集可编辑、导出 INSERT 用)。
    pub fn guess_table_name(sql: String) -> Option<String> {
        build::guess_table_name(&sql)
    }
}

/// UTF-16 偏移 → 字节偏移(越界时取末尾)。
pub(crate) fn utf16_to_byte(s: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (byte, ch) in s.char_indices() {
        if units >= utf16 {
            return byte;
        }
        units += ch.len_utf16();
    }
    s.len()
}
