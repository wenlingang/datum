//! SQL 文本的语句切分与分类。偏移量一律是 UTF-8 字节偏移,与编辑器光标一致。

use super::Dialect;
use super::risk::split;
use std::ops::Range;

/// 把 SQL 文本按顶层 `;` 切分为语句范围。词法与风险检查共用一套(见 [`super::risk`]),
/// 检查时当成注释、字符串的内容,执行时也不会被切出来单独跑。
pub fn split_statements(doc: &str, dialect: Dialect) -> Vec<Range<usize>> {
    split(doc, dialect).into_iter().map(|(r, _)| r).collect()
}

/// 切分后去掉空语句与只有注释的片段,返回每条语句的文本(已 trim)。
pub fn statements(doc: &str, dialect: Dialect) -> Vec<String> {
    split(doc, dialect)
        .into_iter()
        .filter(|(_, blank)| !blank)
        .map(|(r, _)| doc[r].trim().to_string())
        .collect()
}

/// 判断语句是否为"查询"(产生结果集),据此区分 SELECT 与 DDL/DML。
pub fn is_query(sql: &str) -> bool {
    const HEADS: [&str; 9] = [
        "with", "select", "show", "explain", "desc", "describe", "values", "table", "pragma",
    ];
    let first: String = skip_leading_comments(sql)
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    HEADS.contains(&first.as_str())
}

/// 跳过开头的空白与注释(`--`、`#`、`/* */`);MySQL 的 `/*! */` 会执行,不算注释。
fn skip_leading_comments(sql: &str) -> &str {
    let mut s = sql.trim_start();
    loop {
        let rest = if s.starts_with("--") || s.starts_with('#') {
            s.split_once('\n').map_or("", |(_, r)| r)
        } else if s.starts_with("/*") && !s.starts_with("/*!") {
            match s[2..].split_once("*/") {
                // 注释里又有 `/*`:PG 会嵌套、另两种不会,不知道方言就不猜,原样返回(按非查询处理)
                Some((body, _)) if body.contains("/*") => return s,
                Some((_, r)) => r,
                None => "",
            }
        } else {
            return s;
        };
        s = rest.trim_start();
    }
}

