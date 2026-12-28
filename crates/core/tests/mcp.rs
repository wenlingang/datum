//! MCP 服务端到端:真实起 HTTP 服务,按 MCP 客户端的方式握手、列工具、查询、写入。
//! 用 SQLite 和隔离的配置目录,CI 可以跑:cargo test -p datum-core --test mcp
//! PG / MySQL 需要本机数据库(无密码,127.0.0.1),默认忽略:
//!   DATUM_TEST_PG_DB=<库名> [DATUM_TEST_PG_PORT=5432] DATUM_TEST_MYSQL_DB=<库名> [DATUM_TEST_MYSQL_PORT=3306] \
//!   cargo test -p datum-core --test mcp -- --ignored

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, McpAccess, SslMode};
use datum_core::core::journal::JournalFilter;
use datum_core::mcp::{ConfirmFuture, Confirmer, Server, WriteRequest};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

const TOKEN: &str = "test-token-0123456789";

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("datum-mcp-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sqlite(dir: &std::path::Path, name: &str, env: Env, access: McpAccess) -> Connection {
    let file = dir.join(format!("{name}.db"));
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("CREATE TABLE beans (id INTEGER PRIMARY KEY, name TEXT, stock INTEGER); INSERT INTO beans VALUES (1,'yirgacheffe',10),(2,'huila',5);")
        .unwrap();
    Connection {
        id: format!("mcp-{name}"),
        name: name.into(),
        kind: DbKind::Sqlite,
        env,
        host: String::new(),
        port: 0,
        user: String::new(),
        database: name.into(),
        plaintext_password: None,
        file_path: Some(file.to_string_lossy().into()),
        ssl_mode: SslMode::Disable,
        ssh: None,
        mcp_access: access,
    }
}

/// 记下收到的确认请求,按预设回答。
struct Scripted {
    answer: bool,
    seen: Mutex<Vec<WriteRequest>>,
}

impl Confirmer for Scripted {
    fn confirm(&self, req: WriteRequest) -> ConfirmFuture {
        self.seen.lock().unwrap().push(req);
        let a = self.answer;
        Box::pin(async move { a })
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// 发一个 HTTP 请求,返回 (状态码, 响应头原文, 响应体)。
fn http(port: u16, method: &str, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head.to_string(), body.to_string())
}

struct Client {
    port: u16,
    session: String,
    next: u64,
}

impl Client {
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let auth = format!("Bearer {TOKEN}");
        let body = json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params }).to_string();
        let (status, _, body) = http(
            self.port,
            "POST",
            &[("Authorization", &auth), ("Content-Type", "application/json"), ("Mcp-Session-Id", &self.session)],
            &body,
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    fn call(&mut self, tool: &str, args: Value) -> (bool, String) {
        let r = self.rpc("tools/call", json!({ "name": tool, "arguments": args }));
        let res = &r["result"];
        (res["isError"].as_bool().unwrap(), res["content"][0]["text"].as_str().unwrap().to_string())
    }
}

fn start(rt: &tokio::runtime::Runtime, st: &Arc<AppState>, port: u16, confirmer: Arc<Scripted>) {
    let server = Server::new(st.clone(), TOKEN.into(), port, confirmer);
    let listener = rt.block_on(server.bind()).unwrap();
    rt.spawn(server.serve(listener));
}

/// 握手并返回客户端(给 PG / MySQL 用例;HTTP 细节在 SQLite 用例里逐项断言)。
fn handshake(port: u16) -> Client {
    let auth = format!("Bearer {TOKEN}");
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "cursor", "version": "1" } } })
    .to_string();
    let (status, head, body) = http(port, "POST", &[("Authorization", &auth)], &init);
    assert_eq!(status, 200, "{body}");
    let session = head.lines().find_map(|l| l.strip_prefix("Mcp-Session-Id: ")).expect("session header").to_string();
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
    assert_eq!(http(port, "POST", &[("Authorization", &auth), ("Mcp-Session-Id", &session)], &note).0, 202);
    Client { port, session, next: 10 }
}

fn server_conn(kind: DbKind, port: u16, user: &str, db: &str, name: &str, env: Env, access: McpAccess) -> Connection {
    Connection {
        id: format!("mcp-{kind:?}-{name}"),
        name: name.into(),
        kind,
        env,
        host: "127.0.0.1".into(),
        port,
        user: user.into(),
        database: db.into(),
        plaintext_password: None,
        file_path: None,
        ssl_mode: SslMode::Disable,
        ssh: None,
        mcp_access: access,
    }
}

