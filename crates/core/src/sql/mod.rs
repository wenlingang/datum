//! SQL 文本处理:语句切分、破坏性识别、生成与格式化。纯函数,UI 无关。

pub mod alter;
pub mod build;
pub mod format;
pub mod impact;
pub mod params;
pub mod risk;
pub mod row_cap;
pub mod stmt;
pub mod undo;

use crate::core::connection::DbKind;

/// 关系型方言(Redis 没有 SQL 方言)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dialect {
    Pg,
    Mysql,
    Sqlite,
}

impl Dialect {
    pub fn from_kind(kind: &DbKind) -> Option<Self> {
        match kind {
            DbKind::Pg => Some(Self::Pg),
            DbKind::Mysql => Some(Self::Mysql),
            DbKind::Sqlite => Some(Self::Sqlite),
            DbKind::Redis => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Pg => "PostgreSQL",
            Self::Mysql => "MySQL",
            Self::Sqlite => "SQLite",
        }
    }
}

/// 放进 `-- ` 注释的文字:控制字符(含换行、回车)换成空格。
///
/// 表名、列值、报错、连接名都可能带换行;原样拼进注释,换行之后的部分就成了可执行的 SQL
/// (例如表名 `x\nDROP TABLE users;--` 在导出的备份里会变成一条真的 DROP)。
pub fn comment_text(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// 整段注释掉:按换行 / 回车拆开,每一行都加 `-- `。
///
/// 只有换行、回车能结束 `--` 注释(PG 认两者,MySQL / SQLite 只认换行),其余字符(tab 等)原样保留,
/// 用户取消注释后语句与原值一致。
pub fn commented(stmt: &str) -> String {
    stmt.replace("\r\n", "\n").split(['\n', '\r']).map(|l| format!("-- {l}")).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod comment_tests {
    use super::*;

    #[test]
    fn comment_text_cannot_break_out_of_line_comment() {
        assert_eq!(comment_text("x\nDROP TABLE users;--"), "x DROP TABLE users;--");
        assert_eq!(comment_text("a\r\nb\tc"), "a  b c");
        assert_eq!(commented("DELETE FROM t WHERE k = 'a\nDROP TABLE u;';"), "-- DELETE FROM t WHERE k = 'a\n-- DROP TABLE u;';");
        assert_eq!(commented("a\rb"), "-- a\n-- b");
        assert_eq!(commented("k = 'a\tb'\r\nx"), "-- k = 'a\tb'\n-- x");
    }
}
