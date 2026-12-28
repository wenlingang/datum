//! 保存连接配置后的会话:换了主机 / 库 / 文件就断开旧会话,新的连不上时语句也不会落到旧服务器;
//! 只改名称、环境这类的不动会话。PG / MySQL 需要本机数据库,默认忽略:
//!   DATUM_TEST_PG=端口 [DATUM_TEST_PG_PASSWORD=]  DATUM_TEST_MYSQL=端口 [DATUM_TEST_MYSQL_PASSWORD=]
//!   cargo test -p datum-core --test conn_edit -- --include-ignored

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::error::ErrorKind;
use datum_core::service;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn state() -> (std::path::PathBuf, Arc<AppState>) {
    let dir = std::env::temp_dir().join(format!("datum-connedit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    (dir.clone(), Arc::new(AppState::new(dir)))
}

fn conn(kind: DbKind, port: u16, user: &str, database: &str) -> Connection {
    Connection {
        id: "c".into(),
        name: "c".into(),
        kind,
        env: Env::Local,
        host: "127.0.0.1".into(),
        port,
        user: user.into(),
        database: database.into(),
        plaintext_password: None,
        file_path: None,
        ssl_mode: SslMode::Disable,
        mcp_access: Default::default(),
        ssh: None,
    }
}

/// 开着事务时改名:事务还在。再换成连不上的配置:旧会话断开,连接失败后语句报「未连接」。
async fn edit_flow(kind: DbKind, c: Connection, password: &str, broken: Connection) {
    let (dir, st) = state();
    let run = |sql: &'static str| {
        let st = st.clone();
        async move { service::query(&st, &kind, "c", sql, None).await }
    };
    commands::save_connection(&st, c.clone(), Some(password.into())).unwrap();
    service::connect(&st, &kind, "c").await.unwrap();
    run("CREATE TEMPORARY TABLE edit_probe (id INT)").await.unwrap();
    run("BEGIN").await.unwrap();
    run("INSERT INTO edit_probe VALUES (1)").await.unwrap();

    let renamed = Connection { name: "renamed".into(), ..c };
    commands::save_connection(&st, renamed.clone(), None).unwrap();
    // 重新输入同一个密码也不算改
    commands::save_connection(&st, renamed, Some(password.into())).unwrap();
    assert_eq!(run("SELECT count(*) FROM edit_probe").await.unwrap().rows[0][0].as_deref(), Some("1"));

    commands::save_connection(&st, broken, None).unwrap();
    assert!(!service::is_connected(&st, &kind, "c").await);
    assert!(service::connect(&st, &kind, "c").await.is_err());
    assert_eq!(run("SELECT 1").await.unwrap_err().kind, ErrorKind::Connection);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_edit() {
    let (dir, _) = state();
    let file = dir.join("a.db");
    drop(rusqlite::Connection::open(&file).unwrap());
    let c = Connection { file_path: Some(file.display().to_string()), ..conn(DbKind::Sqlite, 0, "", "") };
    let broken = Connection { file_path: Some(dir.join("none/b.db").display().to_string()), ..c.clone() };
    edit_flow(DbKind::Sqlite, c, "", broken).await;
    std::fs::remove_dir_all(dir).ok();
}

fn env(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn pg_edit() {
    let c = conn(DbKind::Pg, env("DATUM_TEST_PG").parse().unwrap(), "postgres", "postgres");
    let broken = Connection { port: 1, ..c.clone() };
    edit_flow(DbKind::Pg, c, &env("DATUM_TEST_PG_PASSWORD"), broken).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn mysql_edit() {
    let c = conn(DbKind::Mysql, env("DATUM_TEST_MYSQL").parse().unwrap(), "root", "mysql");
    let broken = Connection { port: 1, ..c.clone() };
    edit_flow(DbKind::Mysql, c, &env("DATUM_TEST_MYSQL_PASSWORD"), broken).await;
}

/// 假的 Redis:等 `delay` 后对每条命令回 `+OK`,PING 等也一样(够握手用)。
async fn slow_redis(delay: std::time::Duration) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let cmds = buf[..n].iter().filter(|b| **b == b'*').count();
                    if s.write_all("+OK\r\n".repeat(cmds).as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// 还在按旧配置建连时改了配置:旧的建好了也不采用,更不会顶掉新配置已经建好的会话。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_started_before_edit_is_discarded() {
    let (dir, st) = state();
    let ms = std::time::Duration::from_millis;
    let (old, new) = (slow_redis(ms(600)).await, slow_redis(ms(0)).await);
    commands::save_connection(&st, conn(DbKind::Redis, old, "", "0"), Some(String::new())).unwrap();
    let st2 = st.clone();
    let pending = tokio::spawn(async move { service::connect(&st2, &DbKind::Redis, "c").await });
    tokio::time::sleep(ms(150)).await;
    commands::save_connection(&st, conn(DbKind::Redis, 1, "", "0"), None).unwrap();
    assert!(pending.await.unwrap().is_err());
    assert_eq!(service::redis_exec(&st, "c", "GET k").await.unwrap_err().kind, ErrorKind::Connection);

    // 新配置先连上,旧的后到
    commands::save_connection(&st, conn(DbKind::Redis, old, "", "0"), None).unwrap();
    let st2 = st.clone();
    let pending = tokio::spawn(async move { service::connect(&st2, &DbKind::Redis, "c").await });
    tokio::time::sleep(ms(150)).await;
    commands::save_connection(&st, conn(DbKind::Redis, new, "", "0"), None).unwrap();
    service::connect(&st, &DbKind::Redis, "c").await.unwrap();
    assert!(pending.await.unwrap().is_err());
    service::redis_exec(&st, "c", "GET k").await.unwrap();

    // 删掉连接:会话随之断开
    commands::delete_connection(&st, "c".into()).unwrap();
    assert!(service::redis_exec(&st, "c", "GET k").await.is_err());
    std::fs::remove_dir_all(dir).ok();
}
