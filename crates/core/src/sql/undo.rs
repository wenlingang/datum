//! 写语句的撤销:执行前抓取会被改动的原始行(快照),据此生成反向 SQL(纯函数)。
//!
//! - DELETE:用 INSERT 把原始行插回去(全部列)
//! - UPDATE:按主键把 SET 里赋值过的列改回原值;要求表有主键,且不改主键本身
//!
//! 表名照语句原文(带 schema 与引号);值一般写成字符串字面量,由数据库按列类型转换。
//! 二进制值按文本取回会失真(MySQL 的 BLOB、SQLite 的 BLOB 都按 UTF-8 有损转换),所以抓快照时
//! 让数据库自己写好字面量(SQLite 的 `quote()`、MySQL 的 `X'十六进制'`),这些列在 `literal` 里标出,原样使用。

use super::build::{ident, literal};
use super::impact::WriteOp;
use super::Dialect;

/// 抓快照的行数上限:超出就不提供撤销(撤销语句也会太大)。
pub const MAX_ROWS: usize = 10_000;

/// 一条写语句执行前的快照。
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// 表名原文
    pub table: String,
    pub op: WriteOp,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// 主键列(UPDATE 撤销用)
    pub primary_key: Vec<String>,
    /// 各列的值是否已是数据库写好的 SQL 字面量(见模块说明);空表示都不是
    pub literal: Vec<bool>,
    /// DELETE 撤销时不能写入的列(PG / MySQL 的生成列):插回时略过,由数据库重新算
    pub generated: Vec<String>,
    /// 表里有 PG 的 GENERATED ALWAYS 标识列:插回原值要加 OVERRIDING SYSTEM VALUE
    pub identity_always: bool,
}

/// 数据库写好的字面量是否规整:数字、NULL、'…'(内部单引号成对)、X'十六进制'。
/// 不规整(理论上不会)就当普通文本转义,不原样拼进语句。
fn plain_literal(v: &str) -> bool {
    let upper = v.to_ascii_uppercase();
    if upper == "NULL" {
        return true;
    }
    if let Some(hex) = upper.strip_prefix("X'").and_then(|r| r.strip_suffix('\'')) {
        return hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(body) = v.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return !body.replace("''", "").contains('\'');
    }
    !v.is_empty() && v.parse::<f64>().is_ok() && v.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
}

/// 为什么不能撤销。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsupported {
    /// 不是能改写的单表 UPDATE / DELETE(INSERT、多表、CTE、DDL…)
    Statement,
    /// TRUNCATE / DROP TABLE
    WholeTable,
    TooManyRows,
    /// UPDATE 的表没有主键
    NoPrimaryKey,
    /// UPDATE 改了主键
    ChangesPrimaryKey,
    /// UPDATE 的 SET 解析不了(如元组赋值)
    UnknownColumns,
    /// 取不到带库 / schema 前缀的目标表的结构(别的库里的 SQLite 表、三段名、查询失败)
    NoTableDetail,
    /// DELETE 会经外键级联删除 / 置空子表的行
    Cascades,
}

fn value(s: &Snapshot, row: &[Option<String>], i: usize, d: Dialect) -> String {
    match row[i].as_deref() {
        None => "NULL".to_string(),
        Some(v) if s.literal.get(i).copied().unwrap_or(false) && plain_literal(v) => v.to_string(),
        Some(v) => literal(v, d),
    }
}

/// 快照查询恰好是「一张表 + 若干 `引号标识符 = '文本'` 用 AND 连接」(表格里按主键定位的改动)时,返回它的条件。
/// 只认这种最朴素的写法:带别名、子查询、LIMIT、反斜杠的一律不合并。
pub fn point_condition(q: &super::impact::ImpactQuery) -> Option<&str> {
    static POINT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let eq = r#"(?:"(?:[^"\\]|"")+"|`(?:[^`\\]|``)+`)\s*=\s*'(?:[^'\\]|'')*'"#;
        regex::Regex::new(&format!(r"(?i)^{eq}(?:\s+AND\s+{eq})*$")).expect("合法正则")
    });
    let rest = q.snapshot_sql.strip_prefix("SELECT * FROM ")?.strip_prefix(q.table.as_str())?.trim();
    let cond = rest.get(..5).filter(|w| w.eq_ignore_ascii_case("WHERE")).map(|_| rest[5..].trim())?;
    POINT.is_match(cond).then_some(cond)
}

