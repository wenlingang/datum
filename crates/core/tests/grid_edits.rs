//! 表格暂存的提交:按全部主键列定位、同一行合成一条、命中不是一行就整体回滚。
//! SQLite 默认就跑;PG / MySQL 需要本机数据库,默认忽略:
//!   DATUM_TEST_PG=端口      PG(用户 postgres、库 postgres、空密码)
//!   DATUM_TEST_MYSQL=端口   MySQL(用户 root、空密码,在系统库 mysql 里建一张临时表)
//!   cargo test -p datum-core --test grid_edits -- --include-ignored --test-threads=1

use datum_core::commands::{self, AppState};
use datum_core::core::connection::{Connection, DbKind, Env, SslMode};
use datum_core::pg::edit::{CellEdit, RowDelete, RowKey};
use datum_core::service;

const T: &str = "grid_edit_lines";

fn port(var: &str) -> u16 {
    std::env::var(var).unwrap_or_else(|_| panic!("{var}=端口")).parse().unwrap()
}

async fn open(kind: DbKind, port: u16) -> (AppState, String) {
    let dir = std::env::temp_dir().join(format!("datum-grid-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("t.db").display().to_string();
    if kind == DbKind::Sqlite {
        drop(rusqlite::Connection::open(&file).unwrap());
    }
    let st = AppState::new(dir);
    let (user, database) = match kind {
        DbKind::Mysql => ("root", "mysql"),
        _ => ("postgres", "postgres"),
    };
    let c = Connection {
        id: "g".into(),
        name: "g".into(),
        kind,
        env: Env::Local,
        host: "127.0.0.1".into(),
        port,
        user: user.into(),
        database: database.into(),
        plaintext_password: None,
        file_path: (kind == DbKind::Sqlite).then_some(file),
        ssl_mode: SslMode::Disable,
        mcp_access: Default::default(),
        ssh: None,
    };
    commands::save_connection(&st, c, Some(String::new())).unwrap();
    service::connect(&st, &kind, "g").await.unwrap();
    (st, "g".into())
}

fn key(order: &str, line: &str) -> RowKey {
    vec![("order_id".into(), order.into()), ("line".into(), line.into())]
}

fn set(pk: RowKey, column: &str, value: &str) -> CellEdit {
    CellEdit { table: T.into(), pk, column: column.into(), new_value: Some(value.into()) }
}

fn del(pk: RowKey) -> RowDelete {
    RowDelete { table: T.into(), pk }
}

async fn dump(st: &AppState, kind: DbKind, id: &str) -> Vec<String> {
    let sql = format!("SELECT order_id, line, note, qty FROM {T} ORDER BY order_id, line");
    let r = service::query(st, &kind, id, &sql, None).await.unwrap();
    r.rows.into_iter().map(|r| r.into_iter().map(Option::unwrap_or_default).collect::<Vec<_>>().join("|")).collect()
}

async fn check(kind: DbKind, port: u16) {
    let (st, id) = open(kind, port).await;
    let (st, id) = (&st, id.as_str());
    for sql in [
        format!("DROP TABLE IF EXISTS {T}"),
        format!("CREATE TABLE {T} (order_id INT NOT NULL, line INT NOT NULL, note VARCHAR(20), qty INT, PRIMARY KEY (order_id, line))"),
        format!("INSERT INTO {T} VALUES (1,1,'a',1),(1,2,'b',1),(1,3,'c',1),(2,1,'d',1)"),
    ] {
        service::query(st, &kind, id, &sql, None).await.unwrap();
    }
    let commit = |edits: Vec<CellEdit>, deletes: Vec<RowDelete>| async move { service::commit_edits(st, &kind, id, edits, deletes).await };

    // 联合主键:只动点名的那一行,撤销准备抓到的也只有这一行
    let edits = vec![set(key("1", "2"), "note", "B")];
    let (_, undo) = service::grid_undo_prepare(st, &kind, id, &edits, &[]).await.unwrap();
    assert_eq!(undo.rows, 1, "{:?}", undo.reason);
    assert_eq!(commit(edits, vec![]).await.unwrap(), 1);
    assert_eq!(dump(st, kind, id).await, ["1|1|a|1", "1|2|B|1", "1|3|c|1", "2|1|d|1"]);
    assert_eq!(commit(vec![], vec![del(key("1", "3"))]).await.unwrap(), 1);
    assert_eq!(dump(st, kind, id).await, ["1|1|a|1", "1|2|B|1", "2|1|d|1"]);

    // 同一行既改主键又改别的列:都生效
    assert_eq!(commit(vec![set(key("1", "2"), "line", "9"), set(key("1", "2"), "note", "BB")], vec![]).await.unwrap(), 1);
    assert_eq!(dump(st, kind, id).await, ["1|1|a|1", "1|9|BB|1", "2|1|d|1"]);

    // 新值与原值相同(MySQL 报 0 行变更)不算失败
    assert_eq!(commit(vec![set(key("1", "1"), "note", "a")], vec![]).await.unwrap(), 1);

    // 改过又要删的行:直接删
    assert_eq!(commit(vec![set(key("1", "9"), "line", "8")], vec![del(key("1", "9"))]).await.unwrap(), 1);
    assert_eq!(dump(st, kind, id).await, ["1|1|a|1", "2|1|d|1"]);

    // 行已经不在:报错,同批其他修改也不落库
    let before = dump(st, kind, id).await;
    assert!(commit(vec![set(key("1", "1"), "note", "x"), set(key("7", "7"), "note", "y")], vec![]).await.is_err());
    assert!(commit(vec![set(key("1", "1"), "note", "x")], vec![del(key("7", "7"))]).await.is_err());
    // 主键只给了一半 / 没给:命中多行或整张表,一律不提交
    service::query(st, &kind, id, &format!("INSERT INTO {T} VALUES (2,2,'e',1)"), None).await.unwrap();
    let half: RowKey = vec![("order_id".into(), "2".into())];
    assert!(commit(vec![set(half.clone(), "note", "x")], vec![]).await.is_err());
    assert!(commit(vec![], vec![del(half)]).await.is_err());
    assert!(commit(vec![], vec![del(vec![])]).await.is_err());
    let mut want = before;
    want.push("2|2|e|1".into());
    assert_eq!(dump(st, kind, id).await, want);

    service::query(st, &kind, id, &format!("DROP TABLE {T}"), None).await.unwrap();
}

#[tokio::test]
async fn sqlite() {
    check(DbKind::Sqlite, 0).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn pg() {
    check(DbKind::Pg, port("DATUM_TEST_PG")).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn mysql() {
    check(DbKind::Mysql, port("DATUM_TEST_MYSQL")).await;
}