/// 返回光标所在的那条语句(已 trim)。单条时即整段。
pub fn current_statement(doc: &str, caret: usize, dialect: Dialect) -> String {
    let ranges = split_statements(doc, dialect);
    for r in &ranges {
        if caret <= r.end {
            return doc[r.clone()].trim().to_string();
        }
    }
    match ranges.last() {
        Some(r) => doc[r.clone()].trim().to_string(),
        None => doc.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_top_level_semicolons() {
        let doc = "select 1; select 'a;b'; -- c;d\nselect 3";
        let parts: Vec<&str> = split_statements(doc, Dialect::Pg)
            .into_iter()
            .map(|r| doc[r].trim())
            .collect();
        assert_eq!(parts, vec!["select 1", "select 'a;b'", "-- c;d\nselect 3"]);
    }

    #[test]
    fn escaped_quote_stays_in_string() {
        let doc = "insert into t values ('it''s; fine'); select 1";
        assert_eq!(statements(doc, Dialect::Pg).len(), 2);
    }

    #[test]
    fn classifies_queries() {
        assert!(is_query("  SELECT * FROM t"));
        assert!(is_query("with x as (select 1) select * from x"));
        assert!(is_query("PRAGMA table_info(t)"));
        assert!(!is_query("update t set a = 1"));
        assert!(!is_query("selected"));
        assert!(is_query("/* a */ -- b\n SELECT 1"));
        assert!(!is_query("/*! DELETE FROM t */"));
        assert!(!is_query("/* a /* b */ SELECT 1 */ DELETE FROM t"));
    }

    #[test]
    fn current_statement_follows_caret() {
        let doc = "select 1;\nselect 2;\nselect 3";
        assert_eq!(current_statement(doc, 3, Dialect::Pg), "select 1");
        assert_eq!(current_statement(doc, 12, Dialect::Pg), "select 2");
        assert_eq!(current_statement(doc, doc.len(), Dialect::Pg), "select 3");
    }

    #[test]
    fn multibyte_text_keeps_byte_offsets() {
        let doc = "select '中文;'; select 2";
        assert_eq!(statements(doc, Dialect::Pg), vec!["select '中文;'", "select 2"]);
    }

    #[test]
    fn comments_are_never_split_into_statements() {
        let block = "/* 先别跑\nDELETE FROM a;\nDELETE FROM b;\n*/\nSELECT 1;";
        for d in [Dialect::Pg, Dialect::Mysql, Dialect::Sqlite] {
            let got = statements(block, d);
            assert_eq!(got.len(), 1, "{d:?}: {got:?}");
            assert!(is_query(&got[0]), "{d:?}");
            assert!(statements("-- 只有注释\n/* a;b */", d).is_empty());
        }
        assert_eq!(statements("SELECT 1 # old: ; DELETE FROM b WHERE id > 0", Dialect::Mysql).len(), 1);
        // PG 的块注释可以嵌套
        assert_eq!(statements("SELECT 1 /* a /* b; */ c; */; SELECT 2", Dialect::Pg).len(), 2);
    }

    #[test]
    fn quoted_identifiers_and_escapes_follow_the_dialect() {
        assert_eq!(statements(r#"SELECT "a;b"; SELECT 2"#, Dialect::Pg).len(), 2);
        assert_eq!(statements(r"SELECT 'a\'; b'; SELECT 2", Dialect::Mysql).len(), 2);
        assert_eq!(statements("SELECT `a;b`; SELECT [c;d]", Dialect::Sqlite).len(), 2);
    }

    #[test]
    fn routine_bodies_stay_whole() {
        let f = "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DELETE FROM a; DELETE FROM b; END $$; SELECT 1";
        assert_eq!(statements(f, Dialect::Pg).len(), 2);
        // 光标在函数体里:取到的是整条建函数语句,不是里面那条 DELETE
        let caret = f.find("DELETE FROM b").unwrap();
        assert!(current_statement(f, caret, Dialect::Pg).starts_with("CREATE FUNCTION"));
        assert_eq!(statements("DO $x$ BEGIN DELETE FROM a; END $x$; SELECT 1", Dialect::Pg).len(), 2);
        let atomic = "CREATE FUNCTION g() RETURNS int BEGIN ATOMIC SELECT 1; SELECT CASE WHEN true THEN 1 END; END; SELECT 1";
        assert_eq!(statements(atomic, Dialect::Pg).len(), 2);
        let trg = "CREATE TEMP TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET x = CASE WHEN 1 THEN 2 END; DELETE FROM b; END; SELECT 1";
        assert_eq!(statements(trg, Dialect::Sqlite).len(), 2);
        let proc = "CREATE DEFINER=`r`@`%` PROCEDURE p() BEGIN IF 1 THEN DELETE FROM a; END IF; BEGIN SELECT 1; END; CASE 1 WHEN 1 THEN SELECT 2; END CASE; END; SELECT 1";
        assert_eq!(statements(proc, Dialect::Mysql).len(), 2);
        for definer in ["DEFINER=CURRENT_USER()", "DEFINER = CURRENT_USER", "OR REPLACE DEFINER=root@localhost"] {
            let sql = format!("CREATE {definer} PROCEDURE p() BEGIN SELECT 1; DELETE FROM b; END; SELECT 1");
            assert_eq!(statements(&sql, Dialect::Mysql).len(), 2, "{sql}");
        }
        // 叫 event / begin / end 的表和列不是例程
        for sql in [
            "CREATE TABLE event(id INT, begin DATETIME); INSERT INTO event VALUES(1,1); DELETE FROM b WHERE id=1",
            "CREATE INDEX i ON event(begin); SELECT 1; SELECT 2",
            "CREATE VIEW v AS SELECT event, begin FROM t; SELECT 1; SELECT 2",
        ] {
            for d in [Dialect::Pg, Dialect::Mysql, Dialect::Sqlite] {
                assert_eq!(statements(sql, d).len(), 3, "{d:?}: {sql}");
            }
        }
        let quoted = "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.`begin` = 1; SET NEW.`end` = 2; END; SELECT 1";
        assert_eq!(statements(quoted, Dialect::Mysql).len(), 2);
        // 事务里的 BEGIN / END 不受影响
        for d in [Dialect::Pg, Dialect::Mysql, Dialect::Sqlite] {
            assert_eq!(statements("BEGIN; UPDATE t SET a = 1; COMMIT;", d).len(), 3);
            assert_eq!(statements("CREATE TABLE t(a int); SELECT 1", d).len(), 2);
        }
    }
}