/// 把同一张表的几条 [`point_condition`] 快照并成一条查询(每行只会出现一次);不足两条或不能合并时为 None。
/// 返回 (查询, 每行对应第几条语句的表达式):撤销要后执行的先来,行得按它倒序取回,
/// 否则改过唯一列的几行、有自引用外键的几行会因为顺序不对撤不回去。
pub fn merged_snapshot(group: &[super::impact::ImpactQuery]) -> Option<(String, String)> {
    if group.len() < 2 {
        return None;
    }
    let conds: Vec<String> = group.iter().map(|q| point_condition(q).map(|c| format!("({c})"))).collect::<Option<_>>()?;
    let rank: Vec<String> = conds.iter().enumerate().map(|(i, c)| format!("WHEN {c} THEN {i}")).collect();
    Some((
        format!("SELECT * FROM {}\nWHERE {}\n", group[0].table, conds.join(" OR ")),
        format!("CASE {} END", rank.join(" ")),
    ))
}

/// MySQL 里按二进制存的列类型(值按文本取回会失真)。
fn mysql_binary(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    t.contains("binary") || t.contains("blob") || t.starts_with("bit")
}

/// 包一层快照查询,让数据库把值写成字面量:SQLite 全部列用 `quote()`(类型随值,BLOB 也无损);
/// MySQL 只处理二进制列(`X'十六进制'`);PG 的 bytea 本来就以 `\x…` 文本往返,不用处理。
/// 返回 (查询, 各列是否为字面量);列名与快照原样一致。`rank` 见 [`merged_snapshot`],给定时按它倒序取行。
pub fn binary_safe_snapshot(
    snapshot_sql: &str,
    rank: Option<&str>,
    columns: &[crate::pg::browse::ColumnInfo],
    d: Dialect,
) -> (String, Vec<bool>) {
    // 序号在里层算好:外层的列已经换成字面量,MySQL 会拿它们去比
    let wrap = |exprs: Vec<String>| {
        let inner = snapshot_sql.trim();
        match rank {
            Some(rank) => format!(
                "SELECT {} FROM (\n{}\n) AS datum_snap\nORDER BY datum_rank DESC",
                exprs.join(", "),
                inner.replacen("SELECT * FROM", &format!("SELECT *, {rank} AS datum_rank FROM"), 1)
            ),
            None => format!("SELECT {} FROM (\n{inner}\n) AS datum_snap", exprs.join(", ")),
        }
    };
    match d {
        Dialect::Sqlite if !columns.is_empty() => {
            let exprs = columns.iter().map(|c| format!("quote({0}) AS {0}", ident(&c.name, d))).collect();
            (wrap(exprs), vec![true; columns.len()])
        }
        Dialect::Mysql if columns.iter().any(|c| mysql_binary(&c.data_type)) => {
            let exprs = columns
                .iter()
                .map(|c| {
                    let q = ident(&c.name, d);
                    if mysql_binary(&c.data_type) {
                        format!("IF({q} IS NULL, NULL, CONCAT('X''', HEX({q}), '''')) AS {q}")
                    } else {
                        q
                    }
                })
                .collect();
            (wrap(exprs), columns.iter().map(|c| mysql_binary(&c.data_type)).collect())
        }
        _ => match rank {
            Some(rank) => (format!("{}\nORDER BY {rank} DESC", snapshot_sql.trim()), vec![]),
            None => (snapshot_sql.to_string(), vec![]),
        },
    }
}

/// 给人看的值:数据库写好的字面量还原成原值('a''b' → a'b,NULL → 空值;X'…' 与数字原样)。
pub fn display_value(s: &Snapshot, row: &[Option<String>], i: usize) -> Option<String> {
    let v = row.get(i)?.as_deref()?;
    if !s.literal.get(i).copied().unwrap_or(false) || !plain_literal(v) {
        return Some(v.to_string());
    }
    if v.eq_ignore_ascii_case("NULL") {
        return None;
    }
    match v.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        Some(body) => Some(body.replace("''", "'")),
        None => Some(v.to_string()),
    }
}

/// 各行主键列的值,写成 SQL 字面量(撤销前核对这些行现在还在不在用)。`key` 里有列不在快照里时返回 None。
pub fn key_literals(s: &Snapshot, key: &[String], d: Dialect) -> Option<Vec<Vec<String>>> {
    let idx: Vec<usize> = key.iter().map(|k| index_of(&s.columns, k)).collect::<Option<_>>()?;
    Some(s.rows.iter().map(|r| idx.iter().map(|&i| value(s, r, i, d)).collect()).collect())
}

