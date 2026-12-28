//! 没写 LIMIT 的查询读满行数上限后提前结束:要快,且不能影响写语句、有副作用的语句、
//! 用户开着的事务和同一会话的下一条语句。
//! 需要本机 PG / MySQL,默认忽略(各自新建一个库,用完删掉):
//!   DATUM_TEST_PG=端口(用户 postgres)DATUM_TEST_MYSQL=端口(用户 root)
//!   cargo test -p datum-core --test row_cap -- --include-ignored --nocapture

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::pg::client::QueryResult;
use datum_core::service;
use std::time::{Duration, Instant};

const PG: DbKind = DbKind::Pg;
const MY: DbKind = DbKind::Mysql;
const ROWS: u32 = 400_000;

struct Db {
    st: AppState,
    kind: DbKind,
    admin: String,
    id: String,
    name: String,
}

async fn connect(st: &AppState, kind: DbKind, database: &str) -> String {
    let (var, user) = if kind == PG { ("DATUM_TEST_PG", "postgres") } else { ("DATUM_TEST_MYSQL", "root") };
    let id = format!("rowcap-{}", uuid::Uuid::new_v4());
    let c = Connection {
        id: id.clone(),
        name: "rowcap".into(),
        kind,
        env: Env::Local,
        host: "127.0.0.1".into(),
        port: std::env::var(var).unwrap_or_else(|_| panic!("{var}=端口")).parse().unwrap(),
        user: user.into(),
        database: database.into(),
        plaintext_password: None,
        file_path: None,
        ssl_mode: SslMode::Disable,
        mcp_access: Default::default(),
        ssh: None,
    };
    commands::save_connection(st, c, Some(std::env::var("DATUM_TEST_PASSWORD").unwrap_or_default())).unwrap();
    service::connect(st, &kind, &id).await.unwrap();
    id
}