/// 同一个库配三条连接:本地免确认(建表、写入)、只读、生产(确认后执行)。
fn server_db_flow(kind: DbKind, port: u16, user: &str, db: &str) {
    let dir = temp_dir();
    let st = Arc::new(AppState::new(dir.clone()));
    let dev = server_conn(kind, port, user, db, "dev", Env::Local, McpAccess::AutoWrite);
    let ro = server_conn(kind, port, user, db, "ro", Env::Staging, McpAccess::ReadOnly);
    let prod = server_conn(kind, port, user, db, "prod", Env::Prod, McpAccess::AutoWrite);
    let prod_id = prod.id.clone();
    for c in [dev, ro, prod] {
        commands::save_connection(&st, c, Some(String::new())).unwrap();
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let port = free_port();
    let confirmer = Arc::new(Scripted { answer: true, seen: Mutex::default() });
    start(&rt, &st, port, confirmer.clone());
    let mut c = handshake(port);

    for sql in [
        "DROP TABLE IF EXISTS mcp_beans",
        "CREATE TABLE mcp_beans (id INT PRIMARY KEY, name VARCHAR(40), stock INT)",
        "INSERT INTO mcp_beans VALUES (1,'yirgacheffe',10),(2,'huila',5)",
    ] {
        let (err, text) = c.call("execute_sql", json!({ "connection": "dev", "sql": sql }));
        assert!(!err, "{sql}: {text}");
    }
    assert!(confirmer.seen.lock().unwrap().is_empty());

    let (err, text) = c.call("list_tables", json!({ "connection": "ro" }));
    assert!(!err && text.contains("mcp_beans"), "{text}");
    let (err, text) = c.call("describe_table", json!({ "connection": "ro", "table": "mcp_beans" }));
    assert!(!err && text.contains("stock"), "{text}");
    let (err, text) = c.call("run_query", json!({ "connection": "ro", "sql": "SELECT name FROM mcp_beans ORDER BY id" }));
    assert!(!err && text.contains("yirgacheffe"), "{text}");

    // 带引号标识符(PG 双引号 / MySQL 反引号)的 SELECT 照常可查;BEGIN / SET 拒收
    let quoted = if kind == DbKind::Pg { "SELECT \"name\" FROM \"mcp_beans\" WHERE id = 1" } else { "SELECT `name` FROM `mcp_beans` WHERE id = 1" };
    let (err, text) = c.call("run_query", json!({ "connection": "ro", "sql": quoted }));
    assert!(!err && text.contains("yirgacheffe"), "{text}");
    for sql in ["BEGIN", "SET autocommit = 0", "START TRANSACTION"] {
        let (err, text) = c.call("execute_sql", json!({ "connection": "dev", "sql": sql }));
        assert!(err && text.contains("transaction control"), "{sql}: {text}");
    }

    // 只读:run_query 在数据库只读会话里被拒,execute_sql 直接拒绝
    let (err, text) = c.call("run_query", json!({ "connection": "ro", "sql": "DELETE FROM mcp_beans" }));
    assert!(err, "{text}");
    let (err, text) = c.call("execute_sql", json!({ "connection": "ro", "sql": "DELETE FROM mcp_beans" }));
    assert!(err && text.contains("read-only"), "{text}");

    // 生产:弹确认,同意后执行并记日志
    let (err, text) = c.call("execute_sql", json!({ "connection": "prod", "sql": "UPDATE mcp_beans SET stock = 0 WHERE id = 2" }));
    assert!(!err && text.contains("1 rows affected"), "{text}");
    let seen = confirmer.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].client, "cursor");
    assert_eq!(seen[0].affected, Some(1));
    let log = commands::journal_list(&st, &prod_id, &JournalFilter::default());
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].source, "mcp");
    // 执行后的行在辅助会话上抓了指纹;别人再改这一行,撤销前核对能发现
    let d = commands::journal_get(&st, &prod_id, &log[0].id).unwrap();
    let undo = d.entry.undo.as_ref().expect("有撤销数据");
    assert!(undo.after_meta && undo.snapshots[0].after.len() == 1, "{undo:?}");
    let check = rt.block_on(datum_core::service::journal_undo_check(&st, &kind, &prod_id, &log[0].id)).unwrap();
    assert_eq!((check.missing, check.changed), (0, 0), "{check:?}");
    rt.block_on(datum_core::service::query(&st, &kind, &prod_id, "UPDATE mcp_beans SET stock = 7 WHERE id = 2", None)).unwrap();
    let check = rt.block_on(datum_core::service::journal_undo_check(&st, &kind, &prod_id, &log[0].id)).unwrap();
    assert_eq!((check.missing, check.changed), (0, 1), "{check:?}");
    rt.block_on(datum_core::service::query(&st, &kind, &prod_id, "UPDATE mcp_beans SET stock = 0 WHERE id = 2", None)).unwrap();
    let (_, text) = c.call("run_query", json!({ "connection": "ro", "sql": "SELECT stock FROM mcp_beans WHERE id = 2" }));
    assert!(text.contains("\n0"), "{text}");

    c.call("execute_sql", json!({ "connection": "dev", "sql": "DROP TABLE mcp_beans" }));
    rt.shutdown_background();
    std::fs::remove_dir_all(dir).ok();
}

