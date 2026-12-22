//! 读结构:源表的列 / 主键 / 索引 / 行数估计,整库外键;目标库已有的表与列。

use super::mapping::{SrcColumn, Warn};
use super::session::{Rows, Session};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::schema_diff::{fk_sql, fks_from_rows, Fk};
use crate::sql::build::literal;
use crate::sql::Dialect;
use rust_i18n::t;
use std::collections::BTreeMap;

/// 一个可复制的索引(只认按列建的;表达式索引、部分索引等跳过并提示)。
#[derive(Debug, Clone, PartialEq)]
pub struct SrcIndex {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SrcTable {
    pub name: String,
    pub columns: Vec<SrcColumn>,
    pub pk: Vec<String>,
    pub indexes: Vec<SrcIndex>,
    pub est_rows: Option<u64>,
    pub warnings: Vec<Warn>,
    /// SQLite:是普通的 rowid 表(没有主键时按 rowid 分批读)
    pub has_rowid: bool,
}

fn cell(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

fn truthy(r: &[Option<String>], i: usize) -> bool {
    matches!(cell(r, i).as_str(), "t" | "true" | "1" | "YES" | "yes")
}

/// PG:表名 → `'public."t"'::regclass`。
fn regclass(table: &str) -> String {
    format!("{}::regclass", literal(&format!("public.\"{}\"", table.replace('"', "\"\"")), Dialect::Pg))
}

fn not_found(table: &str) -> AppError {
    AppError::new(ErrorKind::NotFound, t!("core.transfer.table_not_found", table = table))
}

/// 读一张源表的结构。
pub async fn read_table(s: &mut Session, table: &str) -> AppResult<SrcTable> {
    let mut t = match s.dialect() {
        Dialect::Pg => read_pg(s, table).await?,
        Dialect::Mysql => read_mysql(s, table).await?,
        Dialect::Sqlite => read_sqlite(s, table).await?,
    };
    if t.columns.is_empty() {
        return Err(not_found(table));
    }
    t.name = table.to_string();
    for c in t.columns.iter().filter(|c| c.generated) {
        t.warnings.push(Warn::Generated { column: c.name.clone() });
    }
    Ok(t)
}

async fn read_pg(s: &mut Session, table: &str) -> AppResult<SrcTable> {
    // 表不存在时 regclass 转换会报错:先确认存在
    let exists = s
        .scalar(&format!(
            "SELECT count(*) FROM pg_tables WHERE schemaname = 'public' AND tablename = {}",
            literal(table, Dialect::Pg)
        ))
        .await?;
    if exists.as_deref() == Some("0") {
        return Err(not_found(table));
    }
    let reg = regclass(table);
    let version: u32 = s.scalar("SHOW server_version_num").await?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let generated = if version >= 120000 { "a.attgenerated::text" } else { "''" };
    let cols = s
        .rows(&format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), \
             CASE WHEN t.typcategory = 'A' THEN et.typname ELSE t.typname END, \
             CASE WHEN t.typcategory = 'A' THEN etn.nspname ELSE n.nspname END, \
             t.typcategory = 'A', a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, {generated}, \
             (SELECT string_agg(e.enumlabel, E'\\x1f' ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = a.atttypid) \
             FROM pg_attribute a \
             JOIN pg_type t ON t.oid = a.atttypid \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             LEFT JOIN pg_type et ON et.oid = t.typelem \
             LEFT JOIN pg_namespace etn ON etn.oid = et.typnamespace \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE a.attrelid = {reg} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ))
        .await?;
    let columns = cols
        .iter()
        .map(|r| {
            let default = r.get(6).cloned().flatten();
            let identity = cell(r, 7);
            let generated = !cell(r, 8).is_empty();
            let serial = default.as_deref().is_some_and(|d| d.starts_with("nextval("));
            let enums = cell(r, 9);
            SrcColumn {
                name: cell(r, 0),
                raw_type: cell(r, 1),
                base: cell(r, 2),
                builtin: cell(r, 3) == "pg_catalog",
                is_array: truthy(r, 4),
                not_null: truthy(r, 5),
                auto_inc: serial || identity == "a" || identity == "d",
                // 序列与计算列的表达式不当默认值搬
                default: if serial || generated { None } else { default },
                enum_values: if enums.is_empty() { vec![] } else { enums.split('\u{1f}').map(String::from).collect() },
                generated,
                ..Default::default()
            }
        })
        .collect();
    let idx = s
        .rows(&format!(
            "SELECT i.relname, ix.indisprimary, ix.indisunique, \
             (ix.indexprs IS NOT NULL OR ix.indpred IS NOT NULL OR am.amname <> 'btree'), \
             array_to_string(ARRAY(SELECT a.attname FROM unnest(ix.indkey::int2[]) WITH ORDINALITY k(attnum, ord) \
               JOIN pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.attnum ORDER BY k.ord), E'\\x1f') \
             FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid JOIN pg_am am ON am.oid = i.relam \
             WHERE ix.indrelid = {reg} ORDER BY ix.indisprimary DESC, i.relname"
        ))
        .await?;
    let mut t = SrcTable { columns, ..Default::default() };
    collect_indexes(&mut t, idx.iter().map(|r| {
        (cell(r, 0), truthy(r, 1), truthy(r, 2), truthy(r, 3), split_cols(&cell(r, 4)))
    }));
    let est: i64 = s
        .scalar(&format!("SELECT reltuples::bigint FROM pg_class WHERE oid = {reg}"))
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    t.est_rows = if est > 0 {
        Some(est as u64)
    } else {
        // 没 ANALYZE 过(-1)或估计为 0:数一下
        s.scalar(&format!("SELECT count(*) FROM {}", crate::sql::build::ident(table, Dialect::Pg)))
            .await?
            .and_then(|v| v.parse().ok())
    };
    Ok(t)
}

fn split_cols(s: &str) -> Vec<String> {
    s.split('\u{1f}').filter(|c| !c.is_empty()).map(String::from).collect()
}

/// (名, 主键, 唯一, 跳过, 列) → 主键与可复制的索引。
fn collect_indexes(t: &mut SrcTable, rows: impl Iterator<Item = (String, bool, bool, bool, Vec<String>)>) {
    for (name, primary, unique, skip, cols) in rows {
        if primary {
            t.pk = cols;
        } else if skip || cols.is_empty() {
            t.warnings.push(Warn::IndexSkipped { index: name });
        } else {
            t.indexes.push(SrcIndex { name, columns: cols, unique });
        }
    }
}

/// MySQL 的 ENUM('a','b') → 取值(按 SQL 引号规则解出)。
fn mysql_enum_values(column_type: &str) -> Vec<String> {
    let Some(inner) = column_type.find('(').map(|i| &column_type[i + 1..column_type.len().saturating_sub(1)]) else {
        return vec![];
    };
    let mut out = vec![];
    let mut cur = String::new();
    let mut in_str = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        match (in_str, ch) {
            (false, '\'') => in_str = true,
            (true, '\'') if chars.peek() == Some(&'\'') => {
                cur.push('\'');
                chars.next();
            }
            (true, '\'') => {
                in_str = false;
                out.push(std::mem::take(&mut cur));
            }
            (true, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (true, c) => cur.push(c),
            _ => {}
        }
    }
    out
}

/// MySQL 的 COLUMN_DEFAULT 是裸值:按类型补引号(数值、位串、表达式默认值不加)。
fn mysql_default(raw: Option<String>, data_type: &str, extra: &str) -> Option<String> {
    let v = raw?;
    if extra.to_ascii_lowercase().contains("default_generated") {
        let l = v.to_ascii_lowercase();
        return Some(if l.starts_with("current_timestamp") || l.starts_with("now(") { v } else { format!("({v})") });
    }
    // MariaDB 已带引号:必须恰好是一个完整的字面量,取出内容后重新转义;
    // 以引号开头但后面还有别的(源库里有人这样设的默认值),整体当裸值,不能原样拼进 DDL
    if let Some(inner) = super::mapping::string_literal(&v).filter(|_| v.trim_end().ends_with('\'')) {
        return Some(literal(&inner, Dialect::Mysql));
    }
    let numeric = ["tinyint", "smallint", "mediumint", "int", "integer", "bigint", "decimal", "numeric", "float", "double", "real", "bit", "year"];
    // 位串默认值形如 b'101'
    let bits = v.strip_prefix("b'").and_then(|r| r.strip_suffix('\'')).is_some_and(|r| r.chars().all(|c| c == '0' || c == '1'));
    if numeric.contains(&data_type) && (super::mapping::is_number(&v) || bits) {
        Some(v)
    } else {
        Some(literal(&v, Dialect::Mysql))
    }
}

async fn read_mysql(s: &mut Session, table: &str) -> AppResult<SrcTable> {
    let lit = literal(table, Dialect::Mysql);
    let cols = s
        .rows(&format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, DATA_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {lit} \
             ORDER BY ORDINAL_POSITION"
        ))
        .await?;
    let columns = cols
        .iter()
        .map(|r| {
            let raw_type = cell(r, 1);
            let base = cell(r, 2).to_ascii_lowercase();
            let extra = cell(r, 5);
            let el = extra.to_ascii_lowercase();
            let generated = el.contains("virtual generated") || el.contains("stored generated");
            let on_update = el.find("on update ").map(|i| extra[i + "on update ".len()..].trim().to_string());
            SrcColumn {
                name: cell(r, 0),
                enum_values: if base == "enum" { mysql_enum_values(&raw_type) } else { vec![] },
                raw_type,
                not_null: cell(r, 3) == "NO",
                default: if generated { None } else { mysql_default(r.get(4).cloned().flatten(), &base, &extra) },
                auto_inc: el.contains("auto_increment"),
                base,
                builtin: true,
                on_update,
                generated,
                ..Default::default()
            }
        })
        .collect();
    let idx = s
        .rows(&format!(
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {lit} ORDER BY INDEX_NAME, SEQ_IN_INDEX"
        ))
        .await?;
    // 按索引聚合;表达式索引的 COLUMN_NAME 为 NULL,全文 / 空间索引跳过
    let mut grouped: Vec<(String, bool, bool, bool, Vec<String>)> = vec![];
    for r in &idx {
        let name = cell(r, 0);
        let col = r.get(2).cloned().flatten();
        let kind = cell(r, 3).to_ascii_uppercase();
        if grouped.last().map(|g| &g.0) != Some(&name) {
            grouped.push((name.clone(), name == "PRIMARY", cell(r, 1) == "0", false, vec![]));
        }
        let g = grouped.last_mut().expect("just pushed");
        match col {
            Some(c) if kind == "BTREE" || kind == "HASH" => g.4.push(c),
            _ => g.3 = true,
        }
    }
    grouped.sort_by_key(|g| !g.1);
    let mut t = SrcTable { columns, ..Default::default() };
    collect_indexes(&mut t, grouped.into_iter());
    t.est_rows = s
        .scalar(&format!(
            "SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {lit}"
        ))
        .await?
        .and_then(|v| v.parse().ok());
    Ok(t)
}

