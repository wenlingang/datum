//! 跨库数据迁移:结构(主键 / 非空 / 索引 / 外键 / 自增)与数据一起搬过去。
//! SQLite → SQLite 默认就跑;涉及 PG / MySQL 的需要本机数据库,默认忽略:
//!   DATUM_TEST_PG=端口(postgres、空密码)  DATUM_TEST_MYSQL=端口(root、空密码)
//!   cargo test -p datum-core --test transfer -- --include-ignored

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::service;
use datum_core::transfer::run::{Progress, Status};
use datum_core::transfer::{Action, Mode, Options, TableChoice};
use std::path::PathBuf;
use std::time::Duration;

struct Ctx {
    st: AppState,
    dir: PathBuf,
}

impl Drop for Ctx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn ctx() -> Ctx {
    let dir = std::env::temp_dir().join(format!("datum-xfer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    Ctx { st: AppState::new(dir.join("cfg")), dir }
}

fn conn(kind: DbKind, id: &str, port: u16, user: &str, db: &str, file: Option<String>, env: Env) -> Connection {
    Connection {
        id: id.into(),
        name: id.into(),
        kind,
        env,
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

impl Ctx {
    /// 新建一个 SQLite 文件并登记为连接。
    fn sqlite(&self, id: &str, sql: &str, env: Env) -> String {
        let path = self.dir.join(format!("{id}.db"));
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(sql).unwrap();
        let file = path.to_string_lossy().into_owned();
        commands::save_connection(&self.st, conn(DbKind::Sqlite, id, 0, "", "", Some(file.clone()), env), Some(String::new())).unwrap();
        file
    }

    async fn add(&self, kind: DbKind, id: &str, port: u16, user: &str, db: &str) {
        commands::save_connection(&self.st, conn(kind, id, port, user, db, None, Env::Local), Some(String::new())).unwrap();
        service::connect(&self.st, &kind, id).await.unwrap();
    }

    async fn q(&self, kind: DbKind, id: &str, sql: &str) -> Vec<Vec<Option<String>>> {
        service::query(&self.st, &kind, id, sql, None).await.unwrap_or_else(|e| panic!("{sql}: {}", e.display())).rows
    }
}

fn opts(src: &str, dst: &str, tables: &[&str], mode: Mode) -> Options {
    Options {
        source_id: src.into(),
        target_id: dst.into(),
        tables: tables.iter().map(|t| TableChoice { source: t.to_string(), ..Default::default() }).collect(),
        mode,
        include_indexes: true,
        include_foreign_keys: true,
        batch_size: 2,
        stop_on_error: false,
        confirmed: false,
    }
}

async fn wait(st: &AppState, job: &str) -> Progress {
    for _ in 0..600 {
        let p = service::transfer_progress(st, job).unwrap();
        if p.done {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("transfer did not finish");
}

async fn transfer(st: &AppState, o: Options) -> Progress {
    let job = service::transfer_start(st, o).await.unwrap_or_else(|e| panic!("{}", e.display()));
    let p = wait(st, &job).await;
    assert!(p.error.is_none(), "{:?}", p.error);
    p
}

fn assert_all_done(p: &Progress) {
    for t in &p.tables {
        assert_eq!(t.status, Status::Done, "{}: {:?} {:?}", t.source, t.error, t.warnings);
    }
    assert!(p.fk_errors.is_empty(), "{:?}", p.fk_errors);
}

const LITE_FIXTURE: &str = "
CREATE TABLE customers (
  id INTEGER PRIMARY KEY,
  name VARCHAR(50) NOT NULL,
  email TEXT,
  active BOOLEAN NOT NULL DEFAULT 1,
  balance NUMERIC(12,2),
  score REAL,
  big BIGINT,
  born DATE,
  created DATETIME DEFAULT CURRENT_TIMESTAMP,
  meta JSON,
  avatar BLOB,
  uid UUID
);
CREATE UNIQUE INDEX customers_email ON customers(email);
CREATE TABLE orders (
  id INTEGER PRIMARY KEY,
  customer_id INTEGER NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
  total NUMERIC(10,2) NOT NULL DEFAULT 0,
  note TEXT
);
CREATE INDEX orders_customer ON orders(customer_id);
INSERT INTO customers VALUES
  (1, '张三 ✓', 'zs@example.com', 1, 1234567.89, 3.5, 9007199254740993, '1990-02-03', '2024-03-01 12:34:56', '{\"a\":[1,2],\"b\":\"x\"}', X'00FF10', '6f1c2a4e-3b5d-4c7e-9f00-112233445566'),
  (2, 'O''Brien \\ back', NULL, 0, NULL, NULL, NULL, NULL, '2024-03-02 00:00:00', NULL, NULL, NULL),
  (5, 'emoji 😀', 'e@example.com', 1, -0.5, -1e-3, -9223372036854775808, '2000-12-31', '1999-12-31 23:59:59', '[]', X'', NULL);
INSERT INTO orders VALUES (1, 1, 10.5, 'first'), (2, 1, 0, NULL), (3, 5, 99.99, '多字节');
";

fn lite(path: &str) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

fn lite_rows(path: &str, sql: &str) -> Vec<Vec<String>> {
    let c = lite(path);
    let mut stmt = c.prepare(sql).unwrap();
    let n = stmt.column_count();
    stmt.query_map([], |r| {
        Ok((0..n)
            .map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "NULL".to_string(),
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                rusqlite::types::ValueRef::Real(v) => v.to_string(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                rusqlite::types::ValueRef::Blob(b) => format!("x{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
            })
            .collect())
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_to_sqlite_copies_schema_and_data() {
    let c = ctx();
    let src = c.sqlite("src", LITE_FIXTURE, Env::Local);
    let dst = c.sqlite("dst", "CREATE TABLE unrelated (x INT);", Env::Local);

    let plan = service::transfer_plan(&c.st, &opts("src", "dst", &["orders", "customers"], Mode::Create)).await.unwrap();
    // 被引用的表排在前面
    assert_eq!(plan.tables.iter().map(|t| t.source.as_str()).collect::<Vec<_>>(), vec!["customers", "orders"]);
    assert!(plan.tables.iter().all(|t| t.error.is_none() && t.action == Action::Create));
    assert!(plan.sql.contains("CREATE TABLE \"customers\""), "{}", plan.sql);
    assert!(plan.sql.contains("CREATE UNIQUE INDEX \"customers_email\""));
    assert!(!plan.needs_confirm && plan.blocked.is_none());

    let p = transfer(&c.st, opts("src", "dst", &["orders", "customers"], Mode::Create)).await;
    assert_all_done(&p);
    assert_eq!(p.tables.iter().map(|t| t.rows).collect::<Vec<_>>(), vec![3, 3]);

    // 数据逐值一致(含 NULL、Unicode、二进制、大整数)
    for sql in ["SELECT * FROM customers ORDER BY id", "SELECT * FROM orders ORDER BY id"] {
        assert_eq!(lite_rows(&src, sql), lite_rows(&dst, sql), "{sql}");
    }
    // 主键、非空、默认值、索引、外键
    let cols = lite_rows(&dst, "SELECT name, \"notnull\", pk, dflt_value FROM pragma_table_info('customers') ORDER BY cid");
    // INTEGER PRIMARY KEY 照源表原样写(rowid 别名本就不会是 NULL,pragma 里 notnull 为 0)
    assert_eq!(cols[0], vec!["id", "0", "1", "NULL"]);
    assert_eq!(cols[1][1], "1");
    assert_eq!(cols[3][3], "1");
    assert_eq!(lite_rows(&dst, "SELECT \"unique\" FROM pragma_index_list('customers') WHERE name = 'customers_email'"), vec![vec!["1"]]);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM pragma_index_list('orders') WHERE name = 'orders_customer'"), vec![vec!["1"]]);
    assert_eq!(
        lite_rows(&dst, "SELECT \"table\", \"from\", \"to\", on_delete FROM pragma_foreign_key_list('orders')"),
        vec![vec!["customers", "customer_id", "id", "CASCADE"]]
    );
    // INTEGER PRIMARY KEY:下一条自动取 max + 1
    lite(&dst).execute("INSERT INTO customers (name) VALUES ('next')", []).unwrap();
    assert_eq!(lite_rows(&dst, "SELECT max(id) FROM customers"), vec![vec!["6"]]);

    // 再来一次「新建」:表已存在,这次逐表报错,数据不变
    let p = transfer(&c.st, opts("src", "dst", &["customers"], Mode::Create)).await;
    assert_eq!(p.tables[0].status, Status::Failed);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM customers"), vec![vec!["4"]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_append_matches_columns_by_name_and_recreate() {
    let c = ctx();
    c.sqlite("src", LITE_FIXTURE, Env::Local);
    let dst = c.sqlite("dst", "CREATE TABLE orders (ID INTEGER PRIMARY KEY, Total REAL, extra TEXT DEFAULT 'x'); INSERT INTO orders VALUES (100, 1, 'keep');", Env::Local);
    let plan = service::transfer_plan(&c.st, &opts("src", "dst", &["orders"], Mode::CreateOrAppend)).await.unwrap();
    let t = &plan.tables[0];
    assert_eq!(t.action, Action::Append);
    assert_eq!(t.skipped_columns, vec!["customer_id", "note"]);
    let p = transfer(&c.st, opts("src", "dst", &["orders"], Mode::Append)).await;
    assert_all_done(&p);
    assert_eq!(
        lite_rows(&dst, "SELECT ID, Total, extra FROM orders ORDER BY ID"),
        vec![vec!["1", "10.5", "x"], vec!["2", "0", "x"], vec!["3", "99.99", "x"], vec!["100", "1", "keep"]]
    );
    // 删除后重建:原有数据与多出来的列都没了,结构换成源表的
    let p = transfer(&c.st, opts("src", "dst", &["orders"], Mode::Recreate)).await;
    assert_all_done(&p);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM orders"), vec![vec!["3"]]);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM pragma_table_info('orders') WHERE name = 'extra'"), vec![vec!["0"]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_cancel_rolls_back_current_table() {
    let c = ctx();
    c.sqlite(
        "src",
        "CREATE TABLE small (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO small VALUES (1, 'a');
         CREATE TABLE big (id INTEGER PRIMARY KEY, v TEXT);
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 200000)
         INSERT INTO big SELECT n, printf('row %d', n) FROM s;",
        Env::Local,
    );
    let dst = c.sqlite("dst", "", Env::Local);
    let mut o = opts("src", "dst", &["small", "big"], Mode::Create);
    o.batch_size = 50;
    let job = service::transfer_start(&c.st, o).await.unwrap();
    // 等 big 开始写入后取消
    for _ in 0..400 {
        let p = service::transfer_progress(&c.st, &job).unwrap();
        if p.tables.iter().any(|t| t.source == "big" && t.rows > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    service::transfer_cancel(&c.st, &job);
    let p = wait(&c.st, &job).await;
    assert!(p.cancelled);
    let small = p.tables.iter().find(|t| t.source == "small").unwrap();
    let big = p.tables.iter().find(|t| t.source == "big").unwrap();
    assert_eq!(small.status, Status::Done);
    assert_eq!(big.status, Status::Cancelled);
    // 做完的表留着;被取消的表连同建表一起回滚
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM small"), vec![vec!["1"]]);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM sqlite_master WHERE name = 'big'"), vec![vec!["0"]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safety_rules_for_staging_prod_and_same_table() {
    let c = ctx();
    c.sqlite("src", LITE_FIXTURE, Env::Local);
    c.sqlite("stg", "", Env::Staging);
    c.sqlite("prod", "CREATE TABLE customers (id INTEGER PRIMARY KEY);", Env::Prod);

    // staging / prod:没确认不执行
    let err = service::transfer_start(&c.st, opts("src", "stg", &["customers"], Mode::Create)).await.unwrap_err();
    assert!(err.display().contains("confirm"), "{}", err.display());
    let mut o = opts("src", "stg", &["customers"], Mode::Create);
    o.confirmed = true;
    assert_all_done(&transfer(&c.st, o).await);

    // prod 上删除重建:规划标出不可执行,确认了也拒绝
    let plan = service::transfer_plan(&c.st, &opts("src", "prod", &["customers"], Mode::Recreate)).await.unwrap();
    assert!(plan.destructive && plan.needs_confirm && plan.blocked.is_some());
    let mut o = opts("src", "prod", &["customers"], Mode::Recreate);
    o.confirmed = true;
    assert!(service::transfer_start(&c.st, o).await.is_err());
    assert_eq!(lite_rows(&c.dir.join("prod.db").to_string_lossy(), "SELECT count(*) FROM sqlite_master WHERE name = 'customers'"), vec![vec!["1"]]);

    // 同一个库里复制到同名表 = 复制到自己:规划时就报错
    let plan = service::transfer_plan(&c.st, &opts("src", "src", &["customers"], Mode::Append)).await.unwrap();
    assert!(plan.tables[0].error.is_some());
    // 换个名字就行
    let mut o = opts("src", "src", &["customers"], Mode::Create);
    o.tables[0].target = Some("customers_copy".into());
    assert_all_done(&transfer(&c.st, o).await);
}

/// 同一个库里,目标名撞上另一张选中的源表:规划时就报错,删除重建也不会先删掉那张源表。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_db_target_cannot_be_another_selected_source() {
    let c = ctx();
    let src = c.sqlite("src", LITE_FIXTURE, Env::Local);
    let mut o = opts("src", "src", &["customers", "orders"], Mode::Recreate);
    o.tables[1].target = Some("CUSTOMERS".into());
    let plan = service::transfer_plan(&c.st, &o).await.unwrap();
    let orders = plan.tables.iter().find(|t| t.source == "orders").unwrap();
    assert!(orders.error.is_some(), "{:?}", orders);
    let p = transfer(&c.st, o).await;
    assert!(p.tables.iter().all(|t| t.status != Status::Done), "{:?}", p.tables);
    assert_eq!(lite_rows(&src, "SELECT count(*) FROM customers"), vec![vec!["3"]]);
}

/// 两张表映射到同一个目标名:后一张报错,不会互相覆盖。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_tables_cannot_share_a_target_name() {
    let c = ctx();
    c.sqlite("src", LITE_FIXTURE, Env::Local);
    c.sqlite("dst", "", Env::Local);
    let mut o = opts("src", "dst", &["customers", "orders"], Mode::Create);
    o.tables[1].target = Some("customers".into());
    let plan = service::transfer_plan(&c.st, &o).await.unwrap();
    let errs: Vec<_> = plan.tables.iter().map(|t| t.error.is_some()).collect();
    assert_eq!(errs, vec![false, true], "{:?}", plan.tables);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_overrides_apply_to_create_table() {
    let c = ctx();
    c.sqlite("src", LITE_FIXTURE, Env::Local);
    let dst = c.sqlite("dst", "", Env::Local);
    let mut o = opts("src", "dst", &["orders"], Mode::Create);
    o.include_foreign_keys = false;
    o.tables[0].types.insert("note".into(), "VARCHAR(200)".into());
    let plan = service::transfer_plan(&c.st, &o).await.unwrap();
    let note = plan.tables[0].columns.iter().find(|c| c.name == "note").unwrap();
    assert_eq!((note.mapped_type.as_str(), note.target_type.as_str()), ("TEXT", "VARCHAR(200)"));
    assert!(plan.tables[0].create_sql.contains("\"note\" VARCHAR(200)"));
    assert_all_done(&transfer(&c.st, o).await);
    assert_eq!(lite_rows(&dst, "SELECT type FROM pragma_table_info('orders') WHERE name = 'note'"), vec![vec!["VARCHAR(200)"]]);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM pragma_foreign_key_list('orders')"), vec![vec!["0"]]);
}

// ---------------------------------------------------------------- 真实 PG / MySQL

fn pg_port() -> u16 {
    std::env::var("DATUM_TEST_PG").expect("DATUM_TEST_PG=端口").parse().unwrap()
}
fn my_port() -> u16 {
    std::env::var("DATUM_TEST_MYSQL").expect("DATUM_TEST_MYSQL=端口").parse().unwrap()
}

/// 建一个临时库并连上(返回连接 id;库名同 id)。
async fn pg_db(c: &Ctx, name: &str) -> String {
    let admin = format!("{name}_admin");
    c.add(DbKind::Pg, &admin, pg_port(), "postgres", "postgres").await;
    c.q(DbKind::Pg, &admin, &format!("DROP DATABASE IF EXISTS {name}")).await;
    c.q(DbKind::Pg, &admin, &format!("CREATE DATABASE {name}")).await;
    c.add(DbKind::Pg, name, pg_port(), "postgres", name).await;
    name.to_string()
}

async fn pg_drop(c: &Ctx, name: &str) {
    service::disconnect(&c.st, &DbKind::Pg, name).await;
    let _ = service::query(&c.st, &DbKind::Pg, &format!("{name}_admin"), &format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"), None).await;
}

async fn my_db(c: &Ctx, name: &str) -> String {
    let admin = format!("{name}_admin");
    c.add(DbKind::Mysql, &admin, my_port(), "root", "").await;
    c.q(DbKind::Mysql, &admin, &format!("DROP DATABASE IF EXISTS {name}")).await;
    c.q(DbKind::Mysql, &admin, &format!("CREATE DATABASE {name} CHARACTER SET utf8mb4")).await;
    c.add(DbKind::Mysql, name, my_port(), "root", name).await;
    name.to_string()
}

async fn my_drop(c: &Ctx, name: &str) {
    let _ = service::query(&c.st, &DbKind::Mysql, &format!("{name}_admin"), &format!("DROP DATABASE IF EXISTS {name}"), None).await;
}

/// customers 表按方言取出规范化后的值(布尔 0/1、二进制小写十六进制、时间到秒)。
fn customers_sql(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Pg => "SELECT id::text, name, email, CASE WHEN active THEN '1' ELSE '0' END, balance::text, score::text, big::text, \
            born::text, to_char(created, 'YYYY-MM-DD HH24:MI:SS'), meta::text, encode(avatar, 'hex'), uid::text FROM customers ORDER BY id",
        DbKind::Mysql => "SELECT id, name, email, active + 0, CAST(balance AS CHAR), score, big, born, \
            DATE_FORMAT(created, '%Y-%m-%d %H:%i:%s'), meta, LOWER(HEX(avatar)), uid FROM customers ORDER BY id",
        _ => "SELECT id, name, email, active, balance, score, big, born, created, meta, lower(hex(avatar)), uid FROM customers ORDER BY id",
    }
}

async fn customers(c: &Ctx, kind: DbKind, id: &str) -> Vec<Vec<Option<String>>> {
    match kind {
        DbKind::Sqlite => {
            let path = c.dir.join(format!("{id}.db"));
            let conn = lite(&path.to_string_lossy());
            let mut stmt = conn.prepare(customers_sql(kind)).unwrap();
            stmt.query_map([], |r| {
                Ok((0..12)
                    .map(|i| match r.get_ref(i).unwrap() {
                        rusqlite::types::ValueRef::Null => None,
                        rusqlite::types::ValueRef::Integer(v) => Some(v.to_string()),
                        rusqlite::types::ValueRef::Real(v) => Some(v.to_string()),
                        rusqlite::types::ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                        rusqlite::types::ValueRef::Blob(_) => Some("<blob>".into()),
                    })
                    .collect())
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        }
        _ => c.q(kind, id, customers_sql(kind)).await,
    }
}

/// 期望的 customers 数据(与 LITE_FIXTURE 一致)。数值、JSON 按含义比,不按写法。
fn check_customers(rows: &[Vec<Option<String>>], label: &str) {
    assert_eq!(rows.len(), 3, "{label}");
    let s = |r: usize, c: usize| rows[r][c].clone();
    let num = |r: usize, c: usize| s(r, c).map(|v| v.parse::<f64>().unwrap_or_else(|_| panic!("{label} {v}")));
    let json = |r: usize, c: usize| s(r, c).map(|v| serde_json::from_str::<serde_json::Value>(&v).unwrap());
    assert_eq!(s(0, 1).as_deref(), Some("张三 ✓"), "{label}");
    assert_eq!(s(1, 1).as_deref(), Some("O'Brien \\ back"), "{label}");
    assert_eq!(s(2, 1).as_deref(), Some("emoji 😀"), "{label}");
    assert_eq!(s(1, 2), None, "{label}");
    assert_eq!([s(0, 3), s(1, 3)], [Some("1".into()), Some("0".into())], "{label}");
    assert_eq!(num(0, 4), Some(1234567.89), "{label}");
    assert_eq!(num(1, 4), None, "{label}");
    assert_eq!(num(0, 5), Some(3.5), "{label}");
    assert_eq!(s(0, 6).as_deref(), Some("9007199254740993"), "{label}");
    assert_eq!(s(2, 6).as_deref(), Some("-9223372036854775808"), "{label}");
    assert_eq!(s(0, 7).as_deref(), Some("1990-02-03"), "{label}");
    assert_eq!(s(0, 8).as_deref(), Some("2024-03-01 12:34:56"), "{label}");
    assert_eq!(json(0, 9), Some(serde_json::json!({"a": [1, 2], "b": "x"})), "{label}");
    assert_eq!(json(2, 9), Some(serde_json::json!([])), "{label}");
    assert_eq!(s(0, 10).as_deref(), Some("00ff10"), "{label}");
    assert_eq!(s(2, 10).as_deref().unwrap_or(""), "", "{label}");
    assert_eq!(s(0, 11).as_deref(), Some("6f1c2a4e-3b5d-4c7e-9f00-112233445566"), "{label}");
}

/// SQLite → PG → MySQL → PG → SQLite 一路搬过去,每一站核对数据与结构;自增在每一站都能接着用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn round_trip_sqlite_pg_mysql_pg_sqlite() {
    let c = ctx();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    c.sqlite("lite_src", LITE_FIXTURE, Env::Local);
    let pg1 = pg_db(&c, &format!("xfer_pg1_{tag}")).await;
    let my = my_db(&c, &format!("xfer_my_{tag}")).await;
    let pg2 = pg_db(&c, &format!("xfer_pg2_{tag}")).await;
    c.sqlite("lite_dst", "", Env::Local);
    let tables = ["customers", "orders"];

    // SQLite → PG
    assert_all_done(&transfer(&c.st, opts("lite_src", &pg1, &tables, Mode::Create)).await);
    check_customers(&customers(&c, DbKind::Pg, &pg1).await, "sqlite→pg");
    let fk = c.q(DbKind::Pg, &pg1, "SELECT confdeltype::text FROM pg_constraint WHERE contype = 'f' AND conrelid = 'orders'::regclass").await;
    assert_eq!(fk, vec![vec![Some("c".into())]]);
    let ix = c.q(DbKind::Pg, &pg1, "SELECT indisunique::text FROM pg_index WHERE indexrelid = 'customers_email'::regclass").await;
    assert_eq!(ix, vec![vec![Some("true".into())]]);
    // 标识列已拨到 max + 1
    c.q(DbKind::Pg, &pg1, "INSERT INTO orders (customer_id, total) VALUES (5, 1)").await;
    assert_eq!(c.q(DbKind::Pg, &pg1, "SELECT max(id)::text FROM orders").await, vec![vec![Some("4".into())]]);
    c.q(DbKind::Pg, &pg1, "DELETE FROM orders WHERE id = 4").await;

    // PG → MySQL
    assert_all_done(&transfer(&c.st, opts(&pg1, &my, &tables, Mode::Create)).await);
    check_customers(&customers(&c, DbKind::Mysql, &my).await, "pg→mysql");
    let fk = c.q(DbKind::Mysql, &my, "SELECT DELETE_RULE FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE()").await;
    assert_eq!(fk, vec![vec![Some("CASCADE".into())]]);
    let nn = c.q(DbKind::Mysql, &my, "SELECT IS_NULLABLE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'customers' AND COLUMN_NAME = 'name'").await;
    assert_eq!(nn, vec![vec![Some("NO".into())]]);
    c.q(DbKind::Mysql, &my, "INSERT INTO customers (name) VALUES ('next')").await;
    assert_eq!(c.q(DbKind::Mysql, &my, "SELECT max(id) FROM customers").await, vec![vec![Some("6".into())]]);
    c.q(DbKind::Mysql, &my, "DELETE FROM customers WHERE id = 6").await;

    // MySQL → PG(另一个库,改表名)
    let mut o = opts(&my, &pg2, &tables, Mode::Create);
    o.tables[0].target = Some("clients".into());
    assert_all_done(&transfer(&c.st, o).await);
    c.q(DbKind::Pg, &pg2, "ALTER TABLE clients RENAME TO customers").await;
    check_customers(&customers(&c, DbKind::Pg, &pg2).await, "mysql→pg");
    let refs = c.q(DbKind::Pg, &pg2, "SELECT confrelid::regclass::text FROM pg_constraint WHERE contype = 'f'").await;
    assert_eq!(refs, vec![vec![Some("customers".into())]]);
    c.q(DbKind::Pg, &pg2, "INSERT INTO customers (name) VALUES ('next')").await;
    assert_eq!(c.q(DbKind::Pg, &pg2, "SELECT max(id)::text FROM customers").await, vec![vec![Some("6".into())]]);
    c.q(DbKind::Pg, &pg2, "DELETE FROM customers WHERE id = 6").await;

    // PG → SQLite
    assert_all_done(&transfer(&c.st, opts(&pg2, "lite_dst", &tables, Mode::Create)).await);
    check_customers(&customers(&c, DbKind::Sqlite, "lite_dst").await, "pg→sqlite");
    let dst = c.dir.join("lite_dst.db").to_string_lossy().into_owned();
    assert_eq!(lite_rows(&dst, "SELECT \"table\", on_delete FROM pragma_foreign_key_list('orders')"), vec![vec!["customers", "CASCADE"]]);

    pg_drop(&c, &pg1).await;
    pg_drop(&c, &pg2).await;
    my_drop(&c, &my).await;
}

/// PG 特有的类型(数组、timestamptz、枚举、jsonb、大精度 numeric、GENERATED ALWAYS 标识列)搬到 MySQL 与 SQLite。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_native_types_to_mysql_and_sqlite() {
    let c = ctx();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let pg = pg_db(&c, &format!("xfer_pgt_{tag}")).await;
    let my = my_db(&c, &format!("xfer_myt_{tag}")).await;
    c.sqlite("lite", "", Env::Local);
    c.q(DbKind::Pg, &pg, "CREATE TYPE mood AS ENUM ('sad', 'happy')").await;
    c.q(DbKind::Pg, &pg, "CREATE TABLE pg_types (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, tags text[], at timestamptz, \
        m mood NOT NULL DEFAULT 'happy', doc jsonb, amount numeric(30,10), flag boolean DEFAULT true, made timestamp DEFAULT now(), bin bytea)").await;
    c.q(DbKind::Pg, &pg, "INSERT INTO pg_types (tags, at, m, doc, amount, flag, bin) VALUES \
        ('{a,b}', '2024-05-06 07:08:09+02', 'sad', '{\"k\": 1}', 12345678901234567890.0123456789, false, '\\x0102'), \
        (NULL, NULL, 'happy', NULL, NULL, NULL, NULL)").await;

    let plan = service::transfer_plan(&c.st, &opts(&pg, &my, &["pg_types"], Mode::Create)).await.unwrap();
    let ddl = &plan.tables[0].create_sql;
    assert!(ddl.contains("`m` ENUM('sad','happy') NOT NULL DEFAULT 'happy'"), "{ddl}");
    assert!(ddl.contains("`made` DATETIME(6) DEFAULT CURRENT_TIMESTAMP(6)"), "{ddl}");
    assert!(plan.tables[0].warnings.iter().any(|w| w.contains("tags")), "{:?}", plan.tables[0].warnings);

    assert_all_done(&transfer(&c.st, opts(&pg, &my, &["pg_types"], Mode::Create)).await);
    let rows = c.q(DbKind::Mysql, &my, "SELECT id, tags, DATE_FORMAT(at, '%Y-%m-%d %H:%i:%s'), m, doc, CAST(amount AS CHAR), flag, LOWER(HEX(bin)) FROM pg_types ORDER BY id").await;
    assert_eq!(rows[0][0].as_deref(), Some("1"));
    assert_eq!(serde_json::from_str::<serde_json::Value>(rows[0][1].as_deref().unwrap()).unwrap(), serde_json::json!(["a", "b"]));
    assert_eq!(rows[0][2].as_deref(), Some("2024-05-06 05:08:09"));
    assert_eq!(rows[0][3].as_deref(), Some("sad"));
    assert_eq!(rows[0][5].as_deref(), Some("12345678901234567890.0123456789"));
    assert_eq!(rows[0][6].as_deref(), Some("0"));
    assert_eq!(rows[0][7].as_deref(), Some("0102"));
    assert_eq!(rows[1][1], None);
    c.q(DbKind::Mysql, &my, "INSERT INTO pg_types (m) VALUES ('happy')").await;
    assert_eq!(c.q(DbKind::Mysql, &my, "SELECT max(id) FROM pg_types").await, vec![vec![Some("3".into())]]);

    assert_all_done(&transfer(&c.st, opts(&pg, "lite", &["pg_types"], Mode::Create)).await);
    let lite_path = c.dir.join("lite.db").to_string_lossy().into_owned();
    let rows = lite_rows(&lite_path, "SELECT id, tags, at, m, amount, flag FROM pg_types ORDER BY id");
    assert_eq!(rows[0][1], "[\"a\",\"b\"]");
    assert_eq!(rows[0][2], "2024-05-06 05:08:09+00:00");
    assert_eq!(rows[0][3], "sad");
    assert_eq!(rows[0][5], "0");
    // 枚举取值用 CHECK 约束守住
    assert!(lite(&lite_path).execute("INSERT INTO pg_types (m) VALUES ('angry')", []).is_err());

    pg_drop(&c, &pg).await;
    my_drop(&c, &my).await;
}

/// MySQL 特有的类型(无符号、TINYINT(1)、ENUM、TIMESTAMP、零日期、BIT、VARBINARY)搬到 PG。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_native_types_to_pg() {
    let c = ctx();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let my = my_db(&c, &format!("xfer_myn_{tag}")).await;
    let pg = pg_db(&c, &format!("xfer_pgn_{tag}")).await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE my_types (id INT UNSIGNED AUTO_INCREMENT PRIMARY KEY, u BIGINT UNSIGNED, flag TINYINT(1) NOT NULL DEFAULT 0, \
        e ENUM('x','y') DEFAULT 'x', ts TIMESTAMP NULL, zero DATETIME NULL, bits BIT(8), bin VARBINARY(4), \
        upd DATETIME DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, KEY idx_e (e))").await;
    c.q(DbKind::Mysql, &my, "SET SESSION sql_mode = ''").await;
    c.q(DbKind::Mysql, &my, "SET time_zone = '+00:00'").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO my_types (id, u, flag, e, ts, zero, bits, bin) VALUES \
        (7, 18446744073709551615, 1, 'y', '2024-01-02 03:04:05', '0000-00-00 00:00:00', b'00000101', X'01020304'), \
        (9, NULL, 0, NULL, NULL, NULL, NULL, NULL)").await;

    let p = transfer(&c.st, opts(&my, &pg, &["my_types"], Mode::Create)).await;
    assert_all_done(&p);
    // 零日期存不下,写成 NULL 并提示;ON UPDATE 去掉并提示
    assert!(p.tables[0].warnings.iter().any(|w| w.contains("NULL")), "{:?}", p.tables[0].warnings);
    assert!(p.tables[0].warnings.iter().any(|w| w.contains("ON UPDATE")), "{:?}", p.tables[0].warnings);
    let rows = c.q(DbKind::Pg, &pg, "SELECT id::text, u::text, flag::text, e, ts::text, zero::text, bits::text, encode(bin, 'hex'), \
        pg_typeof(u)::text, pg_typeof(flag)::text FROM my_types ORDER BY id").await;
    assert_eq!(
        rows[0],
        ["7", "18446744073709551615", "true", "y", "2024-01-02 03:04:05+00", "", "5", "01020304", "numeric", "boolean"]
            .iter()
            .map(|s| if s.is_empty() { None } else { Some(s.to_string()) })
            .collect::<Vec<_>>()
    );
    assert_eq!(rows[1][1], None);
    assert!(c.q(DbKind::Pg, &pg, "SELECT 1 FROM pg_indexes WHERE indexname = 'idx_e'").await.len() == 1);
    // 自增接着 max + 1(先于下面那条失败的插入:PG 序列在插入失败时也会前进)
    c.q(DbKind::Pg, &pg, "INSERT INTO my_types (u) VALUES (1)").await;
    assert_eq!(c.q(DbKind::Pg, &pg, "SELECT max(id)::text FROM my_types").await, vec![vec![Some("10".into())]]);
    // ENUM → text + CHECK
    assert!(service::query(&c.st, &DbKind::Pg, &pg, "INSERT INTO my_types (e) VALUES ('z')", None).await.is_err());

    pg_drop(&c, &pg).await;
    my_drop(&c, &my).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_untyped_pk_copies_every_batch() {
    // 没写类型的主键里存的是整数:按文本翻页会在第一批之后返回 0 行
    let c = ctx();
    c.sqlite("src", "CREATE TABLE t (id PRIMARY KEY, v); INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e');", Env::Local);
    let dst = c.sqlite("dst", "", Env::Local);
    let p = transfer(&c.st, opts("src", "dst", &["t"], Mode::Create)).await;
    assert_all_done(&p);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM t"), vec![vec!["5"]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_recreate_cancel_keeps_old_tables() {
    // 删除重建中途取消:正在复制的表回滚到旧数据,没轮到的表也不会被提前删掉
    let c = ctx();
    c.sqlite(
        "src",
        "CREATE TABLE small (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO small VALUES (1, 'new');
         CREATE TABLE big (id INTEGER PRIMARY KEY, v TEXT);
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 200000)
         INSERT INTO big SELECT n, printf('row %d', n) FROM s;",
        Env::Local,
    );
    let dst = c.sqlite(
        "dst",
        "CREATE TABLE small (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO small VALUES (7, 'old');
         CREATE TABLE big (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO big VALUES (7, 'old');",
        Env::Local,
    );
    let mut o = opts("src", "dst", &["small", "big"], Mode::Recreate);
    o.batch_size = 50;
    let job = service::transfer_start(&c.st, o).await.unwrap();
    for _ in 0..400 {
        let p = service::transfer_progress(&c.st, &job).unwrap();
        if p.tables.iter().any(|t| t.source == "big" && t.rows > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    service::transfer_cancel(&c.st, &job);
    let p = wait(&c.st, &job).await;
    assert!(p.cancelled);
    assert!(p.tables.iter().all(|t| t.status != Status::Done), "{p:?}");
    assert_eq!(lite_rows(&dst, "SELECT v FROM small"), vec![vec!["old"]]);
    assert_eq!(lite_rows(&dst, "SELECT v FROM big"), vec![vec!["old"]]);
}

/// 追加到 PG 的自增列后序列跟着推进;MySQL 主键里的 ENUM 不走按键翻页,一行不漏。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_append_to_pg_serial_and_enum_pk() {
    let c = ctx();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let my = my_db(&c, &format!("xfer_mya_{tag}")).await;
    let pg = pg_db(&c, &format!("xfer_pga_{tag}")).await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, n TEXT)").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO users (id, n) VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE tags (s ENUM('b','a') NOT NULL, id INT NOT NULL, PRIMARY KEY (s, id))").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO tags VALUES ('b', 1), ('b', 2), ('a', 1), ('a', 2), ('a', 3)").await;
    c.q(DbKind::Pg, &pg, "CREATE TABLE users (id bigserial PRIMARY KEY, n text)").await;
    c.q(DbKind::Pg, &pg, "CREATE TABLE logs (id bigserial PRIMARY KEY, n text)").await;
    c.q(DbKind::Pg, &pg, "SELECT setval('logs_id_seq', 50)").await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE logs (id INT AUTO_INCREMENT PRIMARY KEY, n TEXT)").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO logs (id, n) VALUES (1, 'a')").await;
    // 主键在目标上是文本列:没有序列,不该多出警告
    c.q(DbKind::Mysql, &my, "CREATE TABLE codes (id INT PRIMARY KEY)").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO codes VALUES (1)").await;
    c.q(DbKind::Pg, &pg, "CREATE TABLE codes (id text PRIMARY KEY)").await;

    let p = transfer(&c.st, opts(&my, &pg, &["users", "tags", "logs", "codes"], Mode::CreateOrAppend)).await;
    assert_all_done(&p);
    for t in &p.tables {
        assert!(t.warnings.is_empty(), "{}: {:?}", t.source, t.warnings);
    }
    let next = c.q(DbKind::Pg, &pg, "INSERT INTO users (n) VALUES ('new') RETURNING id::text").await;
    assert_eq!(next[0][0].as_deref(), Some("4"));
    // 序列已经跑在最大值前面:不往回拨
    let next = c.q(DbKind::Pg, &pg, "INSERT INTO logs (n) VALUES ('new') RETURNING id::text").await;
    assert_eq!(next[0][0].as_deref(), Some("51"));
    assert_eq!(c.q(DbKind::Pg, &pg, "SELECT count(*)::text FROM tags").await[0][0].as_deref(), Some("5"));
}

/// 追加到已有表时值按目标列的类型写:MySQL tinyint(1)(读成布尔)进 PG integer、整数进 PG boolean,
/// PG boolean 进 MySQL INT、文本里的数字进 PG numeric。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn append_converts_values_to_target_column_types() {
    let c = ctx();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let my = my_db(&c, &format!("xfer_myt_{tag}")).await;
    let pg = pg_db(&c, &format!("xfer_pgt_{tag}")).await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE flags (id INT PRIMARY KEY, on_off TINYINT(1), n INT, amount VARCHAR(20))").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO flags VALUES (1, 1, 0, '1.50'), (2, 0, 2, '3'), (3, NULL, NULL, NULL)").await;
    c.q(DbKind::Pg, &pg, "CREATE TABLE flags (id integer PRIMARY KEY, on_off integer, n boolean, amount numeric(10,2))").await;
    c.q(DbKind::Pg, &pg, "CREATE TABLE marks (id integer PRIMARY KEY, ok boolean)").await;
    c.q(DbKind::Pg, &pg, "INSERT INTO marks VALUES (1, TRUE), (2, FALSE)").await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE marks (id INT PRIMARY KEY, ok INT)").await;

    let p = transfer(&c.st, opts(&my, &pg, &["flags"], Mode::Append)).await;
    assert_all_done(&p);
    let rows = c
        .q(DbKind::Pg, &pg, "SELECT id::text, on_off::text, n::text, amount::text FROM flags ORDER BY id")
        .await;
    let want = |v: &[Option<&str>]| v.iter().map(|s| s.map(String::from)).collect::<Vec<_>>();
    assert_eq!(rows[0], want(&[Some("1"), Some("1"), Some("false"), Some("1.50")]));
    assert_eq!(rows[1], want(&[Some("2"), Some("0"), Some("true"), Some("3.00")]));
    assert_eq!(rows[2], want(&[Some("3"), None, None, None]));

    let p = transfer(&c.st, opts(&pg, &my, &["marks"], Mode::Append)).await;
    assert_all_done(&p);
    let rows = c.q(DbKind::Mysql, &my, "SELECT CAST(id AS CHAR), CAST(ok AS CHAR) FROM marks ORDER BY id").await;
    assert_eq!(rows, vec![want(&[Some("1"), Some("1")]), want(&[Some("2"), Some("0")])]);
    pg_drop(&c, &pg).await;
    my_drop(&c, &my).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_recreate_with_cascade_fk_keeps_child_rows() {
    // 引用方先重建,再删被引用表:目标会话开着外键时,DROP 的隐式 DELETE 会级联删掉刚复制的子表
    let schema = "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id) ON DELETE CASCADE);
         INSERT INTO customers VALUES (1, 'a'), (2, 'b'); INSERT INTO orders VALUES (1, 1), (2, 2);";
    let c = ctx();
    c.sqlite("src", schema, Env::Local);
    let dst = c.sqlite("dst", schema, Env::Local);
    let p = transfer(&c.st, opts("src", "dst", &["customers", "orders"], Mode::Recreate)).await;
    assert_all_done(&p);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM orders"), vec![vec!["2"]]);
    assert_eq!(lite_rows(&dst, "SELECT count(*) FROM customers"), vec![vec!["2"]]);
}

/// MySQL 删除重建:数据先写临时表,复制失败时旧表原样保留、临时表删掉;成功后换成新表。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_recreate_failure_keeps_old_table() {
    let c = ctx();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let src = c.sqlite(
        "src",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, v VARCHAR(3));
         INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, 'too long for varchar 3');",
        Env::Local,
    );
    let my = my_db(&c, &format!("xfer_myr_{tag}")).await;
    c.q(DbKind::Mysql, &my, "CREATE TABLE items (id INT PRIMARY KEY, old_col TEXT)").await;
    c.q(DbKind::Mysql, &my, "INSERT INTO items VALUES (9, 'keep')").await;

    // 预览按真实顺序:先写临时表,最后删旧表、改名
    let plan = service::transfer_plan(&c.st, &opts("src", &my, &["items"], Mode::Recreate)).await.unwrap();
    let at = |needle: &str| plan.sql.find(needle).unwrap_or_else(|| panic!("{needle} not in {}", plan.sql));
    assert!(at("CREATE TABLE `items__datum_new`") < at("DROP TABLE IF EXISTS `items`"));
    assert!(at("DROP TABLE IF EXISTS `items`") < at("RENAME TABLE `items__datum_new` TO `items`"));

    // 第 2 批写入时超长报错(MySQL 8 默认严格模式):旧表和数据都还在,临时表已删
    let p = transfer(&c.st, opts("src", &my, &["items"], Mode::Recreate)).await;
    assert_eq!(p.tables[0].status, Status::Failed, "{:?}", p.tables[0]);
    let s = |v: &[&str]| v.iter().map(|x| Some(x.to_string())).collect::<Vec<_>>();
    assert_eq!(c.q(DbKind::Mysql, &my, "SELECT CAST(id AS CHAR), old_col FROM items").await, vec![s(&["9", "keep"])]);
    let tables = format!("SELECT table_name FROM information_schema.tables WHERE table_schema = '{my}' ORDER BY table_name");
    assert_eq!(c.q(DbKind::Mysql, &my, &tables).await, vec![s(&["items"])]);

    // 源数据改好后再来:换成新表
    lite(&src).execute_batch("UPDATE items SET v = 'c' WHERE id = 3").unwrap();
    let p = transfer(&c.st, opts("src", &my, &["items"], Mode::Recreate)).await;
    assert_all_done(&p);
    assert_eq!(
        c.q(DbKind::Mysql, &my, "SELECT CAST(id AS CHAR), v FROM items ORDER BY id").await,
        vec![s(&["1", "a"]), s(&["2", "b"]), s(&["3", "c"])]
    );
    assert_eq!(c.q(DbKind::Mysql, &my, &tables).await, vec![s(&["items"])]);

    // 临时表名已被占用:规划时就报错,那张表不会被删
    c.q(DbKind::Mysql, &my, "CREATE TABLE items__datum_new (id INT)").await;
    let plan = service::transfer_plan(&c.st, &opts("src", &my, &["items"], Mode::Recreate)).await.unwrap();
    assert!(plan.tables[0].error.as_deref().is_some_and(|e| e.contains("items__datum_new")), "{:?}", plan.tables[0].error);
    my_drop(&c, &my).await;
}