fn env_port(key: &str, default: u16) -> u16 {
    std::env::var(key).ok().and_then(|p| p.parse().ok()).unwrap_or(default)
}

#[test]
#[ignore]
fn mcp_pg_over_http() {
    let db = std::env::var("DATUM_TEST_PG_DB").expect("DATUM_TEST_PG_DB");
    server_db_flow(DbKind::Pg, env_port("DATUM_TEST_PG_PORT", 5432), "postgres", &db);
}

#[test]
#[ignore]
fn mcp_mysql_over_http() {
    let db = std::env::var("DATUM_TEST_MYSQL_DB").expect("DATUM_TEST_MYSQL_DB");
    server_db_flow(DbKind::Mysql, env_port("DATUM_TEST_MYSQL_PORT", 3306), "root", &db);
}

#[test]
fn mcp_end_to_end_over_http() {
    let dir = temp_dir();
    let st = Arc::new(AppState::new(dir.clone()));
    for c in [
        sqlite(&dir, "shop", Env::Staging, McpAccess::ReadOnly),
        sqlite(&dir, "hidden", Env::Local, McpAccess::Off),
        sqlite(&dir, "dev", Env::Local, McpAccess::AutoWrite),
        sqlite(&dir, "prod", Env::Prod, McpAccess::AutoWrite), // 生产库的免确认要降为逐条确认
    ] {
        commands::save_connection(&st, c, Some(String::new())).unwrap();
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let port = free_port();
    let confirmer = Arc::new(Scripted { answer: false, seen: Mutex::default() });
    start(&rt, &st, port, confirmer.clone());

    // 令牌、Origin、Host 校验
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "claude-code", "version": "1" } } })
    .to_string();
    assert_eq!(http(port, "POST", &[], &init).0, 401);
    assert_eq!(http(port, "POST", &[("Authorization", "Bearer wrong")], &init).0, 401);
    let auth = format!("Bearer {TOKEN}");
    assert_eq!(http(port, "POST", &[("Authorization", &auth), ("Origin", "https://evil.example")], &init).0, 403);
    assert_eq!(http(port, "GET", &[("Authorization", &auth)], "").0, 405);

    // 握手:拿到会话 id
    let (status, head, body) = http(port, "POST", &[("Authorization", &auth)], &init);
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(v["result"]["serverInfo"]["name"], "datum");
    let session = head
        .lines()
        .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
        .expect("session header")
        .to_string();
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
    assert_eq!(http(port, "POST", &[("Authorization", &auth), ("Mcp-Session-Id", &session)], &note).0, 202);
    let mut c = Client { port, session, next: 10 };

    let tools = c.rpc("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list_connections", "list_tables", "describe_table", "run_query", "execute_sql"]);

    // 只列出共享的连接,不带主机、文件路径
    let (err, text) = c.call("list_connections", json!({}));
    assert!(!err);
    assert!(text.contains("shop") && text.contains("dev") && text.contains("prod"), "{text}");
    assert!(!text.contains("hidden") && !text.contains(".db"), "{text}");

    // 读
    let (err, text) = c.call("list_tables", json!({ "connection": "shop" }));
    assert!(!err && text.contains("beans"), "{text}");
    let (err, text) = c.call("describe_table", json!({ "connection": "shop", "table": "beans" }));
    assert!(!err && text.contains("stock"), "{text}");
    let (err, text) = c.call("run_query", json!({ "connection": "shop", "sql": "SELECT name FROM beans ORDER BY id" }));
    assert!(!err && text.contains("yirgacheffe"), "{text}");

    // 关闭的连接不可见;只读连接拒绝写
    let (err, text) = c.call("run_query", json!({ "connection": "hidden", "sql": "SELECT 1" }));
    assert!(err && text.contains("no connection named"), "{text}");
    let (err, _) = c.call("run_query", json!({ "connection": "shop", "sql": "DELETE FROM beans" }));
    assert!(err);
    let (err, text) = c.call("execute_sql", json!({ "connection": "shop", "sql": "DELETE FROM beans" }));
    assert!(err && text.contains("read-only"), "{text}");
    let (err, text) = c.call("execute_sql", json!({ "connection": "dev", "sql": "DELETE FROM beans WHERE id = 1; DELETE FROM beans" }));
    assert!(err && text.contains("exactly one"), "{text}");
    // 带引号标识符的 SELECT 照常可查;改会话状态的语句拒收
    let (err, text) = c.call("run_query", json!({ "connection": "shop", "sql": "SELECT \"name\" FROM \"beans\" WHERE id = 1" }));
    assert!(!err && text.contains("yirgacheffe"), "{text}");
    for sql in ["BEGIN", "PRAGMA foreign_keys = off", "SAVEPOINT a"] {
        let (err, text) = c.call("execute_sql", json!({ "connection": "dev", "sql": sql }));
        assert!(err && text.contains("transaction control"), "{sql}: {text}");
    }

    // 本地库免确认:直接执行,写进日志(来源 mcp)
    let (err, text) = c.call("execute_sql", json!({ "connection": "dev", "sql": "UPDATE beans SET stock = 0 WHERE id = 1" }));
    assert!(!err && text.contains("1 rows affected"), "{text}");
    assert!(confirmer.seen.lock().unwrap().is_empty());
    let log = commands::journal_list(&st, "mcp-dev", &JournalFilter::default());
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].source, "mcp");
    // 执行后的行在辅助会话上抓了指纹;别人再改这一行,撤销前核对能发现
    let d = commands::journal_get(&st, "mcp-dev", &log[0].id).unwrap();
    let undo = d.entry.undo.as_ref().expect("有撤销数据");
    assert!(undo.after_meta && undo.snapshots[0].after.len() == 1, "{undo:?}");
    let kind = datum_core::core::connection::DbKind::Sqlite;
    let check = rt.block_on(datum_core::service::journal_undo_check(&st, &kind, "mcp-dev", &log[0].id)).unwrap();
    assert_eq!((check.missing, check.changed), (0, 0), "{check:?}");
    rt.block_on(datum_core::service::query(&st, &kind, "mcp-dev", "UPDATE beans SET stock = 7 WHERE id = 1", None)).unwrap();
    let check = rt.block_on(datum_core::service::journal_undo_check(&st, &kind, "mcp-dev", &log[0].id)).unwrap();
    assert_eq!((check.missing, check.changed), (0, 1), "{check:?}");

    // 生产库:要确认,用户拒绝 → 不执行
    let (err, text) = c.call("execute_sql", json!({ "connection": "prod", "sql": "DELETE FROM beans" }));
    assert!(err && text.contains("did not approve"), "{text}");
    let seen = confirmer.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].client, "claude-code");
    assert_eq!(seen[0].env, "prod");
    assert_eq!(seen[0].affected, Some(2));
    assert!(seen[0].risks.iter().any(|r| r.level == "danger"), "{:?}", seen[0].risks);
    let (_, text) = c.call("run_query", json!({ "connection": "prod", "sql": "SELECT count(*) FROM beans" }));
    assert!(text.contains("\n2"), "{text}");

    rt.shutdown_background();
    std::fs::remove_dir_all(dir).ok();
}

