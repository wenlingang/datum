//! 编辑器补全的纯逻辑:给定文本、光标(字节偏移)与 schema,算出候选项与替换范围。
//! UI 层把结果转换成编辑器的补全菜单项。

use crate::json::PathSeg;
use crate::schema::{ColumnsByTable, ForeignKey};
use crate::sql::build;
use crate::sql::Dialect;
use crate::sql::stmt::{current_statement, split_statements};
use regex::Regex;
use rust_i18n::t;
use std::ops::Range;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Keyword,
    Table,
    Column,
    /// 现成的整段文本(子句模板、JOIN 条件),原样插入
    Snippet,
    /// LSP 代码片段(`${1:默认}`、`${1|a,b|}`、`$0`),编辑器展开占位符、Tab 在其间跳
    Template,
    Command,
    Key,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub label: String,
    pub detail: String,
    pub kind: ItemKind,
    /// 实际插入的文本(缺省同 label)
    pub insert: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completions {
    /// 被替换的字节范围(光标前已输入的词)
    pub replace: Range<usize>,
    pub items: Vec<Item>,
}

const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "ON",
    "USING",
    "GROUP",
    "BY",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "AS",
    "DISTINCT",
    "ALL",
    "ANY",
    "SOME",
    "CREATE",
    "TABLE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "VIEW",
    "INDEX",
    "UNIQUE",
    "PRIMARY",
    "KEY",
    "FOREIGN",
    "REFERENCES",
    "CONSTRAINT",
    "DEFAULT",
    "CHECK",
    "LIKE",
    "ILIKE",
    "IN",
    "BETWEEN",
    "IS",
    "EXISTS",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "ASC",
    "DESC",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "WITH",
    "RETURNING",
    "CAST",
    "COALESCE",
    "NULLS",
    "FIRST",
    "LAST",
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "NOW",
    "EXPLAIN",
    "ANALYZE",
    "SHOW",
    "DATABASE",
    "SCHEMA",
    "COLUMN",
    "ADD",
    "RENAME",
    "TO",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "TRUE",
    "FALSE",
    "INTEGER",
    "BIGINT",
    "VARCHAR",
    "TEXT",
    "BOOLEAN",
    "TIMESTAMP",
    "DATE",
    "NUMERIC",
    "SERIAL",
    "AUTO_INCREMENT",
    "COMMENT",
    "PRAGMA",
    "IF",
    "REPLACE",
];

/// 输入边界字符时会被自动转成大写的关键字(与原版编辑器一致的较小集合)。
const UPPER_ON_BOUNDARY: &[&str] = &[
    "select",
    "from",
    "where",
    "insert",
    "into",
    "values",
    "update",
    "set",
    "delete",
    "join",
    "left",
    "right",
    "inner",
    "outer",
    "full",
    "cross",
    "on",
    "using",
    "group",
    "by",
    "order",
    "having",
    "limit",
    "offset",
    "fetch",
    "and",
    "or",
    "not",
    "null",
    "as",
    "distinct",
    "all",
    "any",
    "some",
    "create",
    "table",
    "alter",
    "drop",
    "truncate",
    "view",
    "index",
    "unique",
    "primary",
    "key",
    "foreign",
    "references",
    "constraint",
    "default",
    "check",
    "like",
    "ilike",
    "in",
    "between",
    "is",
    "exists",
    "union",
    "intersect",
    "except",
    "asc",
    "desc",
    "case",
    "when",
    "then",
    "else",
    "end",
    "with",
    "returning",
    "cast",
    "coalesce",
    "nulls",
    "first",
    "last",
];

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// 光标前的标识符前缀起点。
fn word_start(text: &str, offset: usize) -> usize {
    let bytes = text.as_bytes();
    let mut start = offset;
    while start > 0 && is_word_byte(bytes[start - 1]) {
        start -= 1;
    }
    start
}

/// 输入边界字符(空白 , ; ( ))后,若紧邻前面的词是 SQL 关键字且非全大写,返回要替换的范围与大写文本。
/// `offset` 为边界字符之后的光标位置。
pub fn uppercase_keyword_before(text: &str, offset: usize) -> Option<(Range<usize>, String)> {
    let bytes = text.as_bytes();
    if offset == 0 || offset > bytes.len() {
        return None;
    }
    let boundary = bytes[offset - 1];
    if !(boundary.is_ascii_whitespace() || matches!(boundary, b',' | b';' | b'(' | b')')) {
        return None;
    }
    let end = offset - 1;
    let start = word_start(text, end);
    if start == end {
        return None;
    }
    // 处于字符串或行注释中时不改写
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_before = &text[line_start..start];
    if line_before.contains("--") || line_before.matches('\'').count() % 2 == 1 {
        return None;
    }
    let word = &text[start..end];
    let upper = word.to_ascii_uppercase();
    (UPPER_ON_BOUNDARY.contains(&word.to_ascii_lowercase().as_str()) && word != upper)
        .then_some((start..end, upper))
}

static EAGER_TABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(from|join|into|update|table)\s+$").unwrap());
static EAGER_COLUMN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(select|where|and|or|on|set|having|by)\s+$").unwrap());
static TABLE_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:from|join|update|into)\s+(?:\w+\.)?(?:"([^"]+)"|`([^`]+)`|(\w+))(?:\s+(?:as\s+)?(\w+))?"#).unwrap()
});
static AFTER_KEYWORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^a-zA-Z])([a-zA-Z]+)\s+$").unwrap());

const NOT_ALIAS: &[&str] = &[
    "where",
    "join",
    "left",
    "right",
    "inner",
    "outer",
    "on",
    "group",
    "order",
    "limit",
    "set",
    "values",
    "using",
    "cross",
    "full",
    "natural",
    "having",
    "union",
    "select",
    "offset",
    "returning",
];

/// 解析语句中被引用的表及其别名:返回 (表名(对齐到已知大小写), 别名)。
fn table_refs(stmt: &str, columns: &ColumnsByTable) -> Vec<(String, Option<String>)> {
    let mut refs: Vec<(String, Option<String>)> = Vec::new();
    for caps in TABLE_REF.captures_iter(stmt) {
        let raw = caps
            .get(1)
            .or(caps.get(2))
            .or(caps.get(3))
            .unwrap()
            .as_str();
        let known = if columns.contains_key(raw) {
            Some(raw.to_string())
        } else {
            columns
                .keys()
                .find(|k| k.eq_ignore_ascii_case(raw))
                .cloned()
        };
        let Some(table) = known else { continue };
        let alias = caps
            .get(4)
            .map(|m| m.as_str().to_string())
            .filter(|a| !NOT_ALIAS.contains(&a.to_ascii_lowercase().as_str()));
        if !refs.iter().any(|(t, a)| *t == table && *a == alias) {
            refs.push((table, alias));
        }
    }
    refs
}

