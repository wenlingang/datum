//! 撤销:执行前抓快照生成反向语句,执行后在一个事务里撤销,数据回到原样。
//! SQLite 默认就跑;PG / MySQL 需要本机数据库,默认忽略:
//!   DATUM_UNDO_PG=端口      PG(用户 postgres、库 postgres、空密码)
//!   DATUM_UNDO_MYSQL=端口   MySQL(用户 root、空密码,会建库 datum_undo_test)
//!   cargo test -p datum-core --test undo -- --include-ignored --test-threads=1

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::service;

fn state() -> AppState {
    let dir = std::env::temp_dir().join(format!("datum-undo-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    AppState::new(dir)
}

fn conn(kind: DbKind, port: u16, user: &str, db: &str, file: Option<String>) -> Connection {
    Connection {
        id: format!("undo-{kind:?}-{}", uuid::Uuid::new_v4()),
        name: "undo".into(),
        kind,
        env: Env::Local,
        host: "127.0.0.1".into(),
        port,
        user: user.into(),
        database: db.into(),
        plaintext_password: None,
        file_path: file,
        ssl_mode: SslMode::Disable,
        mcp_access: Default::default(),
        ssh: None,
    }
}

async fn connect(st: &AppState, c: Connection) -> (DbKind, String) {
    let (kind, id) = (c.kind, c.id.clone());
    commands::save_connection(st, c, Some(String::new())).unwrap();
    service::connect(st, &kind, &id).await.unwrap();
    (kind, id)
}

async fn exec(st: &AppState, kind: DbKind, id: &str, sql: &str) {
    service::query(st, &kind, id, sql, None).await.unwrap();
}

/// 整表内容(按 id 排序),用来比对撤销前后。
async fn dump(st: &AppState, kind: DbKind, id: &str) -> Vec<Vec<Option<String>>> {
    service::query(st, &kind, id, "SELECT id, status, note FROM undo_items ORDER BY id", None)
        .await
        .unwrap()
        .rows
}

async fn check_round_trips(st: &AppState, kind: DbKind, id: &str) {
    exec(st, kind, id, "DROP TABLE IF EXISTS undo_items").await;
    exec(st, kind, id, "CREATE TABLE undo_items (id INT PRIMARY KEY, status VARCHAR(20), note VARCHAR(50))").await;
    exec(st, kind, id, "INSERT INTO undo_items VALUES (1,'paid',NULL),(2,'paid','it''s'),(3,'cancelled','x'),(4,'cancelled',NULL)").await;
    let before = dump(st, kind, id).await;

    // 一段里两条写语句:先改再删;撤销倒序执行
    let sql = "UPDATE undo_items SET status = 'archived', note = 'n' WHERE status = 'paid'; DELETE FROM undo_items WHERE id >= 3";
    let prep = service::undo_prepare(st, &kind, id, sql).await.unwrap();
    assert!(prep.reason.is_none(), "{:?}", prep.reason);
    assert_eq!(prep.rows, 4);
    assert_eq!(prep.statements.len(), 4);
    assert!(prep.statements[0].starts_with("INSERT"), "删除的先撤销:{:?}", prep.statements);
    for stmt in datum_core::sql::stmt::statements(sql, datum_core::sql::Dialect::from_kind(&kind).unwrap()) {
        exec(st, kind, id, &stmt).await;
    }
    assert_ne!(dump(st, kind, id).await, before);
    service::import_sql(st, &kind, id, prep.statements).await.unwrap();
    assert_eq!(dump(st, kind, id).await, before, "撤销后应回到原样");

    // 多表写法:按目标表的快照撤销
    exec(st, kind, id, "DROP TABLE IF EXISTS undo_refs").await;
    exec(st, kind, id, "CREATE TABLE undo_refs (id INT PRIMARY KEY, item_id INT)").await;
    exec(st, kind, id, "INSERT INTO undo_refs VALUES (1, 3), (2, 3), (3, 4)").await;
    let multi = match kind {
        DbKind::Mysql => "UPDATE undo_items i JOIN undo_refs r ON r.item_id = i.id SET i.note = 'joined'; DELETE i FROM undo_items i JOIN undo_refs r ON r.item_id = i.id WHERE r.id = 3",
        DbKind::Pg => "UPDATE undo_items i SET note = 'joined' FROM undo_refs r WHERE r.item_id = i.id; DELETE FROM undo_items i USING undo_refs r WHERE r.item_id = i.id AND r.id = 3",
        _ => "UPDATE undo_items SET note = 'joined' FROM undo_refs r WHERE r.item_id = undo_items.id",
    };
    let prep = service::undo_prepare(st, &kind, id, multi).await.unwrap();
    assert!(prep.reason.is_none(), "{:?}", prep.reason);
    for stmt in datum_core::sql::stmt::statements(multi, datum_core::sql::Dialect::from_kind(&kind).unwrap()) {
        exec(st, kind, id, &stmt).await;
    }
    assert_ne!(dump(st, kind, id).await, before);
    service::import_sql(st, &kind, id, prep.statements).await.unwrap();
    assert_eq!(dump(st, kind, id).await, before, "多表写法撤销后应回到原样");
    exec(st, kind, id, "DROP TABLE undo_refs").await;

    // 二进制列:非 UTF-8 的字节撤销后原样回来
    let (ty, hex) = match kind {
        DbKind::Pg => ("BYTEA", "encode(b, 'hex')"),
        DbKind::Mysql => ("BLOB", "LOWER(HEX(b))"),
        _ => ("BLOB", "LOWER(HEX(b))"),
    };
    exec(st, kind, id, "DROP TABLE IF EXISTS undo_bin").await;
    exec(st, kind, id, &format!("CREATE TABLE undo_bin (id INT PRIMARY KEY, b {ty}, t VARCHAR(10))")).await;
    let lit = |h: &str| if kind == DbKind::Pg { format!("decode('{h}', 'hex')") } else { format!("X'{h}'") };
    exec(st, kind, id, &format!("INSERT INTO undo_bin VALUES (1, {}, 'a'), (2, {}, NULL), (3, NULL, 'c')", lit("ff00fe80"), lit(""))).await;
    let bin_sql = format!("SELECT id, {hex}, t FROM undo_bin ORDER BY id");
    let bin = || service::query(st, &kind, id, &bin_sql, None);
    let before_bin = bin().await.unwrap().rows;
    for sql in ["DELETE FROM undo_bin", "UPDATE undo_bin SET b = NULL, t = 'z'"] {
        let prep = service::undo_prepare(st, &kind, id, sql).await.unwrap();
        assert!(prep.reason.is_none(), "{sql}: {:?}", prep.reason);
        exec(st, kind, id, sql).await;
        service::import_sql(st, &kind, id, prep.statements).await.unwrap();
        assert_eq!(bin().await.unwrap().rows, before_bin, "{sql} 撤销后二进制值应原样");
    }
    exec(st, kind, id, "DROP TABLE undo_bin").await;

    // 带库 / schema 前缀:表结构按语句里的那张表取(同名表主键不同,取错会按错误的键改回去)
    if kind != DbKind::Sqlite {
        exec(st, kind, id, "DROP TABLE IF EXISTS undo_q").await;
        exec(st, kind, id, "CREATE TABLE undo_q (id INT PRIMARY KEY)").await;
        exec(st, kind, id, "CREATE SCHEMA IF NOT EXISTS undo_s").await;
        exec(st, kind, id, "DROP TABLE IF EXISTS undo_s.undo_q").await;
        exec(st, kind, id, "CREATE TABLE undo_s.undo_q (code INT PRIMARY KEY, id INT, v VARCHAR(10))").await;
        exec(st, kind, id, "INSERT INTO undo_s.undo_q VALUES (1, 7, 'a'), (2, 7, 'b')").await;
        let sql = "UPDATE undo_s.undo_q SET v = 'z' WHERE code = 1";
        let prep = service::undo_prepare(st, &kind, id, sql).await.unwrap();
        assert!(prep.reason.is_none(), "{:?}", prep.reason);
        exec(st, kind, id, sql).await;
        service::import_sql(st, &kind, id, prep.statements).await.unwrap();
        let rows = service::query(st, &kind, id, "SELECT code, v FROM undo_s.undo_q ORDER BY code", None).await.unwrap().rows;
        let want: Vec<Vec<Option<String>>> = vec![vec![Some("1".into()), Some("a".into())], vec![Some("2".into()), Some("b".into())]];
        assert_eq!(rows, want, "按 undo_s.undo_q 的主键撤销");
        if kind == DbKind::Pg {
            // 没加引号的大写名字按 PG 的规则折成小写
            let r = service::undo_prepare(st, &kind, id, "UPDATE Undo_S.Undo_Q SET v = 'z' WHERE code = 1").await.unwrap();
            assert!(r.reason.is_none(), "{:?}", r.reason);
        }
        let r = service::undo_prepare(st, &kind, id, "DELETE FROM undo_nowhere.undo_q").await.unwrap();
        assert!(r.reason.is_some(), "取不到表结构不提供撤销");
        exec(st, kind, id, "DROP TABLE undo_s.undo_q").await;
        exec(st, kind, id, "DROP SCHEMA undo_s").await;
        exec(st, kind, id, "DROP TABLE undo_q").await;
    }

    // 生成列与 PG 的 GENERATED ALWAYS 标识列:插回时略过生成列、标识列保留原值
    if kind != DbKind::Sqlite {
        exec(st, kind, id, "DROP TABLE IF EXISTS undo_gen").await;
        let ddl = match kind {
            DbKind::Pg => "CREATE TABLE undo_gen (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, a INT, b INT GENERATED ALWAYS AS (a * 2) STORED)",
            _ => "CREATE TABLE undo_gen (id INT AUTO_INCREMENT PRIMARY KEY, a INT, b INT AS (a * 2) VIRTUAL, c INT AS (a + 1) STORED)",
        };
        exec(st, kind, id, ddl).await;
        exec(st, kind, id, "INSERT INTO undo_gen (a) VALUES (1), (2), (3)").await;
        let gen_rows = || service::query(st, &kind, id, "SELECT * FROM undo_gen ORDER BY id", None);
        let before_gen = gen_rows().await.unwrap().rows;
        let sql = "DELETE FROM undo_gen WHERE a >= 2";
        let prep = service::undo_prepare(st, &kind, id, sql).await.unwrap();
        assert!(prep.reason.is_none(), "{:?}", prep.reason);
        exec(st, kind, id, sql).await;
        service::import_sql(st, &kind, id, prep.statements).await.unwrap();
        assert_eq!(gen_rows().await.unwrap().rows, before_gen, "撤销后生成列重新算出、id 保持原值");
        exec(st, kind, id, "DROP TABLE undo_gen").await;
    }

    // 外键级联删除 / 置空子表行:撤销恢复不了子表,不提供
    exec(st, kind, id, "DROP TABLE IF EXISTS undo_child").await;
    exec(st, kind, id, "DROP TABLE IF EXISTS undo_parent").await;
    exec(st, kind, id, "CREATE TABLE undo_parent (id INT PRIMARY KEY)").await;
    exec(st, kind, id, "CREATE TABLE undo_child (id INT PRIMARY KEY, p INT, FOREIGN KEY (p) REFERENCES undo_parent (id) ON DELETE CASCADE)").await;
    let r = service::undo_prepare(st, &kind, id, "DELETE FROM undo_parent WHERE id = 1").await.unwrap();
    assert!(r.reason.as_deref().is_some_and(|x| x.contains("cascade")), "{:?}", r.reason);
    let r = service::undo_prepare(st, &kind, id, "UPDATE undo_parent SET id = id WHERE id = 1").await.unwrap();
    assert!(!r.reason.as_deref().unwrap_or("").contains("cascade"), "只拦 DELETE:{:?}", r.reason);
    let r = service::undo_prepare(st, &kind, id, "DELETE FROM undo_child WHERE id = 1").await.unwrap();
    assert!(r.reason.is_none(), "子表自己没被级联引用:{:?}", r.reason);
    exec(st, kind, id, "DROP TABLE undo_child").await;
    exec(st, kind, id, "DROP TABLE undo_parent").await;

    // 不能撤销的情况给出原因
    exec(st, kind, id, "CREATE TABLE IF NOT EXISTS undo_nopk (a INT, b INT)").await;
    let r = service::undo_prepare(st, &kind, id, "UPDATE undo_nopk SET b = 1").await.unwrap();
    assert!(r.statements.is_empty() && r.reason.is_some());
    let r = service::undo_prepare(st, &kind, id, "UPDATE undo_items SET id = id + 10").await.unwrap();
    assert!(r.reason.unwrap().contains("primary key"));
    let r = service::undo_prepare(st, &kind, id, "INSERT INTO undo_items VALUES (9,'x',NULL)").await.unwrap();
    assert!(r.reason.is_some());
    let r = service::undo_prepare(st, &kind, id, "TRUNCATE TABLE undo_items").await.unwrap();
    assert!(r.reason.is_some());
    // 快照全程只读:数据没动
    assert_eq!(dump(st, kind, id).await, before);
    exec(st, kind, id, "DROP TABLE undo_nopk").await;
    exec(st, kind, id, "DROP TABLE undo_items").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_undo() {
    let st = state();
    let file = st.config_dir.join("undo.db");
    rusqlite::Connection::open(&file).unwrap();
    let (kind, id) = connect(&st, conn(DbKind::Sqlite, 0, "", "", Some(file.display().to_string()))).await;
    check_round_trips(&st, kind, &id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_undo() {
    let Some(port) = std::env::var("DATUM_UNDO_PG").ok().and_then(|p| p.parse().ok()) else {
        return;
    };
    let st = state();
    let (kind, id) = connect(&st, conn(DbKind::Pg, port, "postgres", "postgres", None)).await;
    check_round_trips(&st, kind, &id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_undo() {
    let Some(port) = std::env::var("DATUM_UNDO_MYSQL").ok().and_then(|p| p.parse().ok()) else {
        return;
    };
    let st = state();
    let (kind, boot) = connect(&st, conn(DbKind::Mysql, port, "root", "", None)).await;
    exec(&st, kind, &boot, "CREATE DATABASE IF NOT EXISTS datum_undo_test").await;
    let (kind, id) = connect(&st, conn(DbKind::Mysql, port, "root", "datum_undo_test", None)).await;
    check_round_trips(&st, kind, &id).await;
    exec(&st, kind, &id, "DROP DATABASE datum_undo_test").await;
}
