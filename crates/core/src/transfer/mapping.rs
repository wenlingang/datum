//! 跨库类型映射:源列(各方言的类型写法)→ 中间的逻辑类型 → 目标方言的类型写法;默认值同样换写法。
//!
//! 同种数据库之间(PG → PG 等)内置类型原样照搬,只有目标库里不一定有的东西(PG 自定义枚举、
//! 序列、扩展类型)才走逻辑类型。跨库时按下面的表换写法,降级(精度、时区、数组)给出提示。

use crate::sql::build::literal;
use crate::sql::Dialect;
use regex::Regex;
use rust_i18n::t;
use std::sync::LazyLock;

/// 从源库读出的一列。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SrcColumn {
    pub name: String,
    /// 完整类型写法:PG 的 format_type、MySQL 的 COLUMN_TYPE、SQLite 的声明类型
    pub raw_type: String,
    /// 小写的基础类型名:PG 的 typname(数组为元素类型名)、MySQL 的 DATA_TYPE、SQLite 声明类型
    pub base: String,
    pub not_null: bool,
    /// 源方言里的默认值表达式(MySQL 已按类型补好引号)
    pub default: Option<String>,
    /// 自增 / 序列 / 标识列 / SQLite 的 INTEGER PRIMARY KEY
    pub auto_inc: bool,
    /// 枚举的取值(PG 自定义枚举、MySQL ENUM)
    pub enum_values: Vec<String>,
    /// PG:类型在 pg_catalog 里(目标 PG 库一定有);其他方言恒为 true
    pub builtin: bool,
    /// PG 数组列
    pub is_array: bool,
    /// MySQL 的 ON UPDATE CURRENT_TIMESTAMP 子句
    pub on_update: Option<String>,
    /// 计算列(复制时按普通列写入算好的值)
    pub generated: bool,
}

/// 中间的逻辑类型。
#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    SmallInt,
    Int,
    BigInt,
    /// MySQL BIGINT UNSIGNED(PG 里没有对应整数,用 numeric(20,0))
    UBigInt,
    Decimal(Option<(u32, u32)>),
    Real,
    Double,
    Bool,
    Char(Option<u32>),
    Varchar(Option<u32>),
    Text,
    Date,
    Time,
    DateTime,
    DateTimeTz,
    Json,
    Uuid,
    Binary,
    Enum(Vec<String>),
    /// PG 数组(其他库存成 JSON 文本)
    Array,
    /// MySQL 空间类型(其他库存成 WKT 文本)
    Geometry,
    /// 认不出的类型:按文本复制
    Other(String),
}