fn column_items(columns: &ColumnsByTable, tables: &[String], tag_source: bool) -> Vec<Item> {
    tables
        .iter()
        .flat_map(|t| {
            columns.get(t).into_iter().flatten().map(move |c| Item {
                label: c.name.clone(),
                detail: if tag_source {
                    format!("{} · {t}", c.data_type)
                } else {
                    c.data_type.clone()
                },
                kind: ItemKind::Column,
                insert: c.name.clone(),
            })
        })
        .collect()
}

fn table_items(tables: &[String]) -> Vec<Item> {
    tables
        .iter()
        .map(|t| Item {
            label: t.clone(),
            detail: t!("core.completion.table").to_string(),
            kind: ItemKind::Table,
            insert: t.clone(),
        })
        .collect()
}

fn snippet(label: &str, detail: &str, insert: &str) -> Item {
    Item {
        label: label.into(),
        detail: detail.into(),
        kind: ItemKind::Snippet,
        insert: insert.into(),
    }
}

fn filter_prefix(items: Vec<Item>, prefix: &str) -> Vec<Item> {
    if prefix.is_empty() {
        return items;
    }
    let p = prefix.to_lowercase();
    let mut starts: Vec<Item> = Vec::new();
    let mut contains: Vec<Item> = Vec::new();
    for it in items {
        let l = it.label.to_lowercase();
        if l == p {
            continue; // 已完整输入,不再建议自身
        }
        if l.starts_with(&p) {
            starts.push(it);
        } else if it.kind != ItemKind::Keyword && l.contains(&p) {
            contains.push(it);
        }
    }
    starts.extend(contains);
    starts
}

/// SQL 补全。`explicit` 为用户主动请求(不依赖前缀)。
pub fn sql_completions(
    text: &str,
    offset: usize,
    tables: &[String],
    columns: &ColumnsByTable,
    explicit: bool,
) -> Option<Completions> {
    sql_completions_with(text, offset, tables, columns, &[], explicit)
}

/// SQL 补全(带外键):`fks` 为物理外键 + 推断外键,用于 JOIN 的 `ON` 条件与关联表排序。
/// 不区分方言:与方言有关的代码片段(建表、UPSERT)不出,见 [`sql_completions_in`]。
pub fn sql_completions_with(
    text: &str,
    offset: usize,
    tables: &[String],
    columns: &ColumnsByTable,
    fks: &[ForeignKey],
    explicit: bool,
) -> Option<Completions> {
    sql_completions_in(None, text, offset, tables, columns, fks, explicit)
}

/// SQL 补全(带外键与方言):`dialect` 决定建表、UPSERT 等代码片段的写法。
pub fn sql_completions_in(
    dialect: Option<Dialect>,
    text: &str,
    offset: usize,
    tables: &[String],
    columns: &ColumnsByTable,
    fks: &[ForeignKey],
    explicit: bool,
) -> Option<Completions> {
    let offset = offset.min(text.len());
    let start = word_start(text, offset);
    let prefix = &text[start..offset];
    let before = &text[..start];

    // 字符串或行注释里不补全
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line_before = &text[line_start..start];
    if line_before.contains("--") || line_before.matches('\'').count() % 2 == 1 {
        return None;
    }

    let stmt_start = split_statements(text, dialect.unwrap_or(Dialect::Pg))
        .into_iter()
        .find(|r| offset <= r.end)
        .map_or(0, |r| r.start);
    let stmt = current_statement(text, offset, dialect.unwrap_or(Dialect::Pg));
    let stmt_before = &text[stmt_start.min(start)..start];

    // 「表.」或「别名.」→ 该表的列
    if before.ends_with('.') {
        let qual_end = before.len() - 1;
        let qual_start = word_start(text, qual_end);
        let qual = &text[qual_start..qual_end];
        let qual = qual.trim_matches(|c| c == '"' || c == '`');
        let refs = table_refs(&stmt, columns);
        let table = refs
            .iter()
            .find(|(_, a)| a.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(qual)))
            .map(|(t, _)| t.clone())
            .or_else(|| {
                columns
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(qual))
                    .cloned()
            });
        let items = table
            .map(|t| column_items(columns, &[t], false))
            .unwrap_or_default();
        let items = filter_prefix(items, prefix);
        return (!items.is_empty()).then_some(Completions {
            replace: start..offset,
            items,
        });
    }

    // 取光标前约 40 字节;起点落在多字节字符(中文)中间时往后移到字符边界
    let mut tail_start = stmt_before.len().saturating_sub(40);
    while !stmt_before.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail = &stmt_before[tail_start..];
    let tail = tail.trim_start_matches(|c: char| !c.is_ascii());

    // JOIN 表名之后:按外键给出 ON 条件
    if !fks.is_empty() {
        if let Some(items) = join_on_items(stmt_before, tail, prefix, columns, fks) {
            let items = filter_prefix(items, prefix);
            if !items.is_empty() {
                return Some(Completions { replace: start..offset, items });
            }
        }
    }

    // 表名位置:FROM/JOIN/INTO/UPDATE 后立即弹出;JOIN 后与已引用表有外键关联的表排前面
    if EAGER_TABLE.is_match(tail) {
        let mut items = table_items(tables);
        if !fks.is_empty() && JOIN_TABLE.is_match(tail) {
            let left: Vec<String> = table_refs(stmt_before, columns).into_iter().map(|(t, _)| t).collect();
            items = rank_related(items, &left, fks);
        }
        let items = filter_prefix(items, prefix);
        return (!items.is_empty()).then_some(Completions {
            replace: start..offset,
            items,
        });
    }

    let mut items: Vec<Item> = Vec::new();

    // 子句模板:刚打完 SELECT / INSERT,或 UPDATE 表名之后
    if prefix.is_empty() {
        if let Some(caps) = AFTER_KEYWORD.captures(tail) {
            match caps[1].to_ascii_lowercase().as_str() {
                "select" => {
                    items.push(snippet(
                        "* FROM",
                        &t!("core.completion.select_all"),
                        "* FROM ",
                    ));
                }
                "insert" => items.push(snippet(
                    "INTO … VALUES",
                    &t!("core.completion.insert_row"),
                    "INTO ",
                )),
                _ => {}
            }
        }
        // UPDATE 表 → SET 列 = 值 WHERE:已知表时列名做成选择占位符
        // (只认语句开头的 UPDATE,MySQL 的 `ON DUPLICATE KEY UPDATE 列 ` 不算)
        let update = UPDATE_TABLE.captures(tail).filter(|caps| {
            let at = stmt_before.len() - tail.len() + caps.get(0).map_or(0, |m| m.start());
            at_statement_start(&stmt_before[..at])
        });
        if let Some(caps) = update {
            let cols = known_table(columns, quoted_name(&caps))
                .and_then(|t| columns.get(&t))
                .filter(|cs| !cs.is_empty());
            let column = match cols {
                Some(cs) => {
                    let names: Vec<String> =
                        cs.iter().map(|c| esc_choice(&col_ident(&c.name, dialect))).collect();
                    format!("${{1|{}|}}", names.join(","))
                }
                None => "${1:column}".to_string(),
            };
            items.push(template(
                "SET … WHERE",
                &t!("core.completion.update_rows"),
                &format!("SET {column} = ${{2:value}} WHERE $0"),
            ));
        }
        // INSERT INTO 已知表 → 列清单 + 按列名占位的 VALUES
        if let Some(caps) = INSERT_TABLE.captures(tail) {
            let cols = known_table(columns, quoted_name(&caps))
                .and_then(|t| columns.get(&t))
                .filter(|cs| !cs.is_empty());
            if let Some(cs) = cols {
                let names: Vec<String> = cs.iter().map(|c| col_ident(&c.name, dialect)).collect();
                let values: Vec<String> =
                    names.iter().enumerate().map(|(i, n)| format!("${{{}:{}}}", i + 1, esc_text(n))).collect();
                let list = names.iter().map(|n| esc_text(n)).collect::<Vec<_>>().join(", ");
                items.push(template(
                    "(…) VALUES (…)",
                    &t!("core.completion.insert_row"),
                    &format!("({list}) VALUES ({})$0", values.join(", ")),
                ));
            }
        }
    }

    // 作用域内表的裸列名
    let refs = table_refs(&stmt, columns);
    let ref_tables: Vec<String> =
        refs.iter()
            .map(|(t, _)| t.clone())
            .fold(Vec::new(), |mut acc, t| {
                if !acc.contains(&t) {
                    acc.push(t);
                }
                acc
            });
    let column_position = EAGER_COLUMN.is_match(tail);
    if !ref_tables.is_empty() && (column_position || !prefix.is_empty() || explicit) {
        items.extend(column_items(columns, &ref_tables, ref_tables.len() > 1));
    }

    if prefix.is_empty() && !explicit && !column_position && items.is_empty() {
        return None;
    }
    if !prefix.is_empty() || explicit {
        items.extend(table_items(tables));
        items.extend(KEYWORDS.iter().map(|k| Item {
            label: k.to_string(),
            detail: t!("core.completion.keyword").to_string(),
            kind: ItemKind::Keyword,
            insert: k.to_string(),
        }));
        // 代码片段排在关键字之后:「sel」回车仍是 SELECT,片段要往下选
        items.extend(template_items(dialect, stmt_before, prefix, explicit));
    }
    let items = filter_prefix(items, prefix);
    (!items.is_empty()).then_some(Completions {
        replace: start..offset,
        items,
    })
}