async fn read_sqlite(s: &mut Session, table: &str) -> AppResult<SrcTable> {
    let lit = literal(table, Dialect::Sqlite);
    let cols = s
        .rows(&format!("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info({lit}) ORDER BY cid"))
        .await?;
    let create = s
        .scalar(&format!("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = {lit}"))
        .await?
        .unwrap_or_default();
    let without_rowid = create.to_ascii_uppercase().replace(char::is_whitespace, "").contains("WITHOUTROWID");
    let mut pk: Vec<(i64, String)> = cols
        .iter()
        .filter_map(|r| cell(r, 4).parse::<i64>().ok().filter(|n| *n > 0).map(|n| (n, cell(r, 0))))
        .collect();
    pk.sort();
    let pk: Vec<String> = pk.into_iter().map(|(_, n)| n).collect();
    let columns = cols
        .iter()
        .map(|r| {
            let name = cell(r, 0);
            let raw_type = cell(r, 1);
            // INTEGER PRIMARY KEY 是 rowid 的别名:插入时自动取 max + 1
            let rowid_alias = !without_rowid && pk.len() == 1 && pk[0] == name && raw_type.eq_ignore_ascii_case("INTEGER");
            SrcColumn {
                base: raw_type.to_ascii_lowercase(),
                raw_type,
                not_null: truthy(r, 2) || rowid_alias,
                default: r.get(3).cloned().flatten(),
                auto_inc: rowid_alias,
                builtin: true,
                name,
                ..Default::default()
            }
        })
        .collect();
    let mut t = SrcTable { columns, pk, has_rowid: !without_rowid, ..Default::default() };
    let list = s
        .rows(&format!("SELECT name, \"unique\", origin, partial FROM pragma_index_list({lit})"))
        .await?;
    let mut rows = vec![];
    for r in &list {
        let name = cell(r, 0);
        if cell(r, 2) == "pk" {
            continue;
        }
        let info = s
            .rows(&format!(
                "SELECT name, cid FROM pragma_index_xinfo({}) WHERE key = 1 ORDER BY seqno",
                literal(&name, Dialect::Sqlite)
            ))
            .await?;
        let expr = info.iter().any(|i| cell(i, 1) == "-2");
        let cols: Vec<String> = info.iter().map(|i| cell(i, 0)).collect();
        rows.push((name, false, truthy(r, 1), expr || truthy(r, 3), cols));
    }
    collect_indexes(&mut t, rows.into_iter());
    t.est_rows = s
        .scalar(&format!("SELECT count(*) FROM {}", crate::sql::build::ident(table, Dialect::Sqlite)))
        .await?
        .and_then(|v| v.parse().ok());
    Ok(t)
}