/// 映射时的提示(给界面看的文案用 [`Warn::message`])。
#[derive(Debug, Clone, PartialEq)]
pub enum Warn {
    /// 类型降级:如 timestamptz → DATETIME(按 UTC 存)、数组 → JSON
    Downgrade { column: String, from: String, to: String, why: &'static str },
    /// 认不出的类型按文本复制
    Unknown { column: String, from: String },
    /// 默认值无法换写法,已去掉
    DefaultDropped { column: String, default: String },
    /// MySQL 的 ON UPDATE 子句在目标库里没有对应写法
    OnUpdateDropped { column: String },
    /// 计算列按普通列复制
    Generated { column: String },
    /// 索引里有表达式 / 部分索引 / 全文索引,没有复制
    IndexSkipped { index: String },
    /// 外键引用的表不在本次迁移里
    FkSkipped { name: String, ref_table: String },
    /// MySQL 上 TEXT / BLOB 列建索引只能取前缀
    IndexPrefix { index: String, column: String },
}

impl Warn {
    pub fn message(&self) -> String {
        match self {
            Warn::Downgrade { column, from, to, why } => {
                let reason = t!(format!("core.transfer.why_{why}"));
                t!("core.transfer.warn_downgrade", column = column, from = from, to = to, why = reason).to_string()
            }
            Warn::Unknown { column, from } => t!("core.transfer.warn_unknown", column = column, from = from).to_string(),
            Warn::DefaultDropped { column, default } => {
                t!("core.transfer.warn_default_dropped", column = column, default = default).to_string()
            }
            Warn::OnUpdateDropped { column } => t!("core.transfer.warn_on_update", column = column).to_string(),
            Warn::Generated { column } => t!("core.transfer.warn_generated", column = column).to_string(),
            Warn::IndexSkipped { index } => t!("core.transfer.warn_index_skipped", index = index).to_string(),
            Warn::FkSkipped { name, ref_table } => {
                t!("core.transfer.warn_fk_skipped", name = name, table = ref_table).to_string()
            }
            Warn::IndexPrefix { index, column } => {
                t!("core.transfer.warn_index_prefix", index = index, column = column).to_string()
            }
        }
    }
}

static PARAMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(\s*(\d+)\s*(?:,\s*(\d+)\s*)?\)").unwrap());

/// 类型写法里的括号参数:`varchar(32)` → (32, None),`numeric(10,2)` → (10, Some(2))。
fn params(raw: &str) -> Option<(u32, Option<u32>)> {
    let c = PARAMS.captures(raw)?;
    let a = c.get(1)?.as_str().parse().ok()?;
    let b = c.get(2).and_then(|m| m.as_str().parse().ok());
    Some((a, b))
}

fn len_of(raw: &str) -> Option<u32> {
    params(raw).map(|(n, _)| n)
}

fn decimal_of(raw: &str) -> Option<(u32, u32)> {
    params(raw).map(|(p, s)| (p, s.unwrap_or(0)))
}

/// 源列 → 逻辑类型。
pub fn logical(src: Dialect, c: &SrcColumn) -> Ty {
    let raw = c.raw_type.to_ascii_lowercase();
    match src {
        Dialect::Pg => pg_logical(c, &raw),
        Dialect::Mysql => mysql_logical(c, &raw),
        Dialect::Sqlite => sqlite_logical(&raw),
    }
}

fn pg_logical(c: &SrcColumn, raw: &str) -> Ty {
    if c.is_array {
        return Ty::Array;
    }
    if !c.enum_values.is_empty() {
        return Ty::Enum(c.enum_values.clone());
    }
    match c.base.as_str() {
        "int2" => Ty::SmallInt,
        "int4" => Ty::Int,
        "int8" => Ty::BigInt,
        "numeric" => Ty::Decimal(decimal_of(raw)),
        "money" => Ty::Decimal(Some((19, 2))),
        "float4" => Ty::Real,
        "float8" => Ty::Double,
        "bool" => Ty::Bool,
        "bpchar" | "char" => Ty::Char(len_of(raw)),
        "varchar" => Ty::Varchar(len_of(raw)),
        "text" | "citext" | "name" => Ty::Text,
        "date" => Ty::Date,
        "time" | "timetz" => Ty::Time,
        "timestamp" => Ty::DateTime,
        "timestamptz" => Ty::DateTimeTz,
        "json" | "jsonb" => Ty::Json,
        "uuid" => Ty::Uuid,
        "bytea" => Ty::Binary,
        _ => Ty::Other(c.raw_type.clone()),
    }
}

fn mysql_logical(c: &SrcColumn, raw: &str) -> Ty {
    let unsigned = raw.contains("unsigned");
    match c.base.as_str() {
        "tinyint" if raw.starts_with("tinyint(1)") && !unsigned => Ty::Bool,
        "bit" if len_of(raw).unwrap_or(1) == 1 => Ty::Bool,
        "bit" => Ty::BigInt,
        "tinyint" => Ty::SmallInt,
        "smallint" if unsigned => Ty::Int,
        "smallint" | "year" => Ty::SmallInt,
        "mediumint" => Ty::Int,
        "int" | "integer" if unsigned => Ty::BigInt,
        "int" | "integer" => Ty::Int,
        "bigint" if unsigned => Ty::UBigInt,
        "bigint" => Ty::BigInt,
        "decimal" | "numeric" => Ty::Decimal(decimal_of(raw)),
        "float" => Ty::Real,
        "double" | "real" => Ty::Double,
        "char" => Ty::Char(len_of(raw)),
        "varchar" => Ty::Varchar(len_of(raw)),
        "tinytext" | "text" | "mediumtext" | "longtext" | "set" => Ty::Text,
        "date" => Ty::Date,
        "time" => Ty::Time,
        "datetime" => Ty::DateTime,
        // 读取会话把 time_zone 设成 UTC,TIMESTAMP 读出来就是 UTC 时间
        "timestamp" => Ty::DateTimeTz,
        "json" => Ty::Json,
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => Ty::Binary,
        "enum" => Ty::Enum(c.enum_values.clone()),
        "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon"
        | "geometrycollection" | "geomcollection" => Ty::Geometry,
        _ => Ty::Other(c.raw_type.clone()),
    }
}

/// SQLite 的声明类型随便写:按类型亲和性规则(含 INT → 整数、CHAR/CLOB/TEXT → 文本……)
/// 再加上常见的写法(BOOLEAN、DATETIME、JSON、UUID)。
fn sqlite_logical(raw: &str) -> Ty {
    let r = raw.trim();
    let has = |s: &str| r.contains(s);
    if r.is_empty() {
        return Ty::Other(String::new());
    }
    if has("bool") {
        return Ty::Bool;
    }
    if has("int") {
        return if has("tinyint") || has("smallint") || has("int2") { Ty::SmallInt } else { Ty::BigInt };
    }
    if has("uuid") || has("guid") {
        return Ty::Uuid;
    }
    if has("json") {
        return Ty::Json;
    }
    if has("char") || has("clob") || has("text") || has("string") {
        let n = len_of(r);
        if has("varchar") || has("varying") {
            return Ty::Varchar(n);
        }
        if has("char") && n.is_some() {
            return Ty::Char(n);
        }
        return Ty::Text;
    }
    if has("blob") || has("binary") || has("bytea") {
        return Ty::Binary;
    }
    if has("timestamptz") || has("with time zone") {
        return Ty::DateTimeTz;
    }
    if has("datetime") || has("timestamp") {
        return Ty::DateTime;
    }
    if has("date") {
        return Ty::Date;
    }
    if has("time") {
        return Ty::Time;
    }
    if has("real") || has("floa") || has("doub") {
        return Ty::Double;
    }
    if has("decimal") || has("numeric") || has("money") {
        return Ty::Decimal(decimal_of(r));
    }
    Ty::Other(raw.to_string())
}

/// 渲染目标类型时需要的上下文。
#[derive(Debug, Clone, Copy, Default)]
pub struct Ctx {
    /// 列在主键 / 索引里(MySQL 的 TEXT / BLOB 不能直接做主键,改用 VARCHAR / VARBINARY)
    pub in_pk: bool,
}

/// 逻辑类型 → 目标方言的类型写法,附带降级提示。
pub fn render(ty: &Ty, target: Dialect, column: &str, from: &str, ctx: Ctx) -> (String, Option<Warn>) {
    let down = |to: &str, why: &'static str| {
        Some(Warn::Downgrade { column: column.into(), from: from.into(), to: to.into(), why })
    };
    let unknown = || Some(Warn::Unknown { column: column.into(), from: from.into() });
    let s = |x: &str| x.to_string();
    match target {
        Dialect::Pg => match ty {
            Ty::SmallInt => (s("smallint"), None),
            Ty::Int => (s("integer"), None),
            Ty::BigInt => (s("bigint"), None),
            Ty::UBigInt => (s("numeric(20,0)"), None),
            Ty::Decimal(Some((p, sc))) => (format!("numeric({p},{sc})"), None),
            Ty::Decimal(None) => (s("numeric"), None),
            Ty::Real => (s("real"), None),
            Ty::Double => (s("double precision"), None),
            Ty::Bool => (s("boolean"), None),
            Ty::Char(Some(n)) => (format!("char({n})"), None),
            Ty::Char(None) => (s("char(1)"), None),
            Ty::Varchar(Some(n)) => (format!("varchar({n})"), None),
            Ty::Varchar(None) | Ty::Text => (s("text"), None),
            Ty::Date => (s("date"), None),
            Ty::Time => (s("time"), None),
            Ty::DateTime => (s("timestamp"), None),
            Ty::DateTimeTz => (s("timestamptz"), None),
            Ty::Json => (s("jsonb"), None),
            Ty::Uuid => (s("uuid"), None),
            Ty::Binary => (s("bytea"), None),
            Ty::Enum(_) => (s("text"), None),
            Ty::Array => (s("text"), unknown()),
            Ty::Geometry => (s("text"), down("text", "geometry")),
            Ty::Other(_) => (s("text"), unknown()),
        },
        Dialect::Mysql => match ty {
            Ty::SmallInt => (s("SMALLINT"), None),
            Ty::Int => (s("INT"), None),
            Ty::BigInt => (s("BIGINT"), None),
            Ty::UBigInt => (s("BIGINT UNSIGNED"), None),
            Ty::Decimal(Some((p, sc))) if *p <= 65 => (format!("DECIMAL({p},{})", sc.min(&30)), None),
            Ty::Decimal(_) => (s("DECIMAL(65,30)"), down("DECIMAL(65,30)", "precision")),
            Ty::Real => (s("FLOAT"), None),
            Ty::Double => (s("DOUBLE"), None),
            Ty::Bool => (s("TINYINT(1)"), None),
            Ty::Char(Some(n)) if *n <= 255 => (format!("CHAR({n})"), None),
            Ty::Char(None) => (s("CHAR(1)"), None),
            Ty::Varchar(Some(n)) if *n <= 16383 => (format!("VARCHAR({n})"), None),
            Ty::Char(_) | Ty::Varchar(_) | Ty::Text | Ty::Other(_) if ctx.in_pk => {
                (s("VARCHAR(255)"), down("VARCHAR(255)", "mysql_key"))
            }
            Ty::Char(_) | Ty::Varchar(_) | Ty::Text => (s("LONGTEXT"), None),
            Ty::Date => (s("DATE"), None),
            Ty::Time => (s("TIME(6)"), None),
            Ty::DateTime => (s("DATETIME(6)"), None),
            Ty::DateTimeTz => (s("DATETIME(6)"), down("DATETIME(6)", "utc")),
            Ty::Json => (s("JSON"), None),
            Ty::Uuid => (s("CHAR(36)"), None),
            Ty::Binary if ctx.in_pk => (s("VARBINARY(255)"), down("VARBINARY(255)", "mysql_key")),
            Ty::Binary => (s("LONGBLOB"), None),
            Ty::Enum(values) if !values.is_empty() => (
                format!(
                    "ENUM({})",
                    values.iter().map(|v| literal(v, Dialect::Mysql)).collect::<Vec<_>>().join(",")
                ),
                None,
            ),
            Ty::Enum(_) => (s("LONGTEXT"), None),
            Ty::Array => (s("JSON"), down("JSON", "array")),
            Ty::Geometry => (s("GEOMETRY"), None),
            Ty::Other(_) => (s("LONGTEXT"), unknown()),
        },
        Dialect::Sqlite => match ty {
            Ty::SmallInt | Ty::Int | Ty::BigInt => (s("INTEGER"), None),
            Ty::UBigInt => (s("INTEGER"), down("INTEGER", "unsigned")),
            Ty::Decimal(Some((p, sc))) => {
                let w = if *p > 15 { down("NUMERIC", "precision") } else { None };
                (format!("NUMERIC({p},{sc})"), w)
            }
            Ty::Decimal(None) => (s("NUMERIC"), None),
            Ty::Real | Ty::Double => (s("REAL"), None),
            Ty::Bool => (s("BOOLEAN"), None),
            Ty::Char(Some(n)) => (format!("CHAR({n})"), None),
            Ty::Varchar(Some(n)) => (format!("VARCHAR({n})"), None),
            Ty::Char(None) | Ty::Varchar(None) | Ty::Text | Ty::Enum(_) => (s("TEXT"), None),
            Ty::Date => (s("DATE"), None),
            Ty::Time => (s("TIME"), None),
            Ty::DateTime => (s("DATETIME"), None),
            Ty::DateTimeTz => (s("TIMESTAMP"), None),
            Ty::Json => (s("JSON"), None),
            Ty::Uuid => (s("TEXT"), None),
            Ty::Binary => (s("BLOB"), None),
            Ty::Array => (s("TEXT"), down("TEXT", "array")),
            Ty::Geometry => (s("TEXT"), down("TEXT", "geometry")),
            Ty::Other(_) => (s("TEXT"), unknown()),
        },
    }
}