/// 刚写完 `UPDATE 表 `:组 1/2/3 为表名(不同引号)。
static UPDATE_TABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bupdate\s+(?:\w+\.)?(?:"([^"]+)"|`([^`]+)`|(\w+))\s+$"#).unwrap()
});
/// 刚写完 `INSERT INTO 表 `:组 1/2/3 为表名(不同引号)。
static INSERT_TABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\binsert\s+into\s+(?:\w+\.)?(?:"([^"]+)"|`([^`]+)`|(\w+))\s+$"#).unwrap()
});
static HAS_FROM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bfrom\b").unwrap());

fn quoted_name<'a>(caps: &regex::Captures<'a>) -> &'a str {
    caps.get(1).or(caps.get(2)).or(caps.get(3)).map_or("", |m| m.as_str())
}

/// 对齐到 schema 里已知的表名(先精确,再不分大小写)。
fn known_table(columns: &ColumnsByTable, raw: &str) -> Option<String> {
    if columns.contains_key(raw) {
        return Some(raw.to_string());
    }
    columns.keys().find(|k| k.eq_ignore_ascii_case(raw)).cloned()
}

fn template(label: &str, detail: &str, insert: &str) -> Item {
    Item {
        label: label.into(),
        detail: detail.into(),
        kind: ItemKind::Template,
        insert: insert.into(),
    }
}

/// 片段里的普通文本:转义 `\`、`$`、`}`。
fn esc_text(s: &str) -> String {
    s.replace('\\', "\\\\").replace('$', "\\$").replace('}', "\\}")
}

/// 选择占位符 `${1|a,b|}` 里的一项:另需转义 `,` 与 `|`。
fn esc_choice(s: &str) -> String {
    esc_text(s).replace(',', "\\,").replace('|', "\\|")
}

/// 片段里的列名:普通标识符原样(与列补全一致),否则按方言加引号。
fn col_ident(name: &str, dialect: Option<Dialect>) -> String {
    let plain = name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(is_word_byte);
    if plain {
        name.to_string()
    } else {
        build::ident(name, dialect.unwrap_or(Dialect::Pg))
    }
}

/// 光标前(同一条语句内)只有空白与行注释:处在语句开头。
fn at_statement_start(stmt_before: &str) -> bool {
    stmt_before
        .lines()
        .all(|l| l.split("--").next().unwrap_or("").trim().is_empty())
}

/// 语句开头的代码片段:`(标签, LSP 片段)`。标签以语句的首个关键字开头,按前缀匹配。
/// 方言未知时不给建表、UPSERT(写法各家不同)。
fn statement_templates(dialect: Option<Dialect>) -> Vec<(&'static str, &'static str)> {
    let mut v = vec![
        ("SELECT … FROM … WHERE", "SELECT ${1:*} FROM ${2:table} WHERE $0"),
        (
            "SELECT … GROUP BY",
            "SELECT ${1:column}, COUNT(*) FROM ${2:table} GROUP BY ${1:column} ORDER BY COUNT(*) DESC$0",
        ),
        ("INSERT INTO … VALUES", "INSERT INTO ${1:table} (${2:columns}) VALUES (${3:values})$0"),
        ("UPDATE … SET … WHERE", "UPDATE ${1:table} SET ${2:column} = ${3:value} WHERE $0"),
        ("DELETE FROM … WHERE", "DELETE FROM ${1:table} WHERE $0"),
        ("WITH … AS (…) SELECT", "WITH ${1:cte} AS (\n  $2\n)\nSELECT * FROM ${1:cte}$0"),
        ("CREATE INDEX … ON", "CREATE INDEX ${1:idx_name} ON ${2:table} (${3:column})$0"),
        ("ALTER TABLE … ADD COLUMN", "ALTER TABLE ${1:table} ADD COLUMN ${2:column} ${3:type}$0"),
    ];
    match dialect {
        Some(Dialect::Pg) => v.extend([
            (
                "CREATE TABLE",
                "CREATE TABLE ${1:name} (\n  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n  ${2:column} ${3|TEXT,BIGINT,INTEGER,NUMERIC,BOOLEAN,TIMESTAMPTZ,JSONB|}$0\n)",
            ),
            (
                "INSERT … ON CONFLICT",
                "INSERT INTO ${1:table} (${2:columns}) VALUES (${3:values})\nON CONFLICT (${4:key}) DO UPDATE SET ${5:column} = EXCLUDED.${5:column}$0",
            ),
        ]),
        Some(Dialect::Mysql) => v.extend([
            (
                "CREATE TABLE",
                "CREATE TABLE ${1:name} (\n  id BIGINT AUTO_INCREMENT PRIMARY KEY,\n  ${2:column} ${3|VARCHAR(255),INT,BIGINT,TEXT,DATETIME,JSON|}$0\n)",
            ),
            (
                "INSERT … ON DUPLICATE KEY UPDATE",
                "INSERT INTO ${1:table} (${2:columns}) VALUES (${3:values})\nON DUPLICATE KEY UPDATE ${4:column} = VALUES(${4:column})$0",
            ),
        ]),
        Some(Dialect::Sqlite) => v.extend([
            (
                "CREATE TABLE",
                "CREATE TABLE ${1:name} (\n  id INTEGER PRIMARY KEY,\n  ${2:column} ${3|TEXT,INTEGER,REAL,BLOB,NUMERIC|}$0\n)",
            ),
            (
                "INSERT … ON CONFLICT",
                "INSERT INTO ${1:table} (${2:columns}) VALUES (${3:values})\nON CONFLICT (${4:key}) DO UPDATE SET ${5:column} = excluded.${5:column}$0",
            ),
        ]),
        None => {}
    }
    v
}

