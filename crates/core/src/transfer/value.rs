//! 值的搬运:源库按文本读出(二进制先转十六进制、PG 数组转 JSON),
//! 再按列的逻辑类型写成目标方言的字面量(布尔、二进制、时间格式、JSON 各有各的写法)。

use super::mapping::{is_number, SrcColumn, Ty};
use crate::sql::build::{ident, literal as quoted};
use crate::sql::Dialect;

/// 值的转换方式(由源列的逻辑类型决定)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conv {
    Text,
    Number,
    Bool,
    /// 源端已读成十六进制
    Binary,
    Date,
    Time,
    DateTime,
    DateTimeTz,
    Json,
    /// MySQL 空间类型:源端读成 WKT
    Geometry,
    /// 只用于追加:数值列写进 PG boolean 列,非零为真
    NumBool,
}

pub fn conv_of(ty: &Ty) -> Conv {
    match ty {
        Ty::SmallInt | Ty::Int | Ty::BigInt | Ty::UBigInt | Ty::Decimal(_) | Ty::Real | Ty::Double => Conv::Number,
        Ty::Bool => Conv::Bool,
        Ty::Binary => Conv::Binary,
        Ty::Date => Conv::Date,
        Ty::Time => Conv::Time,
        Ty::DateTime => Conv::DateTime,
        Ty::DateTimeTz => Conv::DateTimeTz,
        Ty::Json | Ty::Array => Conv::Json,
        Ty::Geometry => Conv::Geometry,
        Ty::Char(_) | Ty::Varchar(_) | Ty::Text | Ty::Uuid | Ty::Enum(_) | Ty::Other(_) => Conv::Text,
    }
}

/// 追加到已有表时写值的方式:只处理布尔和数值互换这一类(源列按布尔读、目标列是数值,或反过来写进 PG boolean),
/// 其余一律按源列写,交给目标库自己转换,避免改动原本能写对的值。
pub fn append_conv(src: Conv, dst: Conv, target: Dialect) -> Conv {
    match (src, dst) {
        // 如 MySQL tinyint(1) 读成布尔,追加进 PG integer:写 1 / 0
        (Conv::Bool, Conv::Number) => Conv::Number,
        // 整数追加进 PG boolean(MySQL / SQLite 的布尔就是整数,原样写即可)
        (Conv::Number, Conv::Bool) if target == Dialect::Pg => Conv::NumBool,
        _ => src,
    }
}

/// 源端 SELECT 里这一列的表达式:二进制读成十六进制、PG 数组(目标不是 PG)读成 JSON、
/// money 读成数值、MySQL 的 BIT 读成整数、空间类型读成 WKT;其余直接读列。
pub fn select_expr(src: Dialect, target: Dialect, c: &SrcColumn, ty: &Ty) -> String {
    let q = ident(&c.name, src);
    match (src, ty) {
        (Dialect::Pg, Ty::Binary) => format!("encode({q}, 'hex')"),
        (Dialect::Pg, Ty::Array) if target != Dialect::Pg => format!("array_to_json({q})::text"),
        (Dialect::Pg, _) if c.base == "money" => format!("{q}::numeric::text"),
        (Dialect::Mysql, Ty::Binary) => format!("HEX({q})"),
        (Dialect::Mysql, Ty::Geometry) => format!("ST_AsText({q})"),
        (Dialect::Mysql, _) if c.base == "bit" => format!("CAST({q} AS UNSIGNED)"),
        // SQLite 的 hex(NULL) 是空串,NULL 要原样留着
        (Dialect::Sqlite, Ty::Binary) => format!("CASE WHEN {q} IS NULL THEN NULL ELSE hex({q}) END"),
        _ => q,
    }
}

/// 写成目标字面量的结果:`nulled` 为目标库存不下、换成了 NULL(MySQL 的零日期、PG 的无穷大等)。
#[derive(Debug, Clone, PartialEq)]
pub struct Lit {
    pub sql: String,
    pub nulled: bool,
}

fn lit(sql: String) -> Lit {
    Lit { sql, nulled: false }
}