/// PG 数组的元素若不是内置类型,原样搬到另一个 PG 库也建不出来。
fn pg_passthrough_ok(c: &SrcColumn) -> bool {
    c.builtin && c.enum_values.is_empty()
}

/// 能原样拼进建表语句的类型写法:单词、`(数字[, 数字])`、`[]`(如 `timestamp(3) with time zone`、
/// `decimal(10,2) unsigned`、`integer[]`);MySQL 另认 `enum(...)` / `set(...)`,每个值都得是完整的字符串字面量。
/// 没有引号、分号、注释,也没有括号外的逗号,拼进去改变不了语句结构。
fn safe_type_text(d: Dialect, raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        // SQLite 的列可以不写类型
        return d == Dialect::Sqlite;
    }
    if d == Dialect::Mysql {
        let lower = t.to_ascii_lowercase();
        if let Some(list) = ["enum(", "set("].iter().find_map(|p| lower.starts_with(p).then(|| &t[p.len()..])) {
            return quoted_list(list);
        }
    }
    let mut depth = 0;
    for ch in t.chars() {
        match ch {
            '(' if depth == 0 => depth = 1,
            ')' if depth == 1 => depth = 0,
            ',' | ' ' if depth == 1 => {}
            c if depth == 1 && c.is_ascii_digit() => {}
            c if depth == 0 && (c.is_ascii_alphanumeric() || c == '_' || c == ' ' || c == '[' || c == ']') => {}
            _ => return false,
        }
    }
    depth == 0
}