/// 语句中间的代码片段:JOIN(语句里已有 FROM 时)、CASE 表达式。
fn clause_templates(stmt_before: &str) -> Vec<(&'static str, &'static str)> {
    let mut v = vec![];
    if HAS_FROM.is_match(stmt_before) {
        v.push(("JOIN … ON", "JOIN ${1:table} ON $0"));
        v.push(("LEFT JOIN … ON", "LEFT JOIN ${1:table} ON $0"));
    }
    v.push(("CASE WHEN … END", "CASE WHEN ${1:condition} THEN ${2:result} ELSE ${3:NULL} END$0"));
    v
}

/// 按上下文挑代码片段,只留标签以前缀开头的:语句开头给整条语句的骨架(主动请求时空前缀也给),
/// 语句中间至少输入两个字母才给子句片段,免得一个字母就混进一堆模板。
fn template_items(dialect: Option<Dialect>, stmt_before: &str, prefix: &str, explicit: bool) -> Vec<Item> {
    let candidates = if at_statement_start(stmt_before) {
        if prefix.is_empty() && !explicit {
            return vec![];
        }
        statement_templates(dialect)
    } else {
        if prefix.len() < 2 {
            return vec![];
        }
        clause_templates(stmt_before)
    };
    let p = prefix.to_ascii_lowercase();
    candidates
        .into_iter()
        .filter(|(label, _)| label.to_ascii_lowercase().starts_with(&p))
        .map(|(label, body)| template(label, &t!("core.completion.template"), body))
        .collect()
}

static JOIN_TABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bjoin\s+$").unwrap());
/// `JOIN 表 [AS] [别名] ` 或 `… ON `:组 1/2/3 为表名(不同引号),组 4 为别名,组 5 为 ON。
static JOINED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bjoin\s+(?:\w+\.)?(?:"([^"]+)"|`([^`]+)`|(\w+))(?:\s+(?:as\s+)?(\w+))?\s+(on\s+)?$"#).unwrap()
});

/// 与左侧已引用表有外键关联的表排到前面,详情标出关联到谁。
fn rank_related(items: Vec<Item>, left: &[String], fks: &[ForeignKey]) -> Vec<Item> {
    // 候选表 → 关联到的左侧表:外键只扫一遍,每张表取第一条匹配的外键
    // (以前每个候选都扫一遍全部外键,几千张表时每敲一个字要几十毫秒)
    let left: std::collections::HashSet<&str> = left.iter().map(String::as_str).collect();
    let mut related: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for f in fks {
        if left.contains(f.ref_table.as_str()) {
            related.entry(f.table.as_str()).or_insert(f.ref_table.as_str());
        }
        if left.contains(f.table.as_str()) {
            related.entry(f.ref_table.as_str()).or_insert(f.table.as_str());
        }
    }
    let (mut hit, rest): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| related.contains_key(i.label.as_str()));
    for i in &mut hit {
        if let Some(other) = related.get(i.label.as_str()) {
            i.detail = t!("core.completion.related_to", table = other).to_string();
        }
    }
    hit.extend(rest);
    hit
}

/// 刚写完 `JOIN 表 [别名] `(或再加 `ON `)时,按外键生成连接条件。复合外键用 AND 拼成一条。
/// 左侧的表来自光标前的语句;表名 / 别名按用户写法引用。
fn join_on_items(
    stmt_before: &str,
    tail: &str,
    prefix: &str,
    columns: &ColumnsByTable,
    fks: &[ForeignKey],
) -> Option<Vec<Item>> {
    let caps = JOINED.captures(tail)?;
    let raw = caps.get(1).or(caps.get(2)).or(caps.get(3))?.as_str();
    let after_on = caps.get(5).is_some();
    let alias = caps
        .get(4)
        .map(|m| m.as_str().to_string())
        .filter(|a| !NOT_ALIAS.contains(&a.to_ascii_lowercase().as_str()));
    // 「JOIN t 」后面跟着的别名没写完时不打扰;前缀只可能是 ON 的开头
    if !after_on && !prefix.is_empty() && !"on".starts_with(&prefix.to_ascii_lowercase()) {
        return None;
    }
    let joined = columns.keys().find(|k| k.as_str() == raw || k.eq_ignore_ascii_case(raw))?.clone();
    let joined_name = alias.clone().unwrap_or_else(|| raw.to_string());
    // 左侧:JOIN 之前出现的表(排除这次 JOIN 自己)
    let join_at = stmt_before.len() - tail.len() + caps.get(0)?.start();
    let left = table_refs(&stmt_before[..join_at], columns);
    if left.is_empty() {
        return None;
    }
    let name_of = |table: &str| -> Option<String> {
        left.iter().find(|(t, _)| t == table).map(|(t, a)| a.clone().unwrap_or_else(|| t.clone()))
    };

    // (约束, 方向) → 条件列表;按出现顺序保持稳定
    let mut groups: Vec<(String, bool, Vec<String>, String)> = vec![];
    for f in fks {
        if f.ref_column.is_empty() {
            continue;
        }
        let other = |t: &str| name_of(t).filter(|o| *o != joined_name);
        let cond = if f.table == joined {
            other(&f.ref_table).map(|o| format!("{joined_name}.{} = {o}.{}", f.column, f.ref_column))
        } else {
            None
        }
        .or_else(|| {
            (f.ref_table == joined)
                .then(|| other(&f.table))
                .flatten()
                .map(|o| format!("{joined_name}.{} = {o}.{}", f.ref_column, f.column))
        });
        let Some(cond) = cond else { continue };
        let key = format!("{}|{}|{}", f.table, f.ref_table, f.constraint);
        match groups.iter_mut().find(|g| g.0 == key) {
            Some(g) => g.2.push(cond),
            None => groups.push((key, f.inferred, vec![cond], f.constraint.clone())),
        }
    }
    if groups.is_empty() {
        return None;
    }
    // 物理外键在前
    groups.sort_by_key(|g| g.1);
    let items = groups
        .into_iter()
        .map(|(_, inferred, conds, constraint)| {
            let body = conds.join(" AND ");
            let text = if after_on { body } else { format!("ON {body}") };
            let detail = if inferred {
                t!("core.completion.fk_inferred").to_string()
            } else {
                t!("core.completion.fk", name = constraint).to_string()
            };
            Item { label: text.clone(), detail, kind: ItemKind::Snippet, insert: text }
        })
        .collect();
    Some(items)
}

