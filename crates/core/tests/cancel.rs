//! 停止正在执行的查询(编辑器的「停止」):服务器端真的中止语句,连接之后照常可用。
//! 需要本机数据库,默认忽略:
//!   DATUM_TEST_PG=端口      PG(用户 postgres、库 postgres)
//!   DATUM_TEST_MYSQL=端口   MySQL(用户 root、库 datum_test)
//!   DATUM_TEST_PASSWORD     两者的密码,默认空
//!   cargo test -p datum-core --test cancel -- --include-ignored

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::{exec, service};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn state() -> Arc<AppState> {
    let dir = std::env::temp_dir().join(format!("datum-cancel-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    Arc::new(AppState::new(dir))
}

async fn connect(st: &AppState, kind: DbKind, env: &str, user: &str, db: &str) -> String {
    let port: u16 = std::env::var(env).unwrap_or_else(|_| panic!("{env}=端口")).parse().unwrap();
    let id = format!("cancel-{}", uuid::Uuid::new_v4());
    let c = Connection {
        id: id.clone(),
        name: "cancel".into(),
        kind,
        env: Env::Local,
        host: "127.0.0.1".into(),
        port,
        user: user.into(),
        database: db.into(),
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

/// 起一条慢语句,稍后停止:应在 2 秒内返回(不等满 10 秒),之后连接照常可用。
async fn stops_slow_query(st: Arc<AppState>, kind: DbKind, id: String, slow: &'static str, read_only: bool) {
    let started = Instant::now();
    let running = {
        let (st, id) = (st.clone(), id.clone());
        tokio::spawn(async move {
            if read_only {
                service::query_read_only(&st, &kind, &id, slow, None).await
            } else {
                service::query(&st, &kind, &id, slow, None).await
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(service::cancel_query(&st, &kind, &id).await.unwrap(), "应发出了取消");
    let _ = tokio::time::timeout(Duration::from_secs(3), running).await.expect("停止后语句没有结束");
    assert!(started.elapsed() < Duration::from_secs(4), "语句没有被中止 {:?}", started.elapsed());
    let r = service::query(&st, &kind, &id, "SELECT 1", None).await.unwrap();
    assert_eq!(r.rows[0][0].as_deref(), Some("1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_stop() {
    let st = state();
    let id = connect(&st, DbKind::Pg, "DATUM_TEST_PG", "postgres", "postgres").await;
    stops_slow_query(st.clone(), DbKind::Pg, id.clone(), "SELECT pg_sleep(10)", false).await;
    // 免确认执行(只读会话)同样能停,停完会话恢复读写
    stops_slow_query(st.clone(), DbKind::Pg, id.clone(), "SELECT pg_sleep(10)", true).await;
    let r = service::query(&st, &DbKind::Pg, &id, "SHOW transaction_read_only", None).await.unwrap();
    assert_eq!(r.rows[0][0].as_deref(), Some("off"));
    // 空闲时停止:请求被服务器忽略,不影响下一条语句
    service::cancel_query(&st, &DbKind::Pg, &id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    service::query(&st, &DbKind::Pg, &id, "SELECT pg_sleep(0.3)", None).await.unwrap();
    // 停止时元数据(辅助会话)不受影响
    service::list_objects(&st, &DbKind::Pg, &id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn mysql_stop() {
    let st = state();
    let id = connect(&st, DbKind::Mysql, "DATUM_TEST_MYSQL", "root", "datum_test").await;
    // SLEEP 被 KILL QUERY 打断时返回 1 而不是报错;只看是否提前结束
    stops_slow_query(st.clone(), DbKind::Mysql, id.clone(), "SELECT SLEEP(10)", false).await;
    stops_slow_query(st.clone(), DbKind::Mysql, id.clone(), "SELECT SLEEP(10)", true).await;
    // 空闲时没有可停的语句
    assert!(!service::cancel_query(&st, &DbKind::Mysql, &id).await.unwrap());
    // 只读执行被停后,连接归还池前已恢复读写
    for _ in 0..5 {
        service::query(&st, &DbKind::Mysql, &id, "CREATE TABLE IF NOT EXISTS cancel_t (id INT)", None).await.unwrap();
    }
    service::query(&st, &DbKind::Mysql, &id, "DROP TABLE cancel_t", None).await.unwrap();
}

/// 起一次执行(带 id),返回它的结果。
fn run(st: &Arc<AppState>, kind: DbKind, id: &str, run: &'static str, sql: &str) -> tokio::task::JoinHandle<bool> {
    let (st, id, sql) = (st.clone(), id.to_string(), sql.to_string());
    tokio::spawn(async move { exec::scope(&st.runs, Some(run), service::query(&st, &kind, &id, &sql, None)).await.is_ok() })
}

/// 两个标签页共用一条连接:A 在跑慢语句、B 在排队。停 B 只取消 B(不等 A、之后也不执行),A 照常跑完;
/// 停 A 仍真的中止 A,并轮到后面排队的语句。
async fn stops_only_its_own_run(st: Arc<AppState>, kind: DbKind, id: String, slow_insert: &str, endless: &str) {
    let q = |sql: &'static str| {
        let (st, id) = (st.clone(), id.clone());
        async move { service::query(&st, &kind, &id, sql, None).await.unwrap() }
    };
    q("CREATE TABLE stop_t (who VARCHAR(10), x VARCHAR(10))").await;
    let a = run(&st, kind, &id, "a1", slow_insert);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let b = run(&st, kind, &id, "b1", "INSERT INTO stop_t VALUES ('b', '')");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = Instant::now();
    assert!(!service::stop_run(&st, &kind, &id, "b1").await.unwrap(), "B 没占着会话,不该发取消");
    assert!(!tokio::time::timeout(Duration::from_millis(500), b).await.expect("B 应立即结束").unwrap());
    assert!(t.elapsed() < Duration::from_secs(1), "停 B 等了 {:?}", t.elapsed());
    assert!(a.await.unwrap(), "停 B 不该中断 A");
    let who = q("SELECT who FROM stop_t").await.rows;
    assert_eq!(who, vec![vec![Some("a".to_string())]], "A 写入、B 没执行");
    // 同一次执行停止之后再来的语句(抓完快照接着的写语句)也不执行
    assert!(!run(&st, kind, &id, "b1", "INSERT INTO stop_t VALUES ('late', '')").await.unwrap());

    let a = run(&st, kind, &id, "a2", endless);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let c = run(&st, kind, &id, "c2", "INSERT INTO stop_t VALUES ('c', '')");
    assert!(service::stop_run(&st, &kind, &id, "a2").await.unwrap(), "A 正在跑,应发出取消");
    tokio::time::timeout(Duration::from_secs(3), a).await.expect("停 A 没有生效").unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(3), c).await.expect("后面排队的语句没有执行").unwrap());
    assert_eq!(q("SELECT COUNT(*) FROM stop_t").await.rows[0][0].as_deref(), Some("2"));
    q("DROP TABLE stop_t").await;
}

/// 自建一个库,跑完删掉。
async fn with_db<F: std::future::Future<Output = ()>>(kind: DbKind, env: &str, user: &str, f: impl FnOnce(Arc<AppState>, String) -> F) {
    let st = state();
    let name = format!("datum_stop_{}", uuid::Uuid::new_v4().simple());
    let admin = connect(&st, kind, env, user, if kind == DbKind::Pg { "postgres" } else { "mysql" }).await;
    service::query(&st, &kind, &admin, &format!("CREATE DATABASE {name}"), None).await.unwrap();
    let id = connect(&st, kind, env, user, &name).await;
    f(st.clone(), id.clone()).await;
    service::disconnect(&st, &kind, &id).await;
    service::query(&st, &kind, &admin, &format!("DROP DATABASE {name}"), None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_stop_only_its_own_run() {
    with_db(DbKind::Pg, "DATUM_TEST_PG", "postgres", |st, id| async move {
        stops_only_its_own_run(st, DbKind::Pg, id, "INSERT INTO stop_t SELECT 'a', left(pg_sleep(2)::text, 0)", "SELECT pg_sleep(20)").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn mysql_stop_only_its_own_run() {
    with_db(DbKind::Mysql, "DATUM_TEST_MYSQL", "root", |st, id| async move {
        stops_only_its_own_run(st, DbKind::Mysql, id, "INSERT INTO stop_t SELECT 'a', SLEEP(2)", "SELECT SLEEP(20)").await;
    })
    .await;
}

/// PG 导出期间:停止立即生效,表结构也不用等导出结束。导出看不到用户事务里没提交的改动。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_export_does_not_block_stop_or_metadata() {
    with_db(DbKind::Pg, "DATUM_TEST_PG", "postgres", |st, id| async move {
        let kind = DbKind::Pg;
        let q = |sql: &'static str| {
            let (st, id) = (st.clone(), id.clone());
            async move { service::query(&st, &kind, &id, sql, None).await }
        };
        q("CREATE TABLE big AS SELECT i AS id, repeat('x', 200) AS pad FROM generate_series(1, 300000) i").await.unwrap();
        q("BEGIN").await.unwrap();
        q("INSERT INTO big VALUES (0, 'uncommitted')").await.unwrap();
        let path = std::env::temp_dir().join(format!("datum-stop-{}.csv", uuid::Uuid::new_v4()));
        let export = {
            let (st, id, path) = (st.clone(), id.clone(), path.clone());
            tokio::spawn(async move { service::export_table_to_file(&st, &kind, &id, "big", datum_core::export::Format::Csv, &path).await.unwrap() })
        };
        let slow = run(&st, kind, &id, "x", "SELECT pg_sleep(20)");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let t = Instant::now();
        assert!(service::stop_run(&st, &kind, &id, "x").await.unwrap());
        assert!(!slow.await.unwrap());
        service::table_detail(&st, &kind, &id, "big").await.unwrap();
        assert!(!export.is_finished(), "导出太快,这次没测到「导出期间」({:?})", t.elapsed());
        assert_eq!(export.await.unwrap(), 300_000);
        q("ROLLBACK").await.unwrap();
        std::fs::remove_file(path).ok();
    })
    .await;
}

/// 只读执行进行中密集地停止:不管取消到得多晚,会话都要恢复可写,用户开着的事务不受影响。
async fn stop_never_hits_restore(st: Arc<AppState>, kind: DbKind, id: String, short: &'static str) {
    let q = |sql: &'static str| {
        let (st, id) = (st.clone(), id.clone());
        async move { service::query(&st, &kind, &id, sql, None).await.unwrap_or_else(|e| panic!("{sql}: {}", e.display())) }
    };
    q("CREATE TABLE ro_t (v INT)").await;
    for in_txn in [false, true] {
        if in_txn {
            q("BEGIN").await;
            q("INSERT INTO ro_t VALUES (100)").await;
        }
        for i in 0..40u64 {
            let name = format!("ro-{in_txn}-{i}");
            let task = {
                let (st, id, name) = (st.clone(), id.clone(), name.clone());
                tokio::spawn(async move {
                    let _ = exec::scope(&st.runs, Some(&name), service::query_read_only_timeout(&st, &kind, &id, short, 10, 5000)).await;
                })
            };
            // 每轮错开起点,多个停止连发,覆盖切只读、执行、恢复各阶段
            tokio::time::sleep(Duration::from_millis(i % 20)).await;
            let stops = (0..8).map(|_| service::stop_run(&st, &kind, &id, &name));
            for r in futures_util::future::join_all(stops).await {
                r.unwrap();
            }
            task.await.unwrap();
            if !in_txn {
                q("INSERT INTO ro_t VALUES (1)").await;
            }
        }
        if in_txn {
            q("INSERT INTO ro_t VALUES (100)").await;
            q("COMMIT").await;
        }
    }
    assert_eq!(q("SELECT COUNT(*) FROM ro_t WHERE v = 100").await.rows[0][0].as_deref(), Some("2"));
    assert_eq!(q("SELECT COUNT(*) FROM ro_t WHERE v = 1").await.rows[0][0].as_deref(), Some("40"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_stop_never_hits_restore() {
    with_db(DbKind::Pg, "DATUM_TEST_PG", "postgres", |st, id| stop_never_hits_restore(st, DbKind::Pg, id, "SELECT pg_sleep(0.01)")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn mysql_stop_never_hits_restore() {
    with_db(DbKind::Mysql, "DATUM_TEST_MYSQL", "root", |st, id| stop_never_hits_restore(st, DbKind::Mysql, id, "SELECT SLEEP(0.01)")).await;
}

/// 改表结构的评估排在别的语句后面时也能停。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn mysql_queued_alter_assess_can_be_stopped() {
    with_db(DbKind::Mysql, "DATUM_TEST_MYSQL", "root", |st, id| async move {
        let kind = DbKind::Mysql;
        service::query(&st, &kind, &id, "CREATE TABLE al (id INT)", None).await.unwrap();
        let a = run(&st, kind, &id, "a", "SELECT SLEEP(3)");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let b = {
            let (st, id) = (st.clone(), id.clone());
            tokio::spawn(async move {
                exec::scope(&st.runs, Some("b"), service::alter_assess(&st, &kind, &id, "ALTER TABLE al ADD COLUMN x INT")).await.is_ok()
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!service::stop_run(&st, &kind, &id, "b").await.unwrap());
        assert!(!tokio::time::timeout(Duration::from_millis(500), b).await.expect("评估没有停下").unwrap());
        assert!(!a.is_finished() && a.await.unwrap(), "不该中断 A");
    })
    .await;
}

/// 整库导出的各张表共用一条会话。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn pg_database_export_reuses_one_session() {
    with_db(DbKind::Pg, "DATUM_TEST_PG", "postgres", |st, id| async move {
        for v in ["v1", "v2", "v3"] {
            service::query(&st, &DbKind::Pg, &id, &format!("CREATE VIEW {v} AS SELECT 'pid=' || pg_backend_pid() || ';' AS pid"), None).await.unwrap();
        }
        let path = std::env::temp_dir().join(format!("datum-stop-{}.sql", uuid::Uuid::new_v4()));
        let tables = ["v1", "missing", "v2", "v3"].map(String::from);
        service::export_database_to_file(&st, &DbKind::Pg, &id, &tables, &path).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let pids: Vec<&str> = text.split("pid=").skip(1).map(|x| x.split(';').next().unwrap()).collect();
        assert_eq!(pids.len(), 3, "{text}");
        assert!(pids.iter().all(|p| *p == pids[0]), "{pids:?}");
        std::fs::remove_file(path).ok();
    })
    .await;
}