fn nulled() -> Lit {
    Lit { sql: "NULL".into(), nulled: true }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "1" | "y" | "yes" | "on" => Some(true),
        "f" | "false" | "0" | "n" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// MySQL 的「零日期」(0000-00-00、2020-00-15 之类),其他库存不下。
fn zero_date(v: &str) -> bool {
    let b = v.as_bytes();
    // 按字节取:值里可能有多字节字符,切不到字符边界就不是日期
    b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && (&b[0..4] == b"0000" || &b[5..7] == b"00" || &b[8..10] == b"00")
}

fn infinite(v: &str) -> bool {
    let l = v.trim().to_ascii_lowercase();
    l == "infinity" || l == "-infinity"
}

/// 拆出时间里的时区偏移(秒):`… 10:00:00+08`、`+08:00`、`+0800`、`Z`。只看日期之后的部分。
fn split_offset(v: &str) -> (&str, Option<i32>) {
    let v = v.trim();
    if v.len() <= 10 {
        return (v, None);
    }
    if let Some(head) = v.strip_suffix('Z').or_else(|| v.strip_suffix('z')) {
        return (head.trim_end(), Some(0));
    }
    let tail_start = 10;
    // 第 10 个字节可能落在多字节字符中间:那就不是时间,原样返回
    let Some(pos) = v.get(tail_start..).and_then(|tail| tail.rfind(['+', '-'])).map(|p| p + tail_start) else {
        return (v, None);
    };
    let sign = if &v[pos..pos + 1] == "-" { -1 } else { 1 };
    let digits: String = v[pos + 1..].chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || !v[pos + 1..].chars().all(|c| c.is_ascii_digit() || c == ':') {
        return (v, None);
    }
    let (h, m, s) = match digits.len() {
        1 | 2 => (digits.parse::<i32>().ok(), Some(0), 0),
        4 => (digits[..2].parse().ok(), digits[2..].parse().ok(), 0),
        6 => (digits[..2].parse().ok(), digits[2..4].parse().ok(), digits[4..].parse().unwrap_or(0)),
        _ => (None, None, 0),
    };
    match (h, m) {
        (Some(h), Some(m)) => (v[..pos].trim_end(), Some(sign * (h * 3600 + m * 60 + s))),
        _ => (v, None),
    }
}

fn parse_naive(v: &str) -> Option<chrono::NaiveDateTime> {
    let v = v.trim().replace('T', " ");
    chrono::NaiveDateTime::parse_from_str(&v, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(&v, "%Y-%m-%d %H:%M"))
        .ok()
}

fn fmt_naive(t: chrono::NaiveDateTime) -> String {
    let base = t.format("%Y-%m-%d %H:%M:%S").to_string();
    let us = t.and_utc().timestamp_subsec_micros();
    if us == 0 {
        base
    } else {
        format!("{base}.{us:06}").trim_end_matches('0').to_string()
    }
}

/// 带偏移的时间 → UTC 的不带时区写法(MySQL DATETIME 存不了时区)。解析不了就只去掉偏移。
fn to_utc_naive(v: &str) -> String {
    let (naive, off) = split_offset(v);
    match (parse_naive(naive), off) {
        (Some(t), Some(off)) => fmt_naive(t - chrono::Duration::seconds(off as i64)),
        _ => naive.to_string(),
    }
}

/// SQLite 里常把时间存成 Unix 时间戳(秒或毫秒):换成 `YYYY-MM-DD HH:MM:SS`(UTC)。
fn from_epoch(v: &str) -> Option<chrono::NaiveDateTime> {
    if !is_number(v) {
        return None;
    }
    if let Ok(n) = v.parse::<i64>() {
        let d = if n.abs() > 100_000_000_000 {
            chrono::DateTime::from_timestamp_millis(n)
        } else {
            chrono::DateTime::from_timestamp(n, 0)
        };
        return d.map(|d| d.naive_utc());
    }
    let secs: f64 = v.parse().ok()?;
    let whole = secs.floor();
    let micros = ((secs - whole) * 1e6).round().min(999_999.0) as u32;
    chrono::DateTime::from_timestamp(whole as i64, micros * 1000).map(|d| d.naive_utc())
}

/// `+00` → `+00:00`(SQLite 里存成更常见的 ISO 写法)。
fn normalize_offset(v: &str) -> String {
    let (naive, off) = split_offset(v);
    match off {
        Some(o) if naive.len() < v.trim().len() => {
            let sign = if o < 0 { '-' } else { '+' };
            let o = o.abs();
            format!("{naive}{sign}{:02}:{:02}", o / 3600, (o % 3600) / 60)
        }
        _ => v.to_string(),
    }
}

/// 一个单元格 → 目标方言的字面量。
pub fn literal(v: Option<&str>, conv: Conv, src: Dialect, dst: Dialect) -> Lit {
    let Some(v) = v else { return lit("NULL".into()) };
    match conv {
        Conv::Text | Conv::Json => lit(quoted(v, dst)),
        Conv::Number => {
            let t = v.trim();
            if is_number(t) {
                lit(t.to_string())
            } else if matches!(t.to_ascii_lowercase().as_str(), "nan" | "infinity" | "-infinity" | "inf" | "-inf") {
                if dst == Dialect::Pg { lit(quoted(t, dst)) } else { nulled() }
            } else if let Some(b) = parse_bool(t) {
                lit(if b { "1".into() } else { "0".into() })
            } else {
                lit(quoted(t, dst))
            }
        }
        Conv::NumBool => {
            let t = v.trim();
            match parse_bool(t).or_else(|| if is_number(t) { t.parse::<f64>().ok().map(|n| n != 0.0) } else { None }) {
                Some(true) => lit("TRUE".into()),
                Some(false) => lit("FALSE".into()),
                None => lit(quoted(v, dst)),
            }
        }
        Conv::Bool => match parse_bool(v) {
            Some(b) => lit(match (dst, b) {
                (Dialect::Pg, true) => "TRUE".into(),
                (Dialect::Pg, false) => "FALSE".into(),
                (_, true) => "1".into(),
                (_, false) => "0".into(),
            }),
            None => lit(quoted(v, dst)),
        },
        Conv::Binary => {
            let hex: String = v.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_ascii_lowercase();
            match dst {
                Dialect::Pg => lit(format!("'\\x{hex}'::bytea")),
                _ => lit(format!("X'{hex}'")),
            }
        }
        Conv::Geometry => match dst {
            Dialect::Mysql => lit(format!("ST_GeomFromText({})", quoted(v, dst))),
            _ => lit(quoted(v, dst)),
        },
        Conv::Time => lit(quoted(v, dst)),
        Conv::Date | Conv::DateTime | Conv::DateTimeTz => temporal(v, conv, src, dst),
    }
}

fn temporal(v: &str, conv: Conv, src: Dialect, dst: Dialect) -> Lit {
    if dst != Dialect::Mysql && zero_date(v) {
        return nulled();
    }
    if dst != Dialect::Pg && infinite(v) {
        return nulled();
    }
    if src == Dialect::Sqlite && dst != Dialect::Sqlite {
        if let Some(t) = from_epoch(v.trim()) {
            let s = match conv {
                Conv::Date => t.format("%Y-%m-%d").to_string(),
                Conv::DateTimeTz if dst == Dialect::Pg => format!("{}+00", fmt_naive(t)),
                _ => fmt_naive(t),
            };
            return lit(quoted(&s, dst));
        }
    }
    let out = match (conv, dst) {
        (Conv::Date, _) => v.to_string(),
        // MySQL 的 TIMESTAMP 在 UTC 会话里读出,写进 PG 的 timestamptz 要标明是 UTC
        (Conv::DateTimeTz, Dialect::Pg) if src == Dialect::Mysql && split_offset(v).1.is_none() => {
            format!("{}+00", v.trim())
        }
        (Conv::DateTimeTz, Dialect::Pg) => v.to_string(),
        (_, Dialect::Mysql) => {
            if split_offset(v).1.is_some() {
                to_utc_naive(v)
            } else {
                v.to_string()
            }
        }
        (Conv::DateTimeTz, Dialect::Sqlite) => normalize_offset(v),
        _ => v.to_string(),
    };
    lit(quoted(&out, dst))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::{Mysql, Pg, Sqlite};

    #[test]
    fn zero_date_tolerates_non_ascii() {
        assert!(zero_date("0000-00-00 00:00:00"));
        assert!(zero_date("2020-00-15"));
        assert!(!zero_date("2020-01-15"));
        assert!(!zero_date("2020-01-0é"));
        assert!(!zero_date("名字-名字-名字"));
    }

    fn l(v: &str, conv: Conv, src: Dialect, dst: Dialect) -> String {
        literal(Some(v), conv, src, dst).sql
    }

    #[test]
    fn null_stays_null() {
        assert_eq!(literal(None, Conv::Number, Pg, Mysql), Lit { sql: "NULL".into(), nulled: false });
    }

    #[test]
    fn booleans() {
        assert_eq!(l("t", Conv::Bool, Pg, Mysql), "1");
        assert_eq!(l("f", Conv::Bool, Pg, Sqlite), "0");
        assert_eq!(l("1", Conv::Bool, Mysql, Pg), "TRUE");
        assert_eq!(l("0", Conv::Bool, Sqlite, Pg), "FALSE");
        assert_eq!(l("true", Conv::Bool, Sqlite, Mysql), "1");
    }

    #[test]
    fn append_follows_target_column_type() {
        // MySQL tinyint(1)(读成布尔)追加进 PG integer:写成 1 / 0,不能写 TRUE
        let c = append_conv(Conv::Bool, Conv::Number, Pg);
        assert_eq!(c, Conv::Number);
        assert_eq!(l("1", c, Mysql, Pg), "1");
        assert_eq!(l("0", c, Mysql, Pg), "0");
        // PG boolean 追加进 MySQL INT
        let c = append_conv(Conv::Bool, Conv::Number, Mysql);
        assert_eq!(l("t", c, Pg, Mysql), "1");
        assert_eq!(l("f", c, Pg, Mysql), "0");
        // 整数追加进 PG boolean:非零即真
        let c = append_conv(Conv::Number, Conv::Bool, Pg);
        assert_eq!(c, Conv::NumBool);
        assert_eq!(l("1", c, Mysql, Pg), "TRUE");
        assert_eq!(l("0", c, Sqlite, Pg), "FALSE");
        assert_eq!(l("2", c, Mysql, Pg), "TRUE");
        // 整数追加进 MySQL tinyint(1):原样写,5 仍是 5
        assert_eq!(append_conv(Conv::Number, Conv::Bool, Mysql), Conv::Number);
        assert_eq!(l("5", Conv::Number, Mysql, Mysql), "5");
        // 其余组合按源列写
        assert_eq!(append_conv(Conv::Text, Conv::Number, Pg), Conv::Text);
        assert_eq!(append_conv(Conv::Text, Conv::DateTimeTz, Pg), Conv::Text);
        assert_eq!(append_conv(Conv::DateTimeTz, Conv::Date, Mysql), Conv::DateTimeTz);
        assert_eq!(append_conv(Conv::Binary, Conv::Text, Pg), Conv::Binary);
        // 建表 / 删除重建走 Bool:tinyint(1) 里的 2 原样写,不压成 1
        assert_eq!(l("2", Conv::Bool, Mysql, Mysql), "'2'");
    }

    #[test]
    fn numbers_unquoted_and_special_values() {
        assert_eq!(l("42", Conv::Number, Mysql, Pg), "42");
        assert_eq!(l("-1.5e10", Conv::Number, Pg, Mysql), "-1.5e10");
        assert_eq!(l("18446744073709551615", Conv::Number, Mysql, Pg), "18446744073709551615");
        assert_eq!(l("NaN", Conv::Number, Pg, Pg), "'NaN'");
        assert_eq!(literal(Some("Infinity"), Conv::Number, Pg, Mysql, ).nulled, true);
        // SQLite 的动态类型:整数列里存了文本,原样当字符串写
        assert_eq!(l("abc", Conv::Number, Sqlite, Pg), "'abc'");
    }

    #[test]
    fn text_escaping_per_dialect() {
        assert_eq!(l("it's", Conv::Text, Pg, Mysql), "'it''s'");
        assert_eq!(l("a\\b", Conv::Text, Pg, Mysql), "'a\\\\b'");
        assert_eq!(l("a\\b", Conv::Text, Mysql, Pg), "E'a\\\\b'");
        assert_eq!(l("中文 ✓", Conv::Text, Sqlite, Pg), "'中文 ✓'");
        assert_eq!(l("{\"a\": [1, 2]}", Conv::Json, Mysql, Pg), "'{\"a\": [1, 2]}'");
    }

    #[test]
    fn binary_from_hex() {
        assert_eq!(l("DEADBEEF", Conv::Binary, Mysql, Pg), "'\\xdeadbeef'::bytea");
        assert_eq!(l("00ff", Conv::Binary, Pg, Mysql), "X'00ff'");
        assert_eq!(l("", Conv::Binary, Pg, Sqlite), "X''");
    }

    #[test]
    fn timestamps_with_time_zones() {
        // PG timestamptz(UTC 会话)→ MySQL DATETIME:去掉偏移
        assert_eq!(l("2024-03-01 12:30:00.5+00", Conv::DateTimeTz, Pg, Mysql), "'2024-03-01 12:30:00.5'");
        // 非 UTC 偏移:换算成 UTC
        assert_eq!(l("2024-03-01 08:00:00+08:00", Conv::DateTimeTz, Sqlite, Mysql), "'2024-03-01 00:00:00'");
        assert_eq!(l("2024-03-01T08:00:00Z", Conv::DateTime, Sqlite, Mysql), "'2024-03-01 08:00:00'");
        // MySQL TIMESTAMP(UTC 会话读出)→ PG timestamptz:补上 +00
        assert_eq!(l("2024-03-01 12:30:00", Conv::DateTimeTz, Mysql, Pg), "'2024-03-01 12:30:00+00'");
        assert_eq!(l("2024-03-01 12:30:00+00", Conv::DateTimeTz, Pg, Sqlite), "'2024-03-01 12:30:00+00:00'");
        assert_eq!(l("2024-03-01 12:30:00-05:30", Conv::DateTimeTz, Pg, Pg), "'2024-03-01 12:30:00-05:30'");
        // 日期本身的 '-' 不算偏移
        assert_eq!(l("2024-03-01", Conv::Date, Pg, Mysql), "'2024-03-01'");
    }

    #[test]
    fn unrepresentable_dates_become_null() {
        assert!(literal(Some("0000-00-00 00:00:00"), Conv::DateTime, Mysql, Pg).nulled);
        assert!(literal(Some("2020-00-15"), Conv::Date, Mysql, Sqlite).nulled);
        assert!(!literal(Some("0000-00-00"), Conv::Date, Mysql, Mysql).nulled);
        assert!(literal(Some("infinity"), Conv::DateTimeTz, Pg, Mysql).nulled);
        assert_eq!(l("infinity", Conv::DateTime, Pg, Pg), "'infinity'");
    }

    #[test]
    fn sqlite_epoch_numbers() {
        assert_eq!(l("1700000000", Conv::DateTime, Sqlite, Pg), "'2023-11-14 22:13:20'");
        assert_eq!(l("1700000000123", Conv::DateTime, Sqlite, Mysql), "'2023-11-14 22:13:20.123'");
        assert_eq!(l("1700000000", Conv::DateTimeTz, Sqlite, Pg), "'2023-11-14 22:13:20+00'");
        assert_eq!(l("1700000000", Conv::Date, Sqlite, Mysql), "'2023-11-14'");
        assert_eq!(l("1700000000", Conv::DateTime, Sqlite, Sqlite), "'1700000000'");
    }

    #[test]
    fn geometry_wkt() {
        assert_eq!(l("POINT(1 2)", Conv::Geometry, Mysql, Mysql), "ST_GeomFromText('POINT(1 2)')");
        assert_eq!(l("POINT(1 2)", Conv::Geometry, Mysql, Pg), "'POINT(1 2)'");
    }

    #[test]
    fn select_expressions() {
        let c = |name: &str, base: &str| SrcColumn { name: name.into(), base: base.into(), ..Default::default() };
        assert_eq!(select_expr(Pg, Mysql, &c("b", "bytea"), &Ty::Binary), "encode(\"b\", 'hex')");
        assert_eq!(select_expr(Mysql, Pg, &c("b", "blob"), &Ty::Binary), "HEX(`b`)");
        assert_eq!(select_expr(Sqlite, Pg, &c("b", "blob"), &Ty::Binary), "CASE WHEN \"b\" IS NULL THEN NULL ELSE hex(\"b\") END");
        assert_eq!(select_expr(Pg, Sqlite, &c("a", "int4"), &Ty::Array), "array_to_json(\"a\")::text");
        assert_eq!(select_expr(Pg, Pg, &c("a", "int4"), &Ty::Array), "\"a\"");
        assert_eq!(select_expr(Pg, Mysql, &c("m", "money"), &Ty::Decimal(Some((19, 2)))), "\"m\"::numeric::text");
        assert_eq!(select_expr(Mysql, Pg, &c("f", "bit"), &Ty::Bool), "CAST(`f` AS UNSIGNED)");
        assert_eq!(select_expr(Mysql, Sqlite, &c("g", "point"), &Ty::Geometry), "ST_AsText(`g`)");
    }

    #[test]
    fn offsets_parse() {
        assert_eq!(split_offset("2024-01-01 10:00:00+08"), ("2024-01-01 10:00:00", Some(8 * 3600)));
        assert_eq!(split_offset("2024-01-01 10:00:00-0530"), ("2024-01-01 10:00:00", Some(-(5 * 3600 + 1800))));
        assert_eq!(split_offset("2024-01-01"), ("2024-01-01", None));
        // 第 10 个字节落在多字节字符中间:不是时间,原样返回,不能 panic
        assert_eq!(split_offset("2020-01-0é 10:00"), ("2020-01-0é 10:00", None));
        assert_eq!(split_offset("名字名字名字名字"), ("名字名字名字名字", None));
        assert_eq!(split_offset("2024-01-01 10:00:00"), ("2024-01-01 10:00:00", None));
    }
}