/// `'a','it''s')`:逗号隔开的完整字符串字面量,以右括号结束,后面什么都没有。
fn quoted_list(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    loop {
        if chars.next() != Some('\'') {
            return false;
        }
        loop {
            match chars.next() {
                Some('\'') if chars.peek() == Some(&'\'') => {
                    chars.next();
                }
                Some('\'') => break,
                Some('\\') => {
                    chars.next();
                }
                Some(_) => {}
                None => return false,
            }
        }
        match chars.next() {
            Some(',') => continue,
            Some(')') => return chars.next().is_none(),
            _ => return false,
        }
    }
}

/// 目标列的类型:同种数据库原样照搬(PG 的自定义类型除外),否则按逻辑类型换写法。
/// 返回 (类型写法, 逻辑类型, 提示)。
pub fn target_type(src: Dialect, target: Dialect, c: &SrcColumn, ctx: Ctx) -> (String, Ty, Option<Warn>) {
    let ty = logical(src, c);
    if src == target {
        let same = match src {
            Dialect::Pg => pg_passthrough_ok(c),
            Dialect::Mysql | Dialect::Sqlite => true,
        };
        // 照搬的是源库里的类型文本(SQLite 的声明类型可以是任意文本):不像类型名的不照搬
        if same && safe_type_text(src, &c.raw_type) {
            return (c.raw_type.clone(), ty, None);
        }
    }
    let (sql, warn) = render(&ty, target, &c.name, &c.raw_type, ctx);
    (sql, ty, warn)
}

/// 目标类型是不是整数(标识列 / AUTO_INCREMENT 只能用在整数列上)。
pub fn is_integer_type(sql: &str) -> bool {
    let l = sql.to_ascii_lowercase();
    ["int", "serial"].iter().any(|k| l.contains(k)) && !l.contains("interval") && !l.contains("point")
}

/// MySQL 里不能带普通字面量默认值、只能用表达式默认值的类型(TEXT / BLOB / JSON / GEOMETRY)。
pub fn mysql_needs_expr_default(target_type: &str) -> bool {
    let l = target_type.to_ascii_lowercase();
    ["text", "blob", "json", "geometry", "point", "polygon", "linestring"].iter().any(|k| l.contains(k))
}

static NOW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(now\(\)|current_timestamp(\(\s*\d*\s*\))?|localtimestamp(\(\s*\d*\s*\))?|statement_timestamp\(\)|transaction_timestamp\(\)|datetime\('now'\)|getdate\(\))$",
    )
    .unwrap()
});
static TODAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(current_date|curdate\(\)|date\('now'\))$").unwrap());
static CUR_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(current_time(\(\s*\d*\s*\))?|curtime\(\)|time\('now'\)|localtime)$").unwrap());
static UUID_FN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(gen_random_uuid\(\)|uuid_generate_v4\(\)|uuid\(\))$").unwrap());
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$").unwrap());

/// 字符串是不是数值字面量。
pub fn is_number(s: &str) -> bool {
    NUMBER.is_match(s)
}

/// 去掉外层括号:`((0))` → `0`(SQLite / MySQL 的表达式默认值常带括号)。
fn strip_parens(mut s: &str) -> &str {
    loop {
        let t = s.trim();
        if t.starts_with('(') && t.ends_with(')') && balanced(&t[1..t.len() - 1]) {
            s = &t[1..t.len() - 1];
        } else {
            return t;
        }
    }
}