/// 光标处于某列的取值位置(`col = '…`、`col IN ('a', '…`):补全该列的实际取值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueContext {
    pub table: String,
    pub column: String,
    /// 被替换的字节范围:正在输入的值(含开头的引号)
    pub replace: Range<usize>,
    /// 已输入的部分(不含引号),用于过滤
    pub prefix: String,
    /// 正在引号里
    pub quoted: bool,
}

static VALUE_POS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\w+)\.)?(\w+|"[^"]+"|`[^`]+`)\s*(?:=|<>|!=|\bin\s*\((?:\s*(?:'(?:[^']|'')*'|[\w.-]+)\s*,)*)\s*('(?:[^']|'')*|[\w.-]*)$"#,
    )
    .unwrap()
});

/// 判断光标是否处在某列的取值位置;列需能对应到语句里引用的表(别名 / 表名限定,或在唯一的表里)。
pub fn value_context(text: &str, offset: usize, columns: &ColumnsByTable) -> Option<ValueContext> {
    let offset = offset.min(text.len());
    let stmt_start = split_statements(text, Dialect::Pg)
        .into_iter()
        .find(|r| offset <= r.end)
        .map_or(0, |r| r.start);
    let before = &text[stmt_start.min(offset)..offset];
    let line = &before[before.rfind('\n').map_or(0, |i| i + 1)..];
    if line.contains("--") {
        return None;
    }
    let caps = VALUE_POS.captures(before)?;
    let token = caps.get(3)?;
    let quoted = token.as_str().starts_with('\'');
    // 已闭合的引号(`'a'` 之后)不在取值位置
    if quoted && token.as_str().len() > 1 && token.as_str().replace("''", "").ends_with('\'') {
        return None;
    }
    let col_raw = caps.get(2)?.as_str().trim_matches(|c| c == '"' || c == '`');
    if NOT_ALIAS.contains(&col_raw.to_ascii_lowercase().as_str()) {
        return None;
    }
    let (table, column) = resolve_column(text, offset, caps.get(1).map(|q| q.as_str()), col_raw, columns)?;
    let start = stmt_start + token.start();
    let prefix = token.as_str().trim_start_matches('\'').replace("''", "'");
    Some(ValueContext { table, column, replace: start..offset, prefix, quoted })
}

/// 光标所在语句里的列:`qualifier` 为别名 / 表名限定,没有时取语句引用的表里第一个有这列的。
/// 返回(表名, 列名),大小写对齐到已知 schema。
fn resolve_column(
    text: &str,
    offset: usize,
    qualifier: Option<&str>,
    col_raw: &str,
    columns: &ColumnsByTable,
) -> Option<(String, String)> {
    let stmt = current_statement(text, offset, Dialect::Pg);
    let refs = table_refs(&stmt, columns);
    let has_col = |t: &str| columns.get(t).and_then(|cs| cs.iter().find(|c| c.name.eq_ignore_ascii_case(col_raw)).map(|c| c.name.clone()));
    match qualifier {
        Some(q) => {
            let t = refs
                .iter()
                .find(|(t, a)| a.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(q)) || t.eq_ignore_ascii_case(q))
                .map(|(t, _)| t.clone())?;
            let c = has_col(&t)?;
            Some((t, c))
        }
        None => refs.iter().find_map(|(t, _)| has_col(t).map(|c| (t.clone(), c))),
    }
}

/// 光标处于 JSON 列的键名位置(`col->'`、`col->>'na`、`col->'a'->0->'`):补全该层出现过的键名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonKeyContext {
    pub table: String,
    pub column: String,
    /// 光标前已写好的路径(不含正在输入的键)
    pub path: Vec<PathSeg>,
    /// 被替换的字节范围:正在输入的键(含开头的引号)
    pub replace: Range<usize>,
    /// 已输入的部分(不含引号)
    pub prefix: String,
}

/// `[限定.]列` + 若干段 `->'键'` / `->下标` + 结尾 `->'`(或 `->>'`)与正在输入的键。
static JSON_KEY_POS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:(\w+)\.)?(\w+|"[^"]+")((?:\s*->>?\s*(?:'(?:[^']|'')*'|\d+))*)\s*->>?\s*('(?:[^']|'')*)$"#).unwrap()
});
static JSON_SEG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"->>?\s*(?:'((?:[^']|'')*)'|(\d+))"#).unwrap());

/// 判断光标是否在 JSON 键名位置;列需能对应到语句里引用的表。是否 JSON 类型由调用方按列类型判断。
pub fn json_key_context(text: &str, offset: usize, columns: &ColumnsByTable) -> Option<JsonKeyContext> {
    let offset = offset.min(text.len());
    let stmt_start = split_statements(text, Dialect::Pg)
        .into_iter()
        .find(|r| offset <= r.end)
        .map_or(0, |r| r.start);
    let before = &text[stmt_start.min(offset)..offset];
    let line = &before[before.rfind('\n').map_or(0, |i| i + 1)..];
    if line.contains("--") {
        return None;
    }
    let caps = JSON_KEY_POS.captures(before)?;
    let token = caps.get(4)?;
    // 已闭合的键(`->'a'` 之后)不在键名位置
    if token.as_str().len() > 1 && token.as_str().replace("''", "").ends_with('\'') {
        return None;
    }
    let col_raw = caps.get(2)?.as_str().trim_matches('"');
    let path = JSON_SEG
        .captures_iter(caps.get(3).map_or("", |m| m.as_str()))
        .filter_map(|c| match (c.get(1), c.get(2)) {
            (Some(k), _) => Some(PathSeg::Key(k.as_str().replace("''", "'"))),
            (None, Some(n)) => n.as_str().parse().ok().map(PathSeg::Index),
            _ => None,
        })
        .collect();
    let (table, column) = resolve_column(text, offset, caps.get(1).map(|q| q.as_str()), col_raw, columns)?;
    let start = stmt_start + token.start();
    let prefix = token.as_str()[1..].replace("''", "'");
    Some(JsonKeyContext { table, column, path, replace: start..offset, prefix })
}