impl Db {
    async fn new(kind: DbKind) -> Self {
        let dir = std::env::temp_dir().join(format!("datum-rowcap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let st = AppState::new(dir);
        let admin = connect(&st, kind, if kind == PG { "postgres" } else { "mysql" }).await;
        let name = format!("agent_fix_perf_{}", uuid::Uuid::new_v4().simple());
        service::query(&st, &kind, &admin, &format!("CREATE DATABASE {name}"), None).await.unwrap();
        let id = connect(&st, kind, &name).await;
        let db = Self { st, kind, admin, id, name };
        db.exec("CREATE TABLE big (id INT PRIMARY KEY, v VARCHAR(200))").await;
        if kind == PG {
            db.exec(&format!("INSERT INTO big SELECT g, repeat('x', 150) FROM generate_series(1, {ROWS}) g")).await;
        } else {
            db.exec("INSERT INTO big WITH RECURSIVE s(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM s WHERE i < 999) SELECT i + 1, REPEAT('x', 150) FROM s").await;
            db.exec(&format!("INSERT INTO big SELECT a.id * 1000 + b.id, a.v FROM big a JOIN big b WHERE a.id < {}", ROWS / 1000)).await;
        }
        db.exec("CREATE TABLE log (id INT)").await;
        db
    }

    async fn capped(&self, sql: &str) -> QueryResult {
        service::query(&self.st, &self.kind, &self.id, sql, Some(100)).await.unwrap_or_else(|e| panic!("{sql}: {}", e.display()))
    }

    async fn exec(&self, sql: &str) {
        service::query(&self.st, &self.kind, &self.id, sql, None).await.unwrap_or_else(|e| panic!("{sql}: {}", e.display()));
    }

    async fn count(&self, table: &str) -> String {
        self.capped(&format!("SELECT count(*) FROM {table}")).await.rows[0][0].clone().unwrap()
    }

    /// 前 100 行正确、提前结束(总行数不知道)。
    async fn assert_stops(&self, sql: &str) {
        let r = self.capped(sql).await;
        assert_eq!(r.rows.len(), 100, "{sql}");
        assert_eq!(r.affected, None, "应提前结束: {sql}");
    }

    /// 照旧读完全部行。
    async fn assert_reads_all(&self, sql: &str) {
        let r = self.capped(sql).await;
        assert_eq!(r.rows.len(), 100, "{sql}");
        assert_eq!(r.affected.unwrap_or(0) % ROWS as u64, 0);
        assert!(r.affected.is_some(), "应读完: {sql}");
    }

    async fn drop(self) {
        service::disconnect(&self.st, &self.kind, &self.id).await;
        let force = if self.kind == PG { " WITH (FORCE)" } else { "" };
        service::query(&self.st, &self.kind, &self.admin, &format!("DROP DATABASE {}{force}", self.name), None).await.unwrap();
    }
}

/// 两种库都要成立的行为。
async fn common(db: &Db) {
    let t = Instant::now();
    let all = service::query(&db.st, &db.kind, &db.id, "SELECT * FROM big", None).await.unwrap();
    let full = t.elapsed();
    assert_eq!(all.rows.len(), ROWS as usize);
    let t = Instant::now();
    db.assert_stops("SELECT * FROM big").await;
    println!("{:?} {ROWS} 行:全部读完 {full:?},上限 100 提前结束 {:?}", db.kind, t.elapsed());

    // 紧接着的语句不能被迟到的取消中断:反复「提前结束 → 立刻跑一条要执行一会儿的语句」
    let slow = if db.kind == PG { "SELECT pg_sleep(0.02)" } else { "SELECT SLEEP(0.02)" };
    for _ in 0..40 {
        db.assert_stops("SELECT * FROM big").await;
        let r = service::query(&db.st, &db.kind, &db.id, slow, None).await.unwrap();
        // MySQL 的 SLEEP 被中断时返回 1 而不是报错
        assert!(matches!(r.rows[0][0].as_deref(), Some("") | Some("0")), "{:?}", r.rows);
    }
    // 写语句紧跟其后也要完整生效
    for i in 0..10 {
        db.assert_stops("SELECT * FROM big").await;
        db.exec(&format!("INSERT INTO log VALUES ({i})")).await;
    }
    assert_eq!(db.count("log").await, "10");
    db.exec("DELETE FROM log").await;

    // 正好读满、不到上限:自然结束
    let r = db.capped("SELECT id FROM big WHERE id <= 100").await;
    assert_eq!((r.rows.len(), r.columns), (100, vec!["id".to_string()]));

    // 免确认的只读执行同样提前结束,之后会话恢复可写
    let r = service::query_read_only(&db.st, &db.kind, &db.id, "SELECT * FROM big", Some(100)).await.unwrap();
    assert_eq!((r.rows.len(), r.affected), (100, None));
    db.exec("INSERT INTO log VALUES (1)").await;
    db.exec("DELETE FROM log").await;

    // 用户开着事务:提前结束后事务照常可用,改动能提交
    db.exec("BEGIN").await;
    db.exec("INSERT INTO log VALUES (1)").await;
    db.assert_stops("SELECT * FROM big").await;
    db.assert_stops("SELECT * FROM big;").await;
    let r = service::query_read_only(&db.st, &db.kind, &db.id, "SELECT * FROM big", Some(100)).await.unwrap();
    assert_eq!(r.rows.len(), 100);
    assert_eq!(db.count("log").await, "1", "看得到事务里没提交的改动");
    db.exec("INSERT INTO log VALUES (2)").await;
    db.exec("COMMIT").await;
    assert_eq!(db.count("log").await, "2");
    db.exec("BEGIN").await;
    db.exec("DELETE FROM log").await;
    db.assert_stops("SELECT * FROM big").await;
    db.exec("ROLLBACK").await;
    assert_eq!(db.count("log").await, "2");
    db.exec("DELETE FROM log").await;
    db.assert_stops("SELECT * FROM big").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_stops_after_cap() {
    let db = Db::new(PG).await;
    common(&db).await;
    db.exec("CREATE FUNCTION noisy(i int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (i); RETURN i; END $$").await;
    let all = ROWS.to_string();

    // 写语句返回很多行(RETURNING、CTE 写入):全部生效
    db.exec("CREATE TABLE copy (LIKE big)").await;
    let r = db.capped("INSERT INTO copy SELECT * FROM big RETURNING id").await;
    assert_eq!((r.rows.len(), r.affected), (100, Some(ROWS as u64)));
    assert_eq!(db.count("copy").await, all);
    db.capped("UPDATE copy SET v = 'y' RETURNING id").await;
    assert_eq!(db.count("copy WHERE v = 'y'").await, all);
    let r = db.capped("WITH d AS (DELETE FROM copy RETURNING id) SELECT * FROM d").await;
    assert_eq!(r.rows.len(), 100);
    assert_eq!(db.count("copy").await, "0");

    // 有副作用的函数:直接调用、藏在视图里、重载内置函数名,每一行都要执行到
    db.assert_reads_all("SELECT noisy(id) FROM big").await;
    assert_eq!(db.count("log").await, all);
    db.exec("TRUNCATE log").await;
    db.exec("CREATE VIEW quiet AS SELECT noisy(id) AS id FROM big").await;
    db.assert_reads_all("SELECT * FROM quiet").await;
    assert_eq!(db.count("log").await, all);
    db.exec("TRUNCATE log").await;
    db.exec("BEGIN").await;
    let r = db.capped("SELECT * FROM quiet").await;
    assert_eq!(r.rows.len(), 100);
    assert_eq!(db.count("log").await, all, "事务里用游标时也要执行到每一行");
    db.exec("COMMIT").await;
    db.exec("TRUNCATE log").await;
    db.exec("CREATE FUNCTION lower(i int) RETURNS int LANGUAGE sql AS 'SELECT noisy(i)'").await;
    db.assert_reads_all("SELECT lower(id) FROM big").await;
    assert_eq!(db.count("log").await, all);
    db.exec("DROP FUNCTION lower(int)").await;

    // 辅助会话被占着:等不到就照旧读完,不报错
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let hold = db.st.pg_pool.with_meta(&db.id, |_| Box::pin(async move { released.await.is_ok() }));
    let (held, _) = tokio::join!(hold, async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        db.assert_reads_all("SELECT * FROM big").await;
        release.send(()).unwrap();
    });
    held.unwrap();

    // 事务里语句本身出错:与以前一样进入出错状态,ROLLBACK 后可用
    db.exec("BEGIN").await;
    assert!(service::query(&db.st, &PG, &db.id, "SELECT * FROM no_such_table", Some(100)).await.is_err());
    assert!(service::query(&db.st, &PG, &db.id, "SELECT * FROM big", Some(100)).await.is_err());
    db.exec("ROLLBACK").await;
    db.assert_stops("SELECT * FROM big").await;
    db.drop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn mysql_stops_after_cap() {
    let db = Db::new(MY).await;
    common(&db).await;
    // 用户变量逐行累加:必须读完
    db.exec("SET @n = 0").await;
    db.capped("SELECT @n := @n + 1 FROM big").await;
    assert_eq!(db.capped("SELECT @n").await.rows[0][0].as_deref(), Some(ROWS.to_string().as_str()));
    // 视图里可能调用有副作用的函数:照旧读完
    db.exec("CREATE VIEW quiet AS SELECT * FROM big").await;
    let r = db.capped("SELECT * FROM quiet").await;
    assert_eq!((r.rows.len(), r.affected.is_some()), (100, true));
    db.assert_stops("SELECT * FROM big").await;
    db.drop().await;
}

/// 表格批量删行的撤销准备:一批合成几条查询,撤销后数据与原来一致。
async fn grid_undo(db: &Db) {
    db.exec("CREATE TABLE items (id BIGINT PRIMARY KEY, name VARCHAR(50), note TEXT)").await;
    let vals = (0..500).map(|i| format!("({i}, 'it''s {i}', {})", if i % 3 == 0 { "NULL".into() } else { format!("'n{i}'") }));
    db.exec(&format!("INSERT INTO items VALUES {}", vals.collect::<Vec<_>>().join(","))).await;
    let all = "SELECT * FROM items ORDER BY id";
    let before = service::query(&db.st, &db.kind, &db.id, all, None).await.unwrap().rows;
    let q = if db.kind == PG { '"' } else { '`' };
    let sql: Vec<String> = (0..450).map(|i| format!("DELETE FROM items WHERE {q}id{q} = '{i}'")).collect();
    let t = Instant::now();
    let undo = service::undo_prepare(&db.st, &db.kind, &db.id, &sql.join(";\n")).await.unwrap();
    println!("{:?} 删 450 行的撤销准备 {:?}", db.kind, t.elapsed());
    assert_eq!((undo.reason.as_deref(), undo.rows, undo.statements.len()), (None, 450, 450));
    assert_eq!(undo.snapshots.iter().map(|s| s.keys.len()).sum::<usize>(), 450);
    assert!(undo.snapshots.len() <= 3);
    for s in &sql {
        db.exec(s).await;
    }
    assert_eq!(db.count("items").await, "50");
    for s in &undo.statements {
        db.exec(s).await;
    }
    assert_eq!(service::query(&db.st, &db.kind, &db.id, all, None).await.unwrap().rows, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn grid_undo_prepare_is_batched() {
    for kind in [PG, MY] {
        let db = Db::new(kind).await;
        grid_undo(&db).await;
        db.drop().await;
    }
}

/// 结构对比用的整库结构(PG 一次取回)与逐表取的一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_bulk_table_details_match_single() {
    let db = Db::new(PG).await;
    for i in 0..60 {
        db.exec(&format!(
            "CREATE TABLE \"T {i}\" (b text DEFAULT 'x' NOT NULL, a bigserial, c numeric(10,2), PRIMARY KEY (b, a)); \
             COMMENT ON COLUMN \"T {i}\".c IS '价格'; CREATE INDEX \"i {i}\" ON \"T {i}\" (c, a); ALTER TABLE \"T {i}\" DROP COLUMN c, ADD d int UNIQUE"
        )).await;
    }
    db.exec("CREATE TABLE no_columns ()").await;
    let t = Instant::now();
    let mut all = datum_core::pg::browse::all_table_details(&db.st.pg_pool, &db.id).await.unwrap();
    let bulk = t.elapsed();
    let t = Instant::now();
    for table in service::list_objects(&db.st, &PG, &db.id).await.unwrap() {
        let one = service::table_detail(&db.st, &PG, &db.id, &table).await.unwrap();
        match all.remove(&table) {
            Some(d) => assert_eq!(serde_json::to_value(d).unwrap(), serde_json::to_value(one).unwrap(), "{table}"),
            None => assert!(one.columns.is_empty(), "{table}"),
        }
    }
    assert!(all.is_empty());
    println!("60 多张表的结构:一次取回 {bulk:?},逐表 {:?}", t.elapsed());
    db.drop().await;
}

/// 几条改动并成一次快照后,撤销仍按执行的倒序来:唯一列依次换值、自引用外键先删子行再删父行都撤得回去。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn merged_undo_keeps_statement_order() {
    for kind in [PG, MY] {
        let db = Db::new(kind).await;
        let q = if kind == PG { '"' } else { '`' };
        let binary = if kind == PG { "bytea" } else { "VARBINARY(20)" };
        db.exec(&format!("CREATE TABLE u (id INT PRIMARY KEY, code VARCHAR(20) UNIQUE, b {binary})")).await;
        db.exec("INSERT INTO u VALUES (1, 'A', NULL), (2, 'B', NULL)").await;
        db.exec("CREATE TABLE n (id INT PRIMARY KEY, parent INT, FOREIGN KEY (parent) REFERENCES n (id))").await;
        db.exec("INSERT INTO n VALUES (5, NULL), (1, 5)").await;
        let update = |id: u8, v: &str| format!("UPDATE u SET code = '{v}' WHERE {q}id{q} = '{id}'");
        let delete = |id: u8| format!("DELETE FROM n WHERE {q}id{q} = '{id}'");
        for (table, sql) in [("u", [update(1, "C"), update(2, "A")]), ("n", [delete(1), delete(5)])] {
            let all = format!("SELECT * FROM {table} ORDER BY id");
            let before = service::query(&db.st, &db.kind, &db.id, &all, None).await.unwrap().rows;
            let undo = service::undo_prepare(&db.st, &db.kind, &db.id, &sql.join(";\n")).await.unwrap();
            assert_eq!((undo.reason.as_deref(), undo.snapshots.len(), undo.statements.len()), (None, 1, 2), "{table}");
            for s in sql.iter().chain(&undo.statements) {
                db.exec(s).await;
            }
            assert_eq!(service::query(&db.st, &db.kind, &db.id, &all, None).await.unwrap().rows, before, "{table}");
        }
        db.drop().await;
    }
}
