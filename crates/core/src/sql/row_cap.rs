//! 只读查询读满行数上限后能不能提前结束(纯判断,执行在各驱动里)。
//!
//! 提前结束等于后面的行不再计算,所以只给确定没有副作用的单条查询:写语句(含 CTE 写入、RETURNING)、
//! 调用不认识的函数、多条语句一律照旧读完。语句文本看不出的副作用(视图里的函数、行级安全策略)
//! 由驱动在取消前向数据库核对,核对不了也照旧读完。

/// 读满上限后先接着读这么久,还没读完才去结束语句:多数结果只比上限多一点,读完更快。
pub const GRACE: std::time::Duration = std::time::Duration::from_millis(50);

/// 整段 SQL 是不是一条可以提前结束的查询。
pub fn can_stop_early(sql: &str) -> bool {
    let lower = sql.trim_start().to_ascii_lowercase();
    let head = lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or("");
    matches!(head, "select" | "with" | "table" | "values")
        // MySQL:逐行赋值的用户变量、FOUND_ROWS() 都取决于读完全部行
        && !lower.contains(":=")
        && !lower.contains("sql_calc_found_rows")
        && super::risk::statement_count(sql) == Some(1)
        && super::risk::is_single_read(sql)
}

#[cfg(test)]
mod tests {
    use super::can_stop_early;

    #[test]
    fn only_plain_single_reads() {
        for sql in [
            "SELECT * FROM t",
            "  select id, lower(name) from \"Orders\" order by id;",
            "WITH a AS (SELECT 1) SELECT * FROM a, t",
            "TABLE t",
        ] {
            assert!(can_stop_early(sql), "{sql}");
        }
        for sql in [
            "INSERT INTO t SELECT * FROM s",
            "INSERT INTO t VALUES (1) RETURNING *",
            "UPDATE t SET a = 1 RETURNING *",
            "DELETE FROM t RETURNING *",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "WITH d AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM d, s",
            "SELECT my_func(id) FROM t",
            "SELECT nextval('s') FROM t",
            "SELECT set_config('a.b', id::text, false) FROM t",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * INTO x FROM t",
            "SELECT 1; SELECT * FROM t",
            "SELECT * FROM t; DELETE FROM t",
            "SELECT @n := @n + 1 FROM t",
            "SELECT SQL_CALC_FOUND_ROWS * FROM t",
            "EXPLAIN ANALYZE SELECT * FROM t",
            "CALL p()",
            "SELECT * FROM t -- 注释",
        ] {
            assert!(!can_stop_early(sql), "{sql}");
        }
    }
}