/// 常用 Redis 命令:(名称, 签名, 首参是否为 key)。
const REDIS_COMMANDS: &[(&str, &str, bool)] = &[
    ("GET", "key", true),
    ("SET", "key value [EX seconds] [NX|XX]", true),
    ("DEL", "key [key ...]", true),
    ("UNLINK", "key [key ...]", true),
    ("EXISTS", "key [key ...]", true),
    ("EXPIRE", "key seconds", true),
    ("TTL", "key", true),
    ("PTTL", "key", true),
    ("PERSIST", "key", true),
    ("TYPE", "key", true),
    ("RENAME", "key newkey", true),
    ("INCR", "key", true),
    ("DECR", "key", true),
    ("INCRBY", "key increment", true),
    ("DECRBY", "key decrement", true),
    ("APPEND", "key value", true),
    ("STRLEN", "key", true),
    ("SETNX", "key value", true),
    ("SETEX", "key seconds value", true),
    ("GETRANGE", "key start end", true),
    ("MGET", "key [key ...]", true),
    ("HGET", "key field", true),
    ("HSET", "key field value [field value ...]", true),
    ("HGETALL", "key", true),
    ("HDEL", "key field [field ...]", true),
    ("HEXISTS", "key field", true),
    ("HKEYS", "key", true),
    ("HVALS", "key", true),
    ("HLEN", "key", true),
    ("HMGET", "key field [field ...]", true),
    ("HINCRBY", "key field increment", true),
    ("HSCAN", "key cursor [MATCH pattern] [COUNT count]", true),
    ("LPUSH", "key element [element ...]", true),
    ("RPUSH", "key element [element ...]", true),
    ("LPOP", "key [count]", true),
    ("RPOP", "key [count]", true),
    ("LRANGE", "key start stop", true),
    ("LLEN", "key", true),
    ("LINDEX", "key index", true),
    ("LSET", "key index element", true),
    ("LREM", "key count element", true),
    ("LTRIM", "key start stop", true),
    ("SADD", "key member [member ...]", true),
    ("SREM", "key member [member ...]", true),
    ("SMEMBERS", "key", true),
    ("SISMEMBER", "key member", true),
    ("SCARD", "key", true),
    ("SPOP", "key [count]", true),
    ("SRANDMEMBER", "key [count]", true),
    ("SUNION", "key [key ...]", true),
    ("SINTER", "key [key ...]", true),
    ("SDIFF", "key [key ...]", true),
    ("SSCAN", "key cursor [MATCH pattern] [COUNT count]", true),
    ("ZADD", "key score member [score member ...]", true),
    ("ZREM", "key member [member ...]", true),
    ("ZRANGE", "key start stop [WITHSCORES]", true),
    ("ZREVRANGE", "key start stop [WITHSCORES]", true),
    ("ZRANGEBYSCORE", "key min max [WITHSCORES]", true),
    ("ZSCORE", "key member", true),
    ("ZCARD", "key", true),
    ("ZINCRBY", "key increment member", true),
    ("ZRANK", "key member", true),
    ("ZREVRANK", "key member", true),
    ("ZSCAN", "key cursor [MATCH pattern] [COUNT count]", true),
    ("KEYS", "pattern", false),
    ("SCAN", "cursor [MATCH pattern] [COUNT count]", false),
    ("RANDOMKEY", "", false),
    ("DBSIZE", "", false),
    ("INFO", "[section]", false),
    ("PING", "[message]", false),
    ("ECHO", "message", false),
    ("SELECT", "index", false),
];