/// 整库外键(按引用方表名分组)。
pub async fn read_fks(s: &mut Session) -> AppResult<BTreeMap<String, Vec<Fk>>> {
    let d = s.dialect();
    let rows: Rows = s.rows(fk_sql(d)).await?;
    Ok(fks_from_rows(d, &rows))
}

/// 库里已有的表(含视图:同名视图也会让建表失败)。
pub async fn list_tables(s: &mut Session) -> AppResult<Vec<String>> {
    let sql = match s.dialect() {
        Dialect::Pg => "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm', 'f')",
        Dialect::Mysql => "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()",
        Dialect::Sqlite => "SELECT name FROM sqlite_master WHERE type IN ('table', 'view')",
    };
    Ok(s.rows(sql).await?.into_iter().filter_map(|r| r.into_iter().next().flatten()).collect())
}

/// 已有表的列名(追加模式按列名对齐)。
/// 目标表已有的列(追加用):列名与类型(只填 name / raw_type / base / is_array,够算出逻辑类型)。
pub async fn table_columns(s: &mut Session, table: &str) -> AppResult<Vec<SrcColumn>> {
    let sql = match s.dialect() {
        Dialect::Pg => format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), \
             CASE WHEN t.typcategory = 'A' THEN et.typname ELSE t.typname END, \
             CASE WHEN t.typcategory = 'A' THEN 't' ELSE 'f' END \
             FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid LEFT JOIN pg_type et ON et.oid = t.typelem \
             WHERE a.attrelid = {} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
            regclass(table)
        ),
        Dialect::Mysql => format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, DATA_TYPE, 'f' FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
            literal(table, Dialect::Mysql)
        ),
        Dialect::Sqlite => format!(
            "SELECT name, type, type, 'f' FROM pragma_table_info({}) ORDER BY cid",
            literal(table, Dialect::Sqlite)
        ),
    };
    Ok(s.rows(&sql)
        .await?
        .into_iter()
        .filter_map(|r| {
            let mut it = r.into_iter();
            let name = it.next().flatten()?;
            let raw_type = it.next().flatten().unwrap_or_default();
            let base = it.next().flatten().unwrap_or_default().to_ascii_lowercase();
            let is_array = it.next().flatten().as_deref() == Some("t");
            Some(SrcColumn { name, raw_type, base, is_array, builtin: true, ..Default::default() })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_enum_parsing() {
        assert_eq!(mysql_enum_values("enum('a','b c','it''s')"), vec!["a", "b c", "it's"]);
        assert!(mysql_enum_values("int").is_empty());
    }

    #[test]
    fn mysql_defaults_get_quotes_by_type() {
        assert_eq!(mysql_default(Some("abc".into()), "varchar", ""), Some("'abc'".into()));
        assert_eq!(mysql_default(Some("it's".into()), "varchar", ""), Some("'it''s'".into()));
        assert_eq!(mysql_default(Some("0".into()), "int", ""), Some("0".into()));
        assert_eq!(
            mysql_default(Some("CURRENT_TIMESTAMP".into()), "datetime", "DEFAULT_GENERATED"),
            Some("CURRENT_TIMESTAMP".into())
        );
        assert_eq!(mysql_default(Some("uuid()".into()), "varchar", "DEFAULT_GENERATED"), Some("(uuid())".into()));
        assert_eq!(mysql_default(None, "varchar", ""), None);
    }
}

#[cfg(test)]
mod default_tests {
    use super::mysql_default;

    #[test]
    fn mysql_defaults_are_always_one_safe_literal() {
        // MySQL 的裸值
        assert_eq!(mysql_default(Some("abc".into()), "varchar", ""), Some("'abc'".into()));
        assert_eq!(mysql_default(Some("it's".into()), "varchar", ""), Some("'it''s'".into()));
        assert_eq!(mysql_default(Some("0".into()), "int", ""), Some("0".into()));
        // MariaDB 已带引号:解析后重新转义
        assert_eq!(mysql_default(Some("'abc'".into()), "varchar", ""), Some("'abc'".into()));
        assert_eq!(mysql_default(Some("'it''s'".into()), "varchar", ""), Some("'it''s'".into()));
        // 以引号开头但不是一个完整的字面量:整体当裸值,不能把后面的内容带进 DDL
        let evil = "'x'), evil INT DEFAULT ('";
        assert_eq!(mysql_default(Some(evil.into()), "varchar", ""), Some(format!("'{}'", evil.replace('\'', "''"))));
        assert_eq!(mysql_default(Some("b'101'".into()), "bit", ""), Some("b'101'".into()));
        assert_eq!(mysql_default(Some("1; DROP TABLE t".into()), "int", ""), Some("'1; DROP TABLE t'".into()));
        // 反斜杠按 MySQL 规则转义
        assert_eq!(mysql_default(Some("a\\".into()), "varchar", ""), Some("'a\\\\'".into()));
    }
}