fn keys_cond(key: &[String], keys: &[Vec<String>], d: Dialect) -> String {
    keys.iter()
        .map(|vals| {
            let parts: Vec<String> = key.iter().zip(vals).map(|(k, v)| format!("{} = {v}", ident(k, d))).collect();
            format!("({})", parts.join(" AND "))
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// 统计 `keys` 里有几行现在还在表里的查询(按主键逐行 OR,调用方分批)。
pub fn count_keys_sql(table: &str, key: &[String], keys: &[Vec<String>], d: Dialect) -> String {
    format!("SELECT COUNT(*) FROM {table} WHERE {}", keys_cond(key, keys, d))
}

/// 取回 `keys` 这些行现在的整行(算指纹用;调用方分批)。
pub fn select_keys_sql(table: &str, key: &[String], keys: &[Vec<String>], d: Dialect) -> String {
    format!("SELECT * FROM {table} WHERE {}", keys_cond(key, keys, d))
}

/// 一行取值的指纹(FNV-1a 64,十六进制)。要写进记录文件、跨版本比对,所以不用标准库的哈希。
/// NULL 与空串、值之间的边界都编码进去,不会因拼接而撞上。
pub fn row_fingerprint(row: &[Option<String>]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for v in row {
        match v {
            None => eat(&[0]),
            Some(s) => {
                eat(&[1]);
                eat(&(s.len() as u64).to_le_bytes());
                eat(s.as_bytes());
            }
        }
    }
    format!("{h:016x}")
}

/// 执行后的指纹里,现在找不到相同整行的有几个(多重集合相减,顺序无关)。
pub fn unmatched_fingerprints(after: &[String], now: &[String]) -> usize {
    let mut left: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for f in now {
        *left.entry(f.as_str()).or_default() += 1;
    }
    after
        .iter()
        .filter(|f| match left.get_mut(f.as_str()) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .count()
}

fn index_of(columns: &[String], name: &str) -> Option<usize> {
    columns
        .iter()
        .position(|c| c == name)
        .or_else(|| columns.iter().position(|c| c.eq_ignore_ascii_case(name)))
}

/// 快照 → 反向语句(按行一条);做不到返回原因。
pub fn statements(s: &Snapshot, d: Dialect) -> Result<Vec<String>, Unsupported> {
    match &s.op {
        WriteOp::WholeTable => Err(Unsupported::WholeTable),
        WriteOp::Delete => {
            let keep: Vec<usize> = (0..s.columns.len()).filter(|&i| !s.generated.contains(&s.columns[i])).collect();
            let cols = keep.iter().map(|&i| ident(&s.columns[i], d)).collect::<Vec<_>>().join(", ");
            let overriding = if s.identity_always && d == Dialect::Pg { " OVERRIDING SYSTEM VALUE" } else { "" };
            Ok(s.rows
                .iter()
                .map(|r| {
                    let vals = keep.iter().map(|&i| value(s, r, i, d)).collect::<Vec<_>>().join(", ");
                    format!("INSERT INTO {} ({cols}){overriding} VALUES ({vals})", s.table)
                })
                .collect())
        }
        WriteOp::Update { set_columns } => {
            let set_columns = set_columns.as_ref().ok_or(Unsupported::UnknownColumns)?;
            if s.primary_key.is_empty() {
                return Err(Unsupported::NoPrimaryKey);
            }
            if set_columns.iter().any(|c| s.primary_key.iter().any(|k| k.eq_ignore_ascii_case(c))) {
                return Err(Unsupported::ChangesPrimaryKey);
            }
            let set_idx: Vec<(usize, &String)> = set_columns
                .iter()
                .map(|c| index_of(&s.columns, c).map(|i| (i, &s.columns[i])))
                .collect::<Option<_>>()
                .ok_or(Unsupported::UnknownColumns)?;
            let key_idx: Vec<(usize, &String)> = s
                .primary_key
                .iter()
                .map(|k| index_of(&s.columns, k).map(|i| (i, &s.columns[i])))
                .collect::<Option<_>>()
                .ok_or(Unsupported::NoPrimaryKey)?;
            Ok(s.rows
                .iter()
                .map(|r| {
                    let set = set_idx
                        .iter()
                        .map(|(i, c)| format!("{} = {}", ident(c, d), value(s, r, *i, d)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let cond = key_idx
                        .iter()
                        .map(|(i, c)| format!("{} = {}", ident(c, d), value(s, r, *i, d)))
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    format!("UPDATE {} SET {set} WHERE {cond}", s.table)
                })
                .collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_only_plain_key_conditions() {
        let q = |sql: &str| crate::sql::impact::impact_query(sql, Dialect::Pg).unwrap();
        let a = q(r#"DELETE FROM "t" WHERE "id" = '1'"#);
        let b = q(r#"DELETE FROM "t" WHERE "id" = 'it''s' AND "k" = '2'"#);
        let (sql, rank) = merged_snapshot(&[a.clone(), b]).unwrap();
        assert_eq!(rank, "CASE WHEN (\"id\" = '1') THEN 0 WHEN (\"id\" = 'it''s' AND \"k\" = '2') THEN 1 END");
        assert_eq!(sql.trim(), "SELECT * FROM \"t\"\nWHERE (\"id\" = '1') OR (\"id\" = 'it''s' AND \"k\" = '2')");
        assert_eq!(merged_snapshot(&[a.clone()]), None);
        for other in [
            r#"DELETE FROM "t" WHERE "id" = '1' OR "id" = '2'"#,
            r#"DELETE FROM "t" WHERE "id" = E'a\\b'"#,
            r#"DELETE FROM "t" WHERE "id" > '1'"#,
            r#"DELETE FROM "t" WHERE id = 1"#,
            r#"DELETE FROM "t" AS x WHERE "id" = '1'"#,
            r#"DELETE FROM "t" WHERE "id" = (SELECT '1')"#,
        ] {
            assert_eq!(merged_snapshot(&[a.clone(), q(other)]), None, "{other}");
        }
    }
    use Dialect::*;

    fn snap(op: WriteOp, pk: &[&str]) -> Snapshot {
        Snapshot {
            table: "public.\"Orders\"".into(),
            op,
            columns: vec!["id".into(), "status".into(), "note".into()],
            rows: vec![
                vec![Some("1".into()), Some("paid".into()), None],
                vec![Some("2".into()), Some("it's".into()), Some("x".into())],
            ],
            primary_key: pk.iter().map(|s| s.to_string()).collect(),
            literal: vec![],
            generated: vec![],
            identity_always: false,
        }
    }

    #[test]
    fn literal_columns_are_used_verbatim_when_well_formed() {
        let mut s = snap(WriteOp::Delete, &[]);
        s.literal = vec![true, true, true];
        s.rows = vec![vec![Some("1".into()), Some("X'00FF'".into()), Some("'it''s'".into())]];
        assert_eq!(
            statements(&s, Sqlite).unwrap()[0],
            "INSERT INTO public.\"Orders\" (\"id\", \"status\", \"note\") VALUES (1, X'00FF', 'it''s')"
        );
        // 不规整的「字面量」当普通文本转义
        s.rows = vec![vec![Some("1); DROP TABLE x; --".into()), Some("X'0G'".into()), Some("'a' || 'b'".into())]];
        let out = &statements(&s, Sqlite).unwrap()[0];
        assert!(out.contains("'1); DROP TABLE x; --'"), "{out}");
        assert!(out.contains("'X''0G'''"), "{out}");
        assert!(out.contains("'''a'' || ''b'''"), "{out}");
        for ok in ["NULL", "-1.5e3", "X''", "''", "'a''b'"] {
            assert!(plain_literal(ok), "{ok}");
        }
        for bad in ["1 OR 1", "'a' 'b'", "X'ABC'", "0x00", ""] {
            assert!(!plain_literal(bad), "{bad}");
        }
    }

    #[test]
    fn delete_becomes_inserts_of_the_original_rows() {
        let s = statements(&snap(WriteOp::Delete, &[]), Pg).unwrap();
        assert_eq!(
            s,
            vec![
                "INSERT INTO public.\"Orders\" (\"id\", \"status\", \"note\") VALUES ('1', 'paid', NULL)",
                "INSERT INTO public.\"Orders\" (\"id\", \"status\", \"note\") VALUES ('2', 'it''s', 'x')",
            ]
        );
        // MySQL 的标识符与反斜杠转义
        let s = statements(&snap(WriteOp::Delete, &[]), Mysql).unwrap();
        assert!(s[0].contains("(`id`, `status`, `note`)"), "{}", s[0]);
        // 生成列插回时略过;PG 的 GENERATED ALWAYS 标识列要 OVERRIDING SYSTEM VALUE
        let mut g = snap(WriteOp::Delete, &[]);
        g.generated = vec!["status".into()];
        g.identity_always = true;
        let s = statements(&g, Pg).unwrap();
        assert_eq!(s[0], "INSERT INTO public.\"Orders\" (\"id\", \"note\") OVERRIDING SYSTEM VALUE VALUES ('1', NULL)");
        let s = statements(&g, Mysql).unwrap();
        assert_eq!(s[1], "INSERT INTO public.\"Orders\" (`id`, `note`) VALUES ('2', 'x')");
    }

    #[test]
    fn update_restores_assigned_columns_by_primary_key() {
        let op = WriteOp::Update { set_columns: Some(vec!["STATUS".into()]) };
        let s = statements(&snap(op, &["id"]), Sqlite).unwrap();
        assert_eq!(
            s,
            vec![
                "UPDATE public.\"Orders\" SET \"status\" = 'paid' WHERE \"id\" = '1'",
                "UPDATE public.\"Orders\" SET \"status\" = 'it''s' WHERE \"id\" = '2'",
            ]
        );
    }

    #[test]
    fn display_values_and_key_literals() {
        let mut s = snap(WriteOp::Delete, &["id"]);
        s.literal = vec![true, true, true];
        s.rows = vec![vec![Some("7".into()), Some("'it''s'".into()), Some("NULL".into())]];
        assert_eq!(display_value(&s, &s.rows[0], 0).as_deref(), Some("7"));
        assert_eq!(display_value(&s, &s.rows[0], 1).as_deref(), Some("it's"));
        assert_eq!(display_value(&s, &s.rows[0], 2), None);
        let keys = key_literals(&s, &["ID".into()], Sqlite).unwrap();
        assert_eq!(keys, vec![vec!["7".to_string()]]);
        assert!(key_literals(&s, &["missing".into()], Sqlite).is_none());
        let sql = count_keys_sql("t", &["id".into(), "k".into()], &[vec!["1".into(), "'a'".into()], vec!["2".into(), "'b'".into()]], Pg);
        assert_eq!(sql, "SELECT COUNT(*) FROM t WHERE (\"id\" = 1 AND \"k\" = 'a') OR (\"id\" = 2 AND \"k\" = 'b')");
    }

    #[test]
    fn what_cannot_be_undone() {
        let upd = |cols: Option<Vec<&str>>| WriteOp::Update { set_columns: cols.map(|c| c.into_iter().map(String::from).collect()) };
        assert_eq!(statements(&snap(upd(Some(vec!["status"])), &[]), Pg), Err(Unsupported::NoPrimaryKey));
        assert_eq!(statements(&snap(upd(Some(vec!["id"])), &["id"]), Pg), Err(Unsupported::ChangesPrimaryKey));
        assert_eq!(statements(&snap(upd(None), &["id"]), Pg), Err(Unsupported::UnknownColumns));
        assert_eq!(statements(&snap(upd(Some(vec!["missing"])), &["id"]), Pg), Err(Unsupported::UnknownColumns));
        assert_eq!(statements(&snap(WriteOp::WholeTable, &["id"]), Pg), Err(Unsupported::WholeTable));
    }

    #[test]
    fn fingerprints_distinguish_null_and_boundaries() {
        let a = row_fingerprint(&[Some("ab".into()), Some("c".into())]);
        let b = row_fingerprint(&[Some("a".into()), Some("bc".into())]);
        let c = row_fingerprint(&[None, Some("c".into())]);
        let d = row_fingerprint(&[Some(String::new()), Some("c".into())]);
        assert_ne!(a, b);
        assert_ne!(c, d);
        assert_eq!(a, row_fingerprint(&[Some("ab".into()), Some("c".into())]));
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn unmatched_is_a_multiset_difference() {
        let f = |s: &str| s.to_string();
        assert_eq!(unmatched_fingerprints(&[f("a"), f("b")], &[f("b"), f("a")]), 0);
        assert_eq!(unmatched_fingerprints(&[f("a"), f("a")], &[f("a"), f("c")]), 1);
        assert_eq!(unmatched_fingerprints(&[f("a"), f("b")], &[]), 2);
    }
}