/// Redis 命令补全:一行一条命令。行首 → 命令名;取 key 的命令的第一个参数位 → 已扫描到的 key 名。
pub fn redis_completions(
    text: &str,
    offset: usize,
    keys: &[String],
    explicit: bool,
) -> Option<Completions> {
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let before = &text[line_start..offset];
    let token_start = before.rfind(char::is_whitespace).map_or(0, |i| i + 1);
    let token = &before[token_start..];
    let leading = &before[..token_start];
    let replace = line_start + token_start..offset;

    if leading.trim().is_empty() {
        if token.is_empty() && !explicit {
            return None;
        }
        let up = token.to_ascii_uppercase();
        let items: Vec<Item> = REDIS_COMMANDS
            .iter()
            .filter(|(n, _, _)| n.starts_with(&up) && *n != up)
            .map(|(n, args, _)| Item {
                label: n.to_string(),
                detail: args.to_string(),
                kind: ItemKind::Command,
                insert: format!("{n} "),
            })
            .collect();
        return (!items.is_empty()).then_some(Completions { replace, items });
    }
    let parts: Vec<&str> = leading.split_whitespace().collect();
    let takes_key = parts.len() == 1
        && REDIS_COMMANDS
            .iter()
            .any(|(n, _, k)| *k && n.eq_ignore_ascii_case(parts[0]));
    if !takes_key || keys.is_empty() {
        return None;
    }
    let items: Vec<Item> = keys
        .iter()
        .filter(|k| k.starts_with(token) && k.as_str() != token)
        .take(200)
        .map(|k| Item {
            label: k.clone(),
            detail: "key".into(),
            kind: ItemKind::Key,
            insert: k.clone(),
        })
        .collect();
    (!items.is_empty()).then_some(Completions { replace, items })
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 光标前 40 字节的起点落在汉字中间时不能 panic,照常给出补全。
    #[test]
    fn multibyte_text_before_cursor_does_not_panic() {
        let cols: ColumnsByTable =
            [("t".to_string(), vec![ColumnBrief { name: "code".into(), data_type: "text".into() }])].into_iter().collect();
        for pad in 0..6 {
            let text = format!("SELECT '中文中文中文中文中文中文中文中文' AS a{}, co", "x".repeat(pad));
            let r = sql_completions_in(Some(Dialect::Pg), &text, text.len(), &["t".into()], &cols, &[], true);
            assert!(r.is_some(), "{text}");
        }
    }
    use crate::schema::ColumnBrief;

    fn schema() -> (Vec<String>, ColumnsByTable) {
        let mut cols = ColumnsByTable::new();
        cols.insert(
            "users".into(),
            vec![
                ColumnBrief {
                    name: "id".into(),
                    data_type: "int".into(),
                },
                ColumnBrief {
                    name: "email".into(),
                    data_type: "text".into(),
                },
            ],
        );
        cols.insert(
            "orders".into(),
            vec![ColumnBrief {
                name: "user_id".into(),
                data_type: "int".into(),
            }],
        );
        (vec!["users".into(), "orders".into()], cols)
    }

    fn labels(c: &Option<Completions>) -> Vec<String> {
        c.as_ref()
            .map(|c| c.items.iter().map(|i| i.label.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn tables_after_from() {
        let (t, c) = schema();
        let text = "select * from ";
        assert_eq!(
            labels(&sql_completions(text, text.len(), &t, &c, false)),
            vec!["users", "orders"]
        );
    }

    #[test]
    fn alias_dot_gives_columns() {
        let (t, c) = schema();
        let text = "select u. from users u";
        let got = sql_completions(text, 9, &t, &c, false);
        assert_eq!(labels(&got), vec!["id", "email"]);
        assert_eq!(got.unwrap().replace, 9..9);
    }

    #[test]
    fn bare_columns_in_where() {
        let (t, c) = schema();
        let text = "select * from users where em";
        let got = sql_completions(text, text.len(), &t, &c, false).unwrap();
        assert_eq!(got.items[0].label, "email");
        assert_eq!(got.replace, text.len() - 2..text.len());
    }

    #[test]
    fn snippet_after_select() {
        let (t, c) = schema();
        let text = "SELECT ";
        assert_eq!(
            labels(&sql_completions(text, text.len(), &t, &c, false)),
            vec!["* FROM"]
        );
    }

    fn templates(c: &Option<Completions>) -> Vec<(String, String)> {
        c.as_ref()
            .map(|c| {
                c.items
                    .iter()
                    .filter(|i| i.kind == ItemKind::Template)
                    .map(|i| (i.label.clone(), i.insert.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 语句开头按前缀给语句骨架,排在关键字之后;语句中间不给。
    #[test]
    fn statement_templates_at_start_only() {
        let (t, c) = schema();
        let text = "sel";
        let got = sql_completions_in(Some(Dialect::Pg), text, 3, &t, &c, &[], false);
        let ls = labels(&got);
        assert_eq!(ls[0], "SELECT");
        let tpl: Vec<String> = templates(&got).into_iter().map(|(l, _)| l).collect();
        assert_eq!(tpl, vec!["SELECT … FROM … WHERE", "SELECT … GROUP BY"]);
        assert_eq!(templates(&got)[0].1, "SELECT ${1:*} FROM ${2:table} WHERE $0");
        // 上一条语句之后、行注释之后仍算开头
        let text = "SELECT 1;\n-- 注释\nupd";
        let got = sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false);
        assert_eq!(templates(&got)[0].0, "UPDATE … SET … WHERE");
        // 语句中间:不给语句骨架
        let text = "select * from users where sel";
        let got = sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false);
        assert!(templates(&got).is_empty(), "{:?}", templates(&got));
        // 空前缀:主动请求才给,打字触发不给
        assert_eq!(templates(&sql_completions_in(Some(Dialect::Pg), "", 0, &t, &c, &[], true)).len(), 10);
        assert!(templates(&sql_completions_in(Some(Dialect::Pg), "", 0, &t, &c, &[], false)).is_empty());
    }

    /// 建表、UPSERT 按方言给不同写法;方言未知时不给。
    #[test]
    fn dialect_specific_templates() {
        let (t, c) = schema();
        let body = |d: Option<Dialect>, text: &str, label: &str| {
            templates(&sql_completions_in(d, text, text.len(), &t, &c, &[], false))
                .into_iter()
                .find(|(l, _)| l == label)
                .map(|(_, b)| b)
        };
        assert!(body(Some(Dialect::Pg), "cre", "CREATE TABLE").unwrap().contains("GENERATED ALWAYS AS IDENTITY"));
        assert!(body(Some(Dialect::Mysql), "cre", "CREATE TABLE").unwrap().contains("AUTO_INCREMENT"));
        assert!(body(Some(Dialect::Sqlite), "cre", "CREATE TABLE").unwrap().contains("id INTEGER PRIMARY KEY"));
        assert!(body(None, "cre", "CREATE TABLE").is_none());
        assert!(body(Some(Dialect::Mysql), "ins", "INSERT … ON DUPLICATE KEY UPDATE").is_some());
        assert!(body(Some(Dialect::Mysql), "ins", "INSERT … ON CONFLICT").is_none());
        assert!(body(Some(Dialect::Sqlite), "ins", "INSERT … ON CONFLICT").unwrap().contains("excluded."));
    }

    /// JOIN 片段要语句里已有 FROM;语句中间至少两个字母才给。
    #[test]
    fn clause_templates_need_context() {
        let (t, c) = schema();
        let ask = |text: &str| {
            templates(&sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false))
                .into_iter()
                .map(|(l, _)| l)
                .collect::<Vec<_>>()
        };
        assert_eq!(ask("select * from users u jo"), vec!["JOIN … ON"]);
        assert_eq!(ask("select * from users u le"), vec!["LEFT JOIN … ON"]);
        assert!(ask("select jo").is_empty());
        assert!(ask("select * from users u j").is_empty());
        assert_eq!(ask("select ca"), vec!["CASE WHEN … END"]);
    }

    /// UPDATE 已知表:列名做成选择占位符;INSERT INTO 已知表:列清单 + 按列名占位。
    #[test]
    fn schema_aware_templates() {
        let (t, mut c) = schema();
        let text = "UPDATE users ";
        let got = sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false);
        assert_eq!(templates(&got), vec![("SET … WHERE".to_string(), "SET ${1|id,email|} = ${2:value} WHERE $0".to_string())]);
        // 未知表:普通占位符
        let text = "UPDATE nope ";
        let got = sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false);
        assert_eq!(templates(&got)[0].1, "SET ${1:column} = ${2:value} WHERE $0");
        // ON DUPLICATE KEY UPDATE 后面不是 UPDATE 语句
        let text = "INSERT INTO users (id) VALUES (1) ON DUPLICATE KEY UPDATE id ";
        let got = sql_completions_in(Some(Dialect::Mysql), text, text.len(), &t, &c, &[], false);
        assert!(templates(&got).is_empty());

        let text = "insert into USERS ";
        let got = sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false);
        assert_eq!(
            templates(&got),
            vec![("(…) VALUES (…)".to_string(), "(id, email) VALUES (${1:id}, ${2:email})$0".to_string())]
        );
        // 特殊列名按方言加引号,片段语法字符转义
        c.insert("odd".into(), vec![ColumnBrief { name: "a,b$}".into(), data_type: "text".into() }]);
        let text = "UPDATE odd ";
        let got = sql_completions_in(Some(Dialect::Mysql), text, text.len(), &t, &c, &[], false);
        assert_eq!(templates(&got)[0].1, "SET ${1|`a\\,b\\$\\}`|} = ${2:value} WHERE $0");
        let text = "INSERT INTO odd ";
        let got = sql_completions_in(Some(Dialect::Pg), text, text.len(), &t, &c, &[], false);
        assert_eq!(templates(&got)[0].1, "(\"a,b\\$\\}\") VALUES (${1:\"a,b\\$\\}\"})$0");
    }

    #[test]
    fn no_completion_inside_string() {
        let (t, c) = schema();
        let text = "select 'us";
        assert!(sql_completions(text, text.len(), &t, &c, false).is_none());
    }

    #[test]
    fn keyword_uppercase_on_boundary() {
        assert_eq!(
            uppercase_keyword_before("select ", 7),
            Some((0..6, "SELECT".into()))
        );
        assert_eq!(uppercase_keyword_before("SELECT ", 7), None);
        assert_eq!(uppercase_keyword_before("'select ", 8), None);
        assert_eq!(uppercase_keyword_before("users ", 6), None);
    }

    #[test]
    fn redis_commands_and_keys() {
        let keys = vec!["user:1".to_string(), "user:2".to_string()];
        assert_eq!(
            labels(&redis_completions("hg", 2, &keys, false)),
            vec!["HGET", "HGETALL"]
        );
        let got = redis_completions("GET us", 6, &keys, false).unwrap();
        assert_eq!(got.items.len(), 2);
        assert_eq!(got.replace, 4..6);
        assert!(redis_completions("KEYS us", 7, &keys, false).is_none());
    }

    fn fk(table: &str, column: &str, ref_table: &str, ref_column: &str, constraint: &str, inferred: bool) -> ForeignKey {
        ForeignKey {
            constraint: constraint.into(),
            table: table.into(),
            column: column.into(),
            ref_table: ref_table.into(),
            ref_column: ref_column.into(),
            inferred,
        }
    }

    fn shop() -> (Vec<String>, ColumnsByTable, Vec<ForeignKey>) {
        let mut cols = ColumnsByTable::new();
        let c = |n: &str, t: &str| ColumnBrief { name: n.into(), data_type: t.into() };
        cols.insert("users".into(), vec![c("id", "int"), c("status", "text")]);
        cols.insert("orders".into(), vec![c("id", "int"), c("user_id", "int"), c("status", "text")]);
        cols.insert("items".into(), vec![c("order_id", "int"), c("order_rev", "int"), c("sku", "text")]);
        cols.insert("logs".into(), vec![c("msg", "text")]);
        let fks = vec![
            fk("orders", "user_id", "users", "id", "orders_user_fk", false),
            // 复合外键
            fk("items", "order_id", "orders", "id", "items_order_fk", false),
            fk("items", "order_rev", "orders", "rev", "items_order_fk", false),
            fk("logs", "user_id", "users", "id", "inferred_logs_user_id", true),
        ];
        (vec!["users".into(), "orders".into(), "items".into(), "logs".into()], cols, fks)
    }

    #[test]
    fn join_on_from_foreign_keys_with_aliases() {
        let (t, c, f) = shop();
        let text = "SELECT * FROM users u JOIN orders o ";
        let got = sql_completions_with(text, text.len(), &t, &c, &f, false).unwrap();
        assert_eq!(labels(&Some(got.clone())), vec!["ON o.user_id = u.id"]);
        assert_eq!(got.items[0].detail, "Foreign key orders_user_fk");
        // 已写了 ON:只补条件
        let text = "SELECT * FROM users u JOIN orders o ON ";
        let got = sql_completions_with(text, text.len(), &t, &c, &f, false);
        assert_eq!(labels(&got)[0], "o.user_id = u.id");
        // 正在敲 ON 的开头也给
        let text = "SELECT * FROM users u JOIN orders o o";
        assert_eq!(labels(&sql_completions_with(text, text.len(), &t, &c, &f, false))[0], "ON o.user_id = u.id");
    }

    #[test]
    fn join_on_reverse_direction_composite_and_no_alias() {
        let (t, c, f) = shop();
        // 被引用方后 JOIN;没有别名时用表名
        let text = "select * from items join orders ";
        let got = labels(&sql_completions_with(text, text.len(), &t, &c, &f, false));
        assert_eq!(got, vec!["ON orders.id = items.order_id AND orders.rev = items.order_rev"]);
        // 与左侧没有关联的表:不给 ON 条件
        let text = "select * from logs l join orders o ";
        assert!(!labels(&sql_completions_with(text, text.len(), &t, &c, &f, false)).iter().any(|l| l.starts_with("ON")));
        // 不传外键时行为不变
        let text = "SELECT * FROM users u JOIN orders o ";
        assert!(!labels(&sql_completions(text, text.len(), &t, &c, false)).iter().any(|l| l.starts_with("ON")));
    }

    #[test]
    fn join_table_position_ranks_related_tables_first() {
        let (t, c, f) = shop();
        let text = "select * from users u join ";
        let got = sql_completions_with(text, text.len(), &t, &c, &f, false).unwrap();
        let l: Vec<&str> = got.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(&l[..2], &["orders", "logs"]);
        assert_eq!(got.items[0].detail, "Table · related to users");
    }

    #[test]
    fn value_context_positions() {
        let (_, c, _) = shop();
        let text = "select * from orders o where o.status = 'pa";
        let v = value_context(text, text.len(), &c).unwrap();
        assert_eq!((v.table.as_str(), v.column.as_str(), v.prefix.as_str(), v.quoted), ("orders", "status", "pa", true));
        assert_eq!(&text[v.replace.clone()], "'pa");
        // 裸列名 + 刚打完 = 与空格
        let text = "SELECT * FROM users WHERE status = ";
        let v = value_context(text, text.len(), &c).unwrap();
        assert_eq!((v.column.as_str(), v.prefix.as_str(), v.quoted, v.replace.len()), ("status", "", false, 0));
        // IN 列表的后续项
        let text = "select * from users where status in ('active', '";
        assert_eq!(value_context(text, text.len(), &c).unwrap().prefix, "");
        // 引号已闭合、未知列、注释里:不算
        assert!(value_context("select * from users where status = 'a' ", 39, &c).is_none());
        assert!(value_context("select * from users where nope = '", 34, &c).is_none());
        assert!(value_context("select 1 -- where status = '", 28, &c).is_none());
    }

    #[test]
    fn json_key_positions() {
        let (_, mut c, _) = shop();
        c.insert("events".into(), vec![ColumnBrief { name: "payload".into(), data_type: "jsonb".into() }]);
        let k = |s: &str| PathSeg::Key(s.into());
        let text = "select * from events where payload->'";
        let v = json_key_context(text, text.len(), &c).unwrap();
        assert_eq!((v.table.as_str(), v.column.as_str(), v.path.clone(), v.prefix.as_str()), ("events", "payload", vec![], ""));
        assert_eq!(&text[v.replace.clone()], "'");
        // 逐级:已写好的键与下标进路径,->> 也算;键里的 '' 还原成 '
        let text = "SELECT e.payload -> 'user' ->0->'it''s'->>'na";
        let full = format!("{text} FROM events e");
        let v = json_key_context(&full, text.len(), &c).unwrap();
        assert_eq!(v.path, vec![k("user"), PathSeg::Index(0), k("it's")]);
        assert_eq!(v.prefix, "na");
        assert_eq!(&full[v.replace.clone()], "'na");
        // 带引号的列名
        let text = "select \"payload\"->'a'->' from events";
        assert_eq!(json_key_context(text, 24, &c).unwrap().path, vec![k("a")]);
        // 键已闭合、普通取值位置、未知列、注释里:不算
        assert!(json_key_context("select payload->'a' from events", 19, &c).is_none());
        assert!(json_key_context("select * from users where status = '", 36, &c).is_none());
        assert!(json_key_context("select nope->' from events", 14, &c).is_none());
        assert!(json_key_context("select 1 -- payload->'", 22, &c).is_none());
    }
}