/// SQLite 只有一条连接:用户开着事务时 MCP 不写入(否则会跟着用户的回滚一起消失);事务结束后照常。
#[test]
fn sqlite_write_is_refused_while_user_transaction_is_open() {
    let dir = temp_dir();
    let st = Arc::new(AppState::new(dir.clone()));
    let c = sqlite(&dir, "dev", Env::Local, McpAccess::AutoWrite);
    let id = c.id.clone();
    commands::save_connection(&st, c, Some(String::new())).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let port = free_port();
    start(&rt, &st, port, Arc::new(Scripted { answer: true, seen: Mutex::default() }));
    let mut client = handshake(port);
    let user = |sql: &str| rt.block_on(datum_core::service::query(&st, &DbKind::Sqlite, &id, sql, None)).unwrap();
    let insert = json!({ "connection": "dev", "sql": "INSERT INTO beans VALUES (3,'kona',1)" });

    rt.block_on(datum_core::service::connect(&st, &DbKind::Sqlite, &id)).unwrap();
    user("BEGIN");
    let (err, text) = client.call("execute_sql", insert.clone());
    assert!(err && text.contains("open transaction"), "{text}");
    user("ROLLBACK");
    assert!(commands::journal_list(&st, &id, &JournalFilter::default()).is_empty());
    let (err, text) = client.call("execute_sql", insert);
    assert!(!err, "{text}");
    assert_eq!(user("SELECT count(*) FROM beans").rows[0][0].as_deref(), Some("3"));
    rt.shutdown_background();
    std::fs::remove_dir_all(dir).ok();
}
