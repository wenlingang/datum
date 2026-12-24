//! 表结构对比在真实库上:生成的脚本在目标库执行后,再对比只剩被注释掉的删除项。
//! SQLite 默认就跑;PG / MySQL 需要本机数据库,默认忽略:
//!   DATUM_DIAG_PG=端口  DATUM_DIAG_MYSQL=端口(同 tests/diag.rs 的容器)
//!   cargo test -p datum-core --test schema_diff -- --include-ignored --test-threads=1

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::{schema_diff, service};

fn state() -> AppState {
    let dir = std::env::temp_dir().join(format!("datum-sdiff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    AppState::new(dir)
}

async fn connect(st: &AppState, kind: DbKind, port: u16, user: &str, db: &str, file: Option<String>) -> String {
    let id = format!("sd-{kind:?}-{}", uuid::Uuid::new_v4());
    let c = Connection {
        id: id.clone(),
        name: "sd".into(),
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
    };
    commands::save_connection(st, c, Some(String::new())).unwrap();
    service::connect(st, &kind, &id).await.unwrap();
    id
}

async fn exec(st: &AppState, kind: DbKind, id: &str, sql: &str) {
    service::query(st, &kind, id, sql, None).await.unwrap_or_else(|e| panic!("{sql}: {}", e.display()));
}

/// 执行脚本里没被注释的语句(按分号切,跳过注释行)。
async fn apply(st: &AppState, kind: DbKind, id: &str, script: &str) {
    let body: String = script.lines().filter(|l| !l.trim_start().starts_with("--")).collect::<Vec<_>>().join("\n");
    for stmt in body.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        exec(st, kind, id, stmt).await;
    }
}

async fn roundtrip(st: &AppState, kind: DbKind, src: &str, dst: &str) {
    // 源库:orders 多一列、一个索引、状态列更长且 NOT NULL;多一张 refunds 表
    exec(st, kind, src, "CREATE TABLE orders (id INT PRIMARY KEY, status VARCHAR(20) NOT NULL DEFAULT 'new', note TEXT)").await;
    exec(st, kind, src, "CREATE INDEX orders_status_idx ON orders (status)").await;
    exec(st, kind, src, "CREATE TABLE refunds (id INT PRIMARY KEY, order_id INT REFERENCES orders (id) ON DELETE CASCADE)").await;
    // 两边都有的 items:源库多一个外键;源库多一个视图、目标库多一个视图
    exec(st, kind, src, "CREATE TABLE items (id INT PRIMARY KEY, order_id INT, FOREIGN KEY (order_id) REFERENCES orders (id))").await;
    exec(st, kind, src, "CREATE VIEW v_orders AS SELECT id, status FROM orders").await;
    // 目标库:旧结构,多一张 legacy 表、多一列 old_flag
    exec(st, kind, dst, "CREATE TABLE orders (id INT PRIMARY KEY, status VARCHAR(10), old_flag INT)").await;
    exec(st, kind, dst, "CREATE TABLE legacy (id INT PRIMARY KEY)").await;
    exec(st, kind, dst, "CREATE TABLE items (id INT PRIMARY KEY, order_id INT)").await;
    exec(st, kind, dst, "CREATE VIEW v_legacy AS SELECT id FROM legacy").await;
    exec(st, kind, dst, "INSERT INTO orders (id, status, old_flag) VALUES (1, 'paid', 7)").await;
    // 注释(SQLite 没有)
    match kind {
        DbKind::Pg => {
            exec(st, kind, src, "COMMENT ON TABLE orders IS '订单'").await;
            exec(st, kind, src, "COMMENT ON COLUMN orders.status IS '状态'").await;
        }
        DbKind::Mysql => {
            exec(st, kind, src, "ALTER TABLE orders COMMENT = '订单'").await;
            exec(st, kind, src, "ALTER TABLE orders MODIFY COLUMN status VARCHAR(20) NOT NULL DEFAULT 'new' COMMENT '状态'").await;
        }
        _ => {}
    }

    let r = schema_diff::compare(st, &kind, src, dst).await.unwrap();
    let names: Vec<(&str, &str, &str)> = r.tables.iter().map(|t| (t.kind, t.name.as_str(), t.status)).collect();
    assert!(names.contains(&("table", "refunds", "added")), "{names:?}");
    assert!(names.contains(&("table", "legacy", "removed")));
    assert!(names.contains(&("table", "orders", "changed")));
    assert!(names.contains(&("table", "items", "changed")), "{names:?}");
    assert!(names.contains(&("view", "v_orders", "added")), "{names:?}");
    assert!(names.contains(&("view", "v_legacy", "removed")), "{names:?}");
    assert!(!names.iter().any(|(k, n, _)| *k == "table" && n.starts_with("v_")), "视图不当表比较:{names:?}");
    if kind != DbKind::Sqlite {
        let orders = r.tables.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders.changes.iter().any(|c| c.contains("订单")), "{:?}", orders.changes);
        assert!(orders.changes.iter().any(|c| c.contains("状态")), "{:?}", orders.changes);
    }
    eprintln!("{kind:?} script:\n{}", r.sql);
    if kind == DbKind::Sqlite {
        // SQLite 改不了列定义、加不了外键:改为生成重建表脚本(12 步流程),不再只写注释
        assert!(r.sql.contains("PRAGMA foreign_keys = OFF;"), "{}", r.sql);
        assert!(r.sql.contains("CREATE TABLE \"_datum_new_orders\""), "{}", r.sql);
        assert!(r.sql.contains("CREATE TABLE \"_datum_new_items\""), "{}", r.sql);
        assert!(r.sql.contains("PRAGMA foreign_key_check(\"orders\");"), "{}", r.sql);
    }
    apply(st, kind, dst, &r.sql).await;

    // 再对比:只剩目标库独有的(删除语句是注释,没执行)
    let again = schema_diff::compare(st, &kind, src, dst).await.unwrap();
    let left: Vec<(&str, &str)> = again.tables.iter().map(|t| (t.name.as_str(), t.status)).collect();
    assert!(left.contains(&("legacy", "removed")));
    // 视图已建;目标库独有的视图只给了注释掉的 DROP
    assert!(!left.contains(&("v_orders", "added")), "{left:?}");
    assert!(left.contains(&("v_legacy", "removed")));
    // 外键已补上(SQLite 经重建表补上)
    assert!(!left.contains(&("items", "changed")), "{left:?}");
    // 列定义已一致,只应剩下目标库独有的列(SQLite 重建时也保留了它)
    let o = again.tables.iter().find(|t| t.name == "orders").expect("orders 仍有目标库独有的列");
    assert_eq!(o.changes.len(), 1, "{:?}", o.changes);
    assert!(o.changes[0].contains("old_flag"));
    assert!(!left.iter().any(|(n, _)| *n == "refunds"), "新表已建好");
    // 目标库原有的数据还在(SQLite 重建表复制了数据)
    let rows = service::query(st, &kind, dst, "SELECT id, status, old_flag FROM orders", None).await.unwrap().rows;
    assert_eq!(rows, vec![vec![Some("1".to_string()), Some("paid".to_string()), Some("7".to_string())]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_roundtrip() {
    let st = state();
    let a = st.config_dir.join("a.db");
    let b = st.config_dir.join("b.db");
    rusqlite::Connection::open(&a).unwrap();
    rusqlite::Connection::open(&b).unwrap();
    let src = connect(&st, DbKind::Sqlite, 0, "", "", Some(a.display().to_string())).await;
    let dst = connect(&st, DbKind::Sqlite, 0, "", "", Some(b.display().to_string())).await;
    roundtrip(&st, DbKind::Sqlite, &src, &dst).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_roundtrip() {
    let Some(port) = std::env::var("DATUM_DIAG_PG").ok().and_then(|p| p.parse().ok()) else { return };
    let st = state();
    let boot = connect(&st, DbKind::Pg, port, "postgres", "postgres", None).await;
    for db in ["sd_src", "sd_dst"] {
        exec(&st, DbKind::Pg, &boot, &format!("DROP DATABASE IF EXISTS {db}")).await;
        exec(&st, DbKind::Pg, &boot, &format!("CREATE DATABASE {db}")).await;
    }
    let src = connect(&st, DbKind::Pg, port, "postgres", "sd_src", None).await;
    let dst = connect(&st, DbKind::Pg, port, "postgres", "sd_dst", None).await;
    roundtrip(&st, DbKind::Pg, &src, &dst).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_roundtrip() {
    let Some(port) = std::env::var("DATUM_DIAG_MYSQL").ok().and_then(|p| p.parse().ok()) else { return };
    let st = state();
    let boot = connect(&st, DbKind::Mysql, port, "root", "", None).await;
    for db in ["sd_src", "sd_dst"] {
        exec(&st, DbKind::Mysql, &boot, &format!("DROP DATABASE IF EXISTS {db}")).await;
        exec(&st, DbKind::Mysql, &boot, &format!("CREATE DATABASE {db}")).await;
    }
    let src = connect(&st, DbKind::Mysql, port, "root", "sd_src", None).await;
    let dst = connect(&st, DbKind::Mysql, port, "root", "sd_dst", None).await;
    roundtrip(&st, DbKind::Mysql, &src, &dst).await;
}

/// 连接角色的 search_path 上有非 public 的 schema(默认 "$user", public,同名 schema 存在时排在前面):
/// 列表、表详情、补全、结构对比都按 search_path 可见性取表,和不带 schema 的 SQL 指向同一张表。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_roundtrip_in_user_schema() {
    let Some(port) = std::env::var("DATUM_DIAG_PG").ok().and_then(|p| p.parse().ok()) else { return };
    let st = state();
    let boot = connect(&st, DbKind::Pg, port, "postgres", "postgres", None).await;
    for db in ["sd_us_src", "sd_us_dst"] {
        exec(&st, DbKind::Pg, &boot, &format!("DROP DATABASE IF EXISTS {db}")).await;
    }
    exec(&st, DbKind::Pg, &boot, "DROP ROLE IF EXISTS sd_app").await;
    exec(&st, DbKind::Pg, &boot, "CREATE ROLE sd_app LOGIN").await;
    for db in ["sd_us_src", "sd_us_dst"] {
        exec(&st, DbKind::Pg, &boot, &format!("CREATE DATABASE {db} OWNER sd_app")).await;
        let admin = connect(&st, DbKind::Pg, port, "postgres", db, None).await;
        exec(&st, DbKind::Pg, &admin, "CREATE SCHEMA sd_app AUTHORIZATION sd_app").await;
        // public 里的同名表被 sd_app 遮住,不该被表详情读到;只在 public 的表仍然可见
        exec(&st, DbKind::Pg, &admin, "CREATE TABLE public.orders (wrong_col INT)").await;
        exec(&st, DbKind::Pg, &admin, "CREATE TABLE public.only_public (id INT)").await;
        exec(&st, DbKind::Pg, &admin, "GRANT ALL ON public.only_public TO sd_app").await;
    }
    let src = connect(&st, DbKind::Pg, port, "sd_app", "sd_us_src", None).await;
    let dst = connect(&st, DbKind::Pg, port, "sd_app", "sd_us_dst", None).await;
    roundtrip(&st, DbKind::Pg, &src, &dst).await;

    let tables = datum_core::pg::commands::pg_list_objects(&st, src.clone()).await.unwrap();
    assert!(tables.contains(&"orders".to_string()), "{tables:?}");
    assert!(tables.contains(&"only_public".to_string()), "{tables:?}");
    assert_eq!(tables.iter().filter(|t| *t == "orders").count(), 1, "{tables:?}");
    let d = service::table_detail(&st, &DbKind::Pg, &src, "orders").await.unwrap();
    let cols: Vec<&str> = d.columns.iter().map(|c| c.name.as_str()).collect();
    assert!(cols.contains(&"status") && !cols.contains(&"wrong_col"), "{cols:?}");
    let comp = service::completion_schema(&st, &DbKind::Pg, &src).await.unwrap();
    assert!(comp.columns.contains_key("refunds") && comp.columns.contains_key("only_public"));
    assert!(!comp.columns["orders"].iter().any(|c| c.name == "wrong_col"), "{:?}", comp.columns["orders"]);
    assert!(comp.foreign_keys.iter().any(|f| f.table == "refunds"), "{:?}", comp.foreign_keys);
}

/// CHECK 约束、序列、函数与存储过程:源库与目标库各有不同,执行脚本后再对比只剩注释掉的删除项与需手动执行的定义。
async fn programs_roundtrip(st: &AppState, kind: DbKind, src: &str, dst: &str) {
    // 两边都有 accounts;源库多一条 CHECK,目标库独有另一条(约束名相同、表达式不同)
    // 带引号字面量的 CHECK(MySQL 的 information_schema 里多转义一层)、CASE 表达式(PG 美化输出会换行)
    exec(st, kind, src, "CREATE TABLE accounts (id INT PRIMARY KEY, balance INT, tier TEXT, \
        CONSTRAINT balance_ok CHECK (balance >= 0), CONSTRAINT tier_ok CHECK (tier IN ('a', 'it''s', 'b\\\\c')), \
        CONSTRAINT tier_case CHECK (CASE WHEN tier = 'a' THEN 1 ELSE 0 END + balance >= 0))").await;
    exec(st, kind, dst, "CREATE TABLE accounts (id INT PRIMARY KEY, balance INT, tier TEXT, CONSTRAINT balance_ok CHECK (balance > -100))").await;
    // 只在源库的新表带 CHECK(PG 的建表语句是合成的,要另外补上)
    exec(st, kind, src, "CREATE TABLE fees (id INT PRIMARY KEY, rate INT CHECK (rate BETWEEN 0 AND 100))").await;
    match kind {
        DbKind::Pg => {
            exec(st, kind, src, "CREATE SEQUENCE invoice_no START 1000 INCREMENT 2").await;
            exec(st, kind, src, "CREATE SEQUENCE shared_seq MAXVALUE 500").await;
            exec(st, kind, dst, "CREATE SEQUENCE shared_seq MAXVALUE 900").await;
            exec(st, kind, dst, "CREATE SEQUENCE old_seq").await;
            // serial 自带的序列不单独比较
            exec(st, kind, src, "CREATE TABLE logs (id SERIAL PRIMARY KEY)").await;
            exec(st, kind, src, "CREATE FUNCTION add_one(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT x + 1 $$").await;
            exec(st, kind, dst, "CREATE FUNCTION add_one(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT x + 2 $$").await;
            exec(st, kind, src, "CREATE FUNCTION add_one(x bigint) RETURNS bigint LANGUAGE sql AS $$ SELECT x + 1 $$").await;
            exec(st, kind, src, "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.balance := 0; RETURN NEW; END $$").await;
            exec(st, kind, dst, "CREATE PROCEDURE old_proc() LANGUAGE sql AS $$ SELECT 1 $$").await;
            exec(st, kind, src, "CREATE FUNCTION elevated() RETURNS integer LANGUAGE sql SECURITY DEFINER AS $$ SELECT 1 $$").await;
        }
        DbKind::Mysql => {
            exec(st, kind, src, "CREATE FUNCTION add_one(x INT) RETURNS INT DETERMINISTIC RETURN x + 1").await;
            exec(st, kind, dst, "CREATE FUNCTION add_one(x INT) RETURNS INT DETERMINISTIC RETURN x + 2").await;
            exec(st, kind, src, "CREATE PROCEDURE touch() BEGIN SELECT 1; SELECT 2; END").await;
            exec(st, kind, dst, "CREATE PROCEDURE old_proc() SELECT 1").await;
        }
        _ => unreachable!(),
    }

    let r = schema_diff::compare(st, &kind, src, dst).await.unwrap();
    eprintln!("{kind:?} programs script:\n{}", r.sql);
    let names: Vec<(&str, &str, &str)> = r.tables.iter().map(|t| (t.kind, t.name.as_str(), t.status)).collect();
    let accounts = r.tables.iter().find(|t| t.name == "accounts").expect("accounts 有 CHECK 差异");
    assert_eq!(accounts.changes.len(), 4, "{:?}", accounts.changes);
    assert!(r.sql.contains("-- ALTER TABLE"), "目标库独有的 CHECK 只给注释掉的删除:{}", r.sql);
    assert!(!r.sql.contains("ADD CONSTRAINT `balance_ok`") && !r.sql.contains("ADD CONSTRAINT \"balance_ok\""), "重名时不带名字加");
    match kind {
        DbKind::Pg => {
            assert!(names.contains(&("sequence", "invoice_no", "added")), "{names:?}");
            assert!(names.contains(&("sequence", "shared_seq", "changed")), "{names:?}");
            assert!(names.contains(&("sequence", "old_seq", "removed")), "{names:?}");
            assert!(!names.iter().any(|(k, n, _)| *k == "sequence" && n.starts_with("logs")), "{names:?}");
            assert!(names.contains(&("routine", "add_one(integer)", "changed")), "{names:?}");
            assert!(names.contains(&("routine", "add_one(bigint)", "added")), "{names:?}");
            assert!(names.contains(&("routine", "touch()", "added")), "{names:?}");
            assert!(names.contains(&("routine", "old_proc()", "removed")), "{names:?}");
            // 序列排在表之前
            let seq_at = r.sql.find("CREATE SEQUENCE").unwrap();
            assert!(seq_at < r.sql.find("CREATE TABLE").unwrap(), "{}", r.sql);
        }
        _ => {
            assert!(names.contains(&("routine", "add_one", "changed")), "{names:?}");
            assert!(names.contains(&("routine", "touch", "added")), "{names:?}");
            assert!(names.contains(&("routine", "old_proc", "removed")), "{names:?}");
            assert!(!r.sql.contains("DEFINER="), "{}", r.sql);
        }
    }
    apply(st, kind, dst, &r.sql).await;

    let again = schema_diff::compare(st, &kind, src, dst).await.unwrap();
    let left: Vec<(&str, &str, &str)> = again.tables.iter().map(|t| (t.kind, t.name.as_str(), t.status)).collect();
    eprintln!("{kind:?} left: {left:?}");
    assert!(!left.iter().any(|(_, n, _)| *n == "fees"), "新表连同 CHECK 已建好:{left:?}");
    let accounts = again.tables.iter().find(|t| t.name == "accounts").expect("目标库独有的 CHECK 还在");
    assert_eq!(accounts.changes.len(), 1, "{:?}", accounts.changes);
    match kind {
        DbKind::Pg => {
            assert!(!left.iter().any(|(k, _, s)| *k == "sequence" && *s != "removed"), "{left:?}");
            assert!(left.contains(&("sequence", "old_seq", "removed")));
            // 单条语句的函数已执行;plpgsql 的函数体有分号,要手动执行
            assert!(!left.iter().any(|(_, n, _)| n.starts_with("add_one")), "{left:?}");
            assert!(left.contains(&("routine", "touch()", "added")), "{left:?}");
            assert!(left.contains(&("routine", "old_proc()", "removed")), "{left:?}");
            // SECURITY DEFINER 函数只给注释掉的定义
            assert!(left.contains(&("routine", "elevated()", "added")), "{left:?}");
        }
        _ => {
            assert!(!left.iter().any(|(_, n, _)| *n == "add_one"), "{left:?}");
            assert!(left.contains(&("routine", "touch", "added")), "{left:?}");
            assert!(left.contains(&("routine", "old_proc", "removed")), "{left:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_programs() {
    let Some(port) = std::env::var("DATUM_DIAG_PG").ok().and_then(|p| p.parse().ok()) else { return };
    let st = state();
    let boot = connect(&st, DbKind::Pg, port, "postgres", "postgres", None).await;
    for db in ["sd_pr_src", "sd_pr_dst"] {
        exec(&st, DbKind::Pg, &boot, &format!("DROP DATABASE IF EXISTS {db}")).await;
        exec(&st, DbKind::Pg, &boot, &format!("CREATE DATABASE {db}")).await;
    }
    let src = connect(&st, DbKind::Pg, port, "postgres", "sd_pr_src", None).await;
    let dst = connect(&st, DbKind::Pg, port, "postgres", "sd_pr_dst", None).await;
    programs_roundtrip(&st, DbKind::Pg, &src, &dst).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_programs() {
    let Some(port) = std::env::var("DATUM_DIAG_MYSQL").ok().and_then(|p| p.parse().ok()) else { return };
    let st = state();
    let boot = connect(&st, DbKind::Mysql, port, "root", "", None).await;
    for db in ["sd_pr_src", "sd_pr_dst"] {
        exec(&st, DbKind::Mysql, &boot, &format!("DROP DATABASE IF EXISTS {db}")).await;
        exec(&st, DbKind::Mysql, &boot, &format!("CREATE DATABASE {db}")).await;
    }
    let src = connect(&st, DbKind::Mysql, port, "root", "sd_pr_src", None).await;
    let dst = connect(&st, DbKind::Mysql, port, "root", "sd_pr_dst", None).await;
    programs_roundtrip(&st, DbKind::Mysql, &src, &dst).await;
}