fn balanced(s: &str) -> bool {
    let mut depth = 0i32;
    let mut in_str = false;
    for ch in s.chars() {
        match ch {
            '\'' => in_str = !in_str,
            '(' if !in_str => depth += 1,
            ')' if !in_str => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0 && !in_str
}

/// `'it''s'` → Some("it's");后面可以跟 PG 的类型转换(`'a'::text`)。不是字符串字面量返回 None。
pub(crate) fn string_literal(s: &str) -> Option<String> {
    let body = s.strip_prefix('\'')?;
    let mut out = String::new();
    let mut chars = body.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        if ch == '\'' {
            if let Some((_, '\'')) = chars.peek() {
                out.push('\'');
                chars.next();
                continue;
            }
            let rest = body[i + 1..].trim();
            return (rest.is_empty() || rest.starts_with("::")).then_some(out);
        }
        out.push(ch);
    }
    None
}

/// PG 的 `-1::integer`、`(0)::numeric` 之类:去掉末尾的类型转换。
fn strip_casts(s: &str) -> &str {
    match s.find("::") {
        Some(i) if !s.starts_with('\'') => strip_parens(&s[..i]),
        _ => s,
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "1" | "y" | "yes" | "on" | "b'1'" => Some(true),
        "f" | "false" | "0" | "n" | "no" | "off" | "b'0'" => Some(false),
        _ => None,
    }
}

fn bool_sql(b: bool, target: Dialect) -> String {
    match (target, b) {
        (Dialect::Pg, true) => "true".into(),
        (Dialect::Pg, false) => "false".into(),
        (_, true) => "1".into(),
        (_, false) => "0".into(),
    }
}

/// 默认值的换写法结果。
#[derive(Debug, Clone, PartialEq)]
pub enum DefaultOut {
    None,
    Sql(String),
    Dropped(String),
}

/// MySQL DATETIME(6) 这类带小数秒的列,CURRENT_TIMESTAMP 也要带同样的精度。
fn fsp_of(target_type: &str) -> Option<u32> {
    let l = target_type.to_ascii_lowercase();
    if l.starts_with("datetime") || l.starts_with("timestamp") {
        params(&l).map(|(n, _)| n)
    } else {
        None
    }
}

/// 源默认值 → 目标默认值写法。
/// 简单字面量(数字、字符串、布尔)照搬;取当前时间、生成 UUID 这些常见函数换成目标库的写法;
/// 其余函数表达式同种数据库照搬,跨库则去掉并提示。
pub fn map_default(raw: Option<&str>, src: Dialect, ty: &Ty, target: Dialect, target_type: &str) -> DefaultOut {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DefaultOut::None;
    };
    let v = strip_parens(raw);
    if v.eq_ignore_ascii_case("null") || v.to_ascii_uppercase().starts_with("NULL::") {
        return DefaultOut::None;
    }
    let mysql_expr = target == Dialect::Mysql && mysql_needs_expr_default(target_type);
    let wrap = |sql: String| if mysql_expr { DefaultOut::Sql(format!("({sql})")) } else { DefaultOut::Sql(sql) };
    // 同种数据库:原样照搬(MySQL 的表达式默认值读出来时已带括号;
    // 字符串默认值读出来是标准 SQL 引号写法,按 MySQL 的转义规则重写一遍)
    if src == target {
        if src == Dialect::Mysql {
            if let Some(s) = string_literal(raw) {
                return DefaultOut::Sql(literal(&s, Dialect::Mysql));
            }
        }
        return DefaultOut::Sql(raw.to_string());
    }
    let v = strip_casts(v);
    if let Some(s) = string_literal(v) {
        return match ty {
            Ty::Bool => match parse_bool(&s) {
                Some(b) => wrap(bool_sql(b, target)),
                None => DefaultOut::Dropped(raw.into()),
            },
            Ty::SmallInt | Ty::Int | Ty::BigInt | Ty::UBigInt | Ty::Decimal(_) | Ty::Real | Ty::Double
                if is_number(s.trim()) =>
            {
                wrap(s.trim().to_string())
            }
            _ => wrap(literal(&s, target)),
        };
    }
    if is_number(v) {
        return match ty {
            Ty::Bool => match parse_bool(v) {
                Some(b) => wrap(bool_sql(b, target)),
                None => DefaultOut::Dropped(raw.into()),
            },
            _ => wrap(v.to_string()),
        };
    }
    if let Some(b) = parse_bool(v) {
        return wrap(match ty {
            Ty::Bool => bool_sql(b, target),
            _ => if b { "1".into() } else { "0".into() },
        });
    }
    if NOW.is_match(v) {
        return match (target, ty) {
            (Dialect::Mysql, Ty::Date) => DefaultOut::Sql("(CURRENT_DATE)".into()),
            (_, Ty::Date) => DefaultOut::Sql("CURRENT_DATE".into()),
            (Dialect::Mysql, _) => match fsp_of(target_type) {
                Some(n) if n > 0 => DefaultOut::Sql(format!("CURRENT_TIMESTAMP({n})")),
                _ => DefaultOut::Sql("CURRENT_TIMESTAMP".into()),
            },
            _ => DefaultOut::Sql("CURRENT_TIMESTAMP".into()),
        };
    }
    if TODAY.is_match(v) {
        return match target {
            Dialect::Mysql => DefaultOut::Sql("(CURRENT_DATE)".into()),
            _ => DefaultOut::Sql("CURRENT_DATE".into()),
        };
    }
    if CUR_TIME.is_match(v) {
        return match target {
            Dialect::Mysql => DefaultOut::Sql("(CURRENT_TIME)".into()),
            _ => DefaultOut::Sql("CURRENT_TIME".into()),
        };
    }
    if UUID_FN.is_match(v) {
        return match target {
            Dialect::Pg => DefaultOut::Sql("gen_random_uuid()".into()),
            Dialect::Mysql => DefaultOut::Sql("(uuid())".into()),
            Dialect::Sqlite => DefaultOut::Dropped(raw.into()),
        };
    }
    DefaultOut::Dropped(raw.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::{Mysql, Pg, Sqlite};

    #[test]
    fn passthrough_types_must_look_like_type_names() {
        let ctx = Ctx::default();
        let tt = |d: Dialect, raw: &str, base: &str| target_type(d, d, &col(raw, base), ctx).0;
        // 正常写法照搬
        assert_eq!(tt(Dialect::Sqlite, "VARCHAR(50)", "varchar(50)"), "VARCHAR(50)");
        assert_eq!(tt(Dialect::Pg, "timestamp(3) with time zone", "timestamptz"), "timestamp(3) with time zone");
        assert_eq!(tt(Dialect::Pg, "numeric(10,2)", "numeric"), "numeric(10,2)");
        assert_eq!(tt(Dialect::Pg, "integer[]", "int4"), "integer[]");
        assert_eq!(tt(Dialect::Mysql, "decimal(10,2) unsigned", "decimal"), "decimal(10,2) unsigned");
        assert_eq!(tt(Dialect::Mysql, "enum('a','it''s')", "enum"), "enum('a','it''s')");
        // SQLite 的声明类型可以是任意文本:带分号、引号、注释的不能原样拼进建表语句
        let evil = tt(Dialect::Sqlite, "a);drop table z;--", "a);drop table z;--");
        assert!(!evil.contains("drop") && !evil.contains(';'), "{evil}");
        let evil = tt(Dialect::Sqlite, "INT, extra TEXT", "int, extra text");
        assert!(!evil.contains("extra"), "{evil}");
        let evil = tt(Dialect::Mysql, "enum('a'),evil int,x enum('b')", "enum");
        assert!(!evil.contains("evil"), "{evil}");
    }

    fn col(raw: &str, base: &str) -> SrcColumn {
        SrcColumn { name: "c".into(), raw_type: raw.into(), base: base.into(), builtin: true, ..Default::default() }
    }

    fn map(src: Dialect, target: Dialect, c: &SrcColumn) -> String {
        target_type(src, target, c, Ctx::default()).0
    }

    /// (源方言, 源类型写法, 基础名) → 三个目标方言的写法 [PG, MySQL, SQLite](跨库时;同种数据库原样)。
    fn matrix() -> Vec<(Dialect, &'static str, &'static str, [&'static str; 3])> {
        vec![
            // PG 源
            (Pg, "smallint", "int2", ["smallint", "SMALLINT", "INTEGER"]),
            (Pg, "integer", "int4", ["integer", "INT", "INTEGER"]),
            (Pg, "bigint", "int8", ["bigint", "BIGINT", "INTEGER"]),
            (Pg, "numeric(12,3)", "numeric", ["numeric(12,3)", "DECIMAL(12,3)", "NUMERIC(12,3)"]),
            (Pg, "numeric", "numeric", ["numeric", "DECIMAL(65,30)", "NUMERIC"]),
            (Pg, "real", "float4", ["real", "FLOAT", "REAL"]),
            (Pg, "double precision", "float8", ["double precision", "DOUBLE", "REAL"]),
            (Pg, "boolean", "bool", ["boolean", "TINYINT(1)", "BOOLEAN"]),
            (Pg, "character(3)", "bpchar", ["character(3)", "CHAR(3)", "CHAR(3)"]),
            (Pg, "character varying(40)", "varchar", ["character varying(40)", "VARCHAR(40)", "VARCHAR(40)"]),
            (Pg, "text", "text", ["text", "LONGTEXT", "TEXT"]),
            (Pg, "date", "date", ["date", "DATE", "DATE"]),
            (Pg, "time without time zone", "time", ["time without time zone", "TIME(6)", "TIME"]),
            (Pg, "timestamp without time zone", "timestamp", ["timestamp without time zone", "DATETIME(6)", "DATETIME"]),
            (Pg, "timestamp with time zone", "timestamptz", ["timestamp with time zone", "DATETIME(6)", "TIMESTAMP"]),
            (Pg, "jsonb", "jsonb", ["jsonb", "JSON", "JSON"]),
            (Pg, "uuid", "uuid", ["uuid", "CHAR(36)", "TEXT"]),
            (Pg, "bytea", "bytea", ["bytea", "LONGBLOB", "BLOB"]),
            (Pg, "inet", "inet", ["inet", "LONGTEXT", "TEXT"]),
            // MySQL 源
            (Mysql, "tinyint(1)", "tinyint", ["boolean", "tinyint(1)", "BOOLEAN"]),
            (Mysql, "tinyint unsigned", "tinyint", ["smallint", "tinyint unsigned", "INTEGER"]),
            (Mysql, "smallint unsigned", "smallint", ["integer", "smallint unsigned", "INTEGER"]),
            (Mysql, "int", "int", ["integer", "int", "INTEGER"]),
            (Mysql, "int unsigned", "int", ["bigint", "int unsigned", "INTEGER"]),
            (Mysql, "bigint unsigned", "bigint", ["numeric(20,0)", "bigint unsigned", "INTEGER"]),
            (Mysql, "decimal(10,2)", "decimal", ["numeric(10,2)", "decimal(10,2)", "NUMERIC(10,2)"]),
            (Mysql, "float", "float", ["real", "float", "REAL"]),
            (Mysql, "double", "double", ["double precision", "double", "REAL"]),
            (Mysql, "varchar(255)", "varchar", ["varchar(255)", "varchar(255)", "VARCHAR(255)"]),
            (Mysql, "char(2)", "char", ["char(2)", "char(2)", "CHAR(2)"]),
            (Mysql, "mediumtext", "mediumtext", ["text", "mediumtext", "TEXT"]),
            (Mysql, "datetime(3)", "datetime", ["timestamp", "datetime(3)", "DATETIME"]),
            (Mysql, "timestamp", "timestamp", ["timestamptz", "timestamp", "TIMESTAMP"]),
            (Mysql, "date", "date", ["date", "date", "DATE"]),
            (Mysql, "time", "time", ["time", "time", "TIME"]),
            (Mysql, "year", "year", ["smallint", "year", "INTEGER"]),
            (Mysql, "json", "json", ["jsonb", "json", "JSON"]),
            (Mysql, "varbinary(16)", "varbinary", ["bytea", "varbinary(16)", "BLOB"]),
            (Mysql, "longblob", "longblob", ["bytea", "longblob", "BLOB"]),
            (Mysql, "bit(1)", "bit", ["boolean", "bit(1)", "BOOLEAN"]),
            (Mysql, "bit(8)", "bit", ["bigint", "bit(8)", "INTEGER"]),
            (Mysql, "point", "point", ["text", "point", "TEXT"]),
            // SQLite 源
            (Sqlite, "INTEGER", "integer", ["bigint", "BIGINT", "INTEGER"]),
            (Sqlite, "TINYINT", "tinyint", ["smallint", "SMALLINT", "TINYINT"]),
            (Sqlite, "TEXT", "text", ["text", "LONGTEXT", "TEXT"]),
            (Sqlite, "VARCHAR(20)", "varchar(20)", ["varchar(20)", "VARCHAR(20)", "VARCHAR(20)"]),
            (Sqlite, "REAL", "real", ["double precision", "DOUBLE", "REAL"]),
            (Sqlite, "NUMERIC(8,2)", "numeric(8,2)", ["numeric(8,2)", "DECIMAL(8,2)", "NUMERIC(8,2)"]),
            (Sqlite, "BOOLEAN", "boolean", ["boolean", "TINYINT(1)", "BOOLEAN"]),
            (Sqlite, "BLOB", "blob", ["bytea", "LONGBLOB", "BLOB"]),
            (Sqlite, "DATETIME", "datetime", ["timestamp", "DATETIME(6)", "DATETIME"]),
            (Sqlite, "DATE", "date", ["date", "DATE", "DATE"]),
            (Sqlite, "JSON", "json", ["jsonb", "JSON", "JSON"]),
            (Sqlite, "", "", ["text", "LONGTEXT", ""]),
        ]
    }

    #[test]
    fn type_matrix_every_pair() {
        for (src, raw, base, expect) in matrix() {
            let c = col(raw, base);
            for (i, target) in [Pg, Mysql, Sqlite].into_iter().enumerate() {
                let want = if src == target { raw } else { expect[i] };
                assert_eq!(map(src, target, &c), want, "{src:?} {raw} → {target:?}");
            }
        }
    }

    #[test]
    fn downgrades_are_reported() {
        let w = |src, target, raw: &str, base: &str| target_type(src, target, &col(raw, base), Ctx::default()).2;
        assert!(matches!(w(Pg, Mysql, "timestamp with time zone", "timestamptz"), Some(Warn::Downgrade { why: "utc", .. })));
        assert!(matches!(w(Pg, Mysql, "numeric", "numeric"), Some(Warn::Downgrade { why: "precision", .. })));
        assert!(matches!(w(Pg, Sqlite, "inet", "inet"), Some(Warn::Unknown { .. })));
        assert!(matches!(w(Mysql, Sqlite, "bigint unsigned", "bigint"), Some(Warn::Downgrade { why: "unsigned", .. })));
        assert!(matches!(w(Mysql, Pg, "point", "point"), Some(Warn::Downgrade { why: "geometry", .. })));
        assert_eq!(w(Mysql, Pg, "int", "int"), None);
    }

    #[test]
    fn pg_arrays_enums_and_custom_types() {
        let mut arr = col("integer[]", "int4");
        arr.is_array = true;
        assert_eq!(map(Pg, Mysql, &arr), "JSON");
        assert_eq!(map(Pg, Sqlite, &arr), "TEXT");
        assert_eq!(map(Pg, Pg, &arr), "integer[]");
        let mut en = col("mood", "mood");
        en.builtin = false;
        en.enum_values = vec!["sad".into(), "ok".into()];
        assert_eq!(map(Pg, Mysql, &en), "ENUM('sad','ok')");
        assert_eq!(map(Pg, Sqlite, &en), "TEXT");
        // 目标 PG 库里不一定有这个枚举类型:按文本 + CHECK
        assert_eq!(map(Pg, Pg, &en), "text");
        let mut geo = col("geometry(Point,4326)", "geometry");
        geo.builtin = false;
        assert_eq!(map(Pg, Pg, &geo), "text");
        let mut my_enum = col("enum('a','b')", "enum");
        my_enum.enum_values = vec!["a".into(), "b".into()];
        assert_eq!(map(Mysql, Pg, &my_enum), "text");
        assert_eq!(map(Mysql, Mysql, &my_enum), "enum('a','b')");
    }

    #[test]
    fn mysql_keys_cannot_be_text_or_blob() {
        let ctx = Ctx { in_pk: true };
        assert_eq!(target_type(Pg, Mysql, &col("text", "text"), ctx).0, "VARCHAR(255)");
        assert_eq!(target_type(Sqlite, Mysql, &col("BLOB", "blob"), ctx).0, "VARBINARY(255)");
        assert_eq!(target_type(Pg, Mysql, &col("character varying(40)", "varchar"), ctx).0, "VARCHAR(40)");
    }

    fn d(raw: &str, src: Dialect, ty: Ty, target: Dialect, tt: &str) -> DefaultOut {
        map_default(Some(raw), src, &ty, target, tt)
    }

    #[test]
    fn defaults_literals_carry_over() {
        let sql = |s: &str| DefaultOut::Sql(s.into());
        assert_eq!(d("'abc'::character varying", Pg, Ty::Varchar(Some(10)), Mysql, "VARCHAR(10)"), sql("'abc'"));
        assert_eq!(d("'it''s'::text", Pg, Ty::Text, Sqlite, "TEXT"), sql("'it''s'"));
        assert_eq!(d("'a\\b'", Sqlite, Ty::Text, Mysql, "VARCHAR(5)"), sql("'a\\\\b'"));
        assert_eq!(d("0", Sqlite, Ty::BigInt, Pg, "bigint"), sql("0"));
        assert_eq!(d("(-1)", Sqlite, Ty::BigInt, Pg, "bigint"), sql("-1"));
        assert_eq!(d("'1.50'::numeric", Pg, Ty::Decimal(Some((5, 2))), Mysql, "DECIMAL(5,2)"), sql("1.50"));
        assert_eq!(d("true", Pg, Ty::Bool, Mysql, "TINYINT(1)"), sql("1"));
        assert_eq!(d("false", Pg, Ty::Bool, Sqlite, "BOOLEAN"), sql("0"));
        assert_eq!(d("'1'", Mysql, Ty::Bool, Pg, "boolean"), sql("true"));
        assert_eq!(d("0", Mysql, Ty::Bool, Pg, "boolean"), sql("false"));
        // MySQL 的 TEXT / JSON 列只能用表达式默认值
        assert_eq!(d("'x'::text", Pg, Ty::Text, Mysql, "LONGTEXT"), sql("('x')"));
        assert_eq!(map_default(Some("NULL"), Sqlite, &Ty::Text, Pg, "text"), DefaultOut::None);
        assert_eq!(map_default(None, Sqlite, &Ty::Text, Pg, "text"), DefaultOut::None);
    }

    #[test]
    fn defaults_functions_mapped_or_dropped() {
        let sql = |s: &str| DefaultOut::Sql(s.into());
        assert_eq!(d("now()", Pg, Ty::DateTimeTz, Mysql, "DATETIME(6)"), sql("CURRENT_TIMESTAMP(6)"));
        assert_eq!(d("CURRENT_TIMESTAMP", Mysql, Ty::DateTime, Pg, "timestamp"), sql("CURRENT_TIMESTAMP"));
        assert_eq!(d("CURRENT_TIMESTAMP(3)", Mysql, Ty::DateTime, Sqlite, "DATETIME"), sql("CURRENT_TIMESTAMP"));
        assert_eq!(d("datetime('now')", Sqlite, Ty::DateTime, Mysql, "DATETIME"), sql("CURRENT_TIMESTAMP"));
        assert_eq!(d("CURRENT_DATE", Pg, Ty::Date, Mysql, "DATE"), sql("(CURRENT_DATE)"));
        assert_eq!(d("gen_random_uuid()", Pg, Ty::Uuid, Mysql, "CHAR(36)"), sql("(uuid())"));
        assert_eq!(d("(uuid())", Mysql, Ty::Varchar(Some(36)), Pg, "varchar(36)"), sql("gen_random_uuid()"));
        assert_eq!(d("gen_random_uuid()", Pg, Ty::Uuid, Sqlite, "TEXT"), DefaultOut::Dropped("gen_random_uuid()".into()));
        assert_eq!(d("lower('X')", Pg, Ty::Text, Mysql, "LONGTEXT"), DefaultOut::Dropped("lower('X')".into()));
        // 同种数据库原样照搬
        assert_eq!(d("lower('X'::text)", Pg, Ty::Text, Pg, "text"), sql("lower('X'::text)"));
    }

    #[test]
    fn integer_type_detection() {
        assert!(is_integer_type("bigint"));
        assert!(is_integer_type("INT UNSIGNED"));
        assert!(is_integer_type("INTEGER"));
        assert!(!is_integer_type("interval"));
        assert!(!is_integer_type("text"));
    }
}
