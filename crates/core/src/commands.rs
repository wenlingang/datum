use crate::core::connection::{Connection, SshAuth};
use crate::core::credentials::{self, KeyringBackend};
use crate::core::history::{HistoryEntry, HistoryRepo, HistoryStore};
use crate::core::journal::{Journal, JournalDetail, JournalEntry, JournalFilter, JournalSettings, JournalSummary};
use crate::core::repository::ConnectionRepo;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::my::client::MyPool;
use crate::pg::client::PgPool;
use crate::rds::client::RedisPool;
use crate::sqlite::client::SqlitePool;
use rust_i18n::t;
use std::path::PathBuf;
use std::sync::Mutex;

pub struct AppState {
    pub config_dir: PathBuf,
    pub backend: KeyringBackend,
    pub lock: Mutex<()>,         // 串行化配置文件写入
    pub history: HistoryStore,   // 执行历史的内存副本,后台写盘
    pub journal_lock: Mutex<()>, // 写操作记录的追加 / 整理 / 清空互斥
    pub pg_pool: PgPool,
    pub redis_pool: RedisPool,
    pub my_pool: MyPool,
    pub sqlite_pool: SqlitePool,
    /// 编辑器正在进行的各次执行(「停止」按它找要停的那次)
    pub runs: crate::exec::Runs,
    /// SQLite 的 CSV / JSON 导入任务(按连接 id)
    pub sqlite_imports: crate::sqlite::import_data::Jobs,
    /// 导入 SQL 的后台任务(按连接 id)
    pub sql_imports: crate::sql_import::Jobs,
    /// 数据对比任务(按任务 id)
    pub data_diffs: crate::data_diff::Jobs,
    /// 造测试数据的后台插入任务(按连接 id)
    pub testdata_jobs: crate::testdata::job::Jobs,
    /// 跨库数据迁移任务(按任务 id)
    pub transfers: crate::transfer::run::Jobs,
    /// 已连接的 SSH 隧道(按连接 id)
    pub tunnels: crate::ssh::TunnelPool,
    /// 各连接最近一次加载的整库列信息(遮罩用,见 [`crate::mask::Policy::tables`])
    pub(crate) columns: Mutex<std::collections::HashMap<String, std::sync::Arc<crate::schema::ColumnsByTable>>>,
    /// 各连接的配置版本:影响会话的配置一改就 +1,按旧配置建的会话不再采用(见 [`crate::service::connect`])
    pub(crate) conn_epochs: Mutex<std::collections::HashMap<String, u64>>,
}

impl AppState {
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            backend: KeyringBackend,
            lock: Mutex::new(()),
            history: HistoryStore::default(),
            journal_lock: Mutex::new(()),
            pg_pool: PgPool::default(),
            redis_pool: RedisPool::default(),
            my_pool: MyPool::default(),
            sqlite_pool: SqlitePool::default(),
            runs: Default::default(),
            sqlite_imports: Default::default(),
            sql_imports: Default::default(),
            data_diffs: Default::default(),
            testdata_jobs: Default::default(),
            transfers: Default::default(),
            tunnels: Default::default(),
            conn_epochs: Default::default(),
            columns: Default::default(),
        }
    }

    /// 配置目录沿用 Tauri 版的 app_config_dir(标识符 com.dbstudio.app),
    /// 升级后原有的连接、历史与 AI 配置无需迁移。
    pub fn default_config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| std::env::temp_dir())
            .join("com.dbstudio.app")
    }

    /// Datum 自己的 known_hosts(首次连接的跳板机指纹记在这里,不动用户的 ~/.ssh)。
    pub fn known_hosts_path(&self) -> PathBuf {
        self.config_dir.join("known_hosts")
    }

    /// 已保存连接建隧道所需的上下文(SSH 密钥从钥匙串 / 明文字段读取)。
    pub fn ssh_context(&self, conn: &Connection) -> AppResult<crate::ssh::SshContext> {
        Ok(crate::ssh::SshContext {
            secret: credentials::load_ssh_secret(&self.backend, conn)?,
            known_hosts: self.known_hosts_path(),
        })
    }

    pub(crate) fn conn_epoch(&self, id: &str) -> u64 {
        self.conn_epochs.lock().unwrap().get(id).copied().unwrap_or(0)
    }

    /// 连接的配置换了或删了:断开按旧配置建的会话,正在按旧配置建的也作废。
    fn drop_session(&self, id: &str) {
        let mut epochs = self.conn_epochs.lock().unwrap();
        *epochs.entry(id.to_string()).or_default() += 1;
        crate::service::detach(self, id);
        self.columns.lock().unwrap().remove(id);
    }

    fn repo(&self) -> ConnectionRepo {
        ConnectionRepo::new(&self.config_dir)
    }
    fn history_repo(&self) -> HistoryRepo {
        HistoryRepo::new(&self.config_dir)
    }
    pub fn journal(&self) -> Journal {
        Journal::new(&self.config_dir)
    }
}

/// 返回给前端的连接(永远不含密码)。
fn sanitize(mut c: Connection) -> Connection {
    c.plaintext_password = None;
    if let Some(ssh) = c.ssh.as_mut() {
        ssh.secret = None;
    }
    c
}

/// 编辑时未提供新密码(password=None):沿用已存连接的明文密码。
/// 前端传回的连接已被 sanitize 抹掉密码,直接保存会丢失 local 的明文密码,
/// 故从已存连接里把明文密码带回来(staging/prod 密码在钥匙串,不受影响)。
fn carry_over_password(mut conn: Connection, existing: Option<&Connection>) -> Connection {
    if let Some(e) = existing {
        conn.plaintext_password = e.plaintext_password.clone();
    }
    conn
}

/// 编辑时未提供新的 SSH 密钥:沿用已存连接的明文 SSH 密钥(Local;其余环境在钥匙串,不受影响)。
fn carry_over_ssh_secret(mut conn: Connection, existing: Option<&Connection>) -> Connection {
    let old = existing
        .and_then(|e| e.ssh.as_ref())
        .and_then(|s| s.secret.clone());
    if let Some(ssh) = conn.ssh.as_mut() {
        ssh.secret = old;
    }
    conn
}

pub fn list_connections(state: &AppState) -> AppResult<Vec<Connection>> {
    let conns = state.repo().load()?;
    Ok(conns.into_iter().map(sanitize).collect())
}

pub fn save_connection(
    state: &AppState,
    conn: Connection,
    password: Option<String>,
) -> AppResult<Connection> {
    save_connection_checked(state, conn, password).map(|(c, _)| c)
}

/// 同 [`save_connection`],另返回影响会话的配置(主机、库、密码等)是否变了 —— 变了就已断开旧会话。
pub fn save_connection_checked(
    state: &AppState,
    conn: Connection,
    password: Option<String>,
) -> AppResult<(Connection, bool)> {
    let _g = state.lock.lock().unwrap();
    let mut all = state.repo().load()?;
    let mut conn = conn;
    // 前端在 ssh.secret 里带新的 SSH 密钥(None 为保留原值),与数据库密码分开处理
    let ssh_secret = conn.ssh.as_mut().and_then(|s| s.secret.take());
    let existing = all.iter().find(|c| c.id == conn.id).cloned();
    // 换了主机、库、密码等:旧会话还连着原来的服务器,不能再用;只改名称、环境这类的不动会话
    let new_secret = ssh_secret.is_some() && conn.ssh.as_ref().is_some_and(|s| s.auth != SshAuth::Agent);
    let session_changed = existing.as_ref().is_some_and(|e| {
        // 重新输入同一个密码不算变
        let new_password = || {
            password.as_ref().is_some_and(|pw| credentials::stored_password(&state.backend, e).ok().flatten().as_ref() != Some(pw))
        };
        new_secret || !e.same_session(&conn) || new_password()
    });
    // 改了环境:密码和 SSH 密钥的存放位置跟着变(明文 ↔ 钥匙串,钥匙串条目名带环境)
    let moved = existing.as_ref().filter(|e| e.env != conn.env);
    // 旧钥匙串里没有这个条目时没得搬,也不删;读失败(如拒绝访问)整个保存报错,不丢密码
    let mut drop_old_password = password.is_some();
    let stored = match password {
        Some(pw) => credentials::save_password(&state.backend, conn, &pw)?,
        None => match moved {
            Some(e) => match credentials::stored_password(&state.backend, e)? {
                Some(pw) => {
                    drop_old_password = true;
                    credentials::save_password(&state.backend, conn, &pw)?
                }
                None => conn,
            },
            None => carry_over_password(conn, existing.as_ref()),
        },
    };
    let stored = match (ssh_secret, moved) {
        (Some(secret), _) => credentials::save_ssh_secret(&state.backend, stored, &secret)?,
        (None, Some(e)) => credentials::move_ssh_secret(&state.backend, stored, e)?,
        (None, None) => {
            let carried = carry_over_ssh_secret(stored, existing.as_ref());
            // 环境从 local 改成 staging/prod:沿用来的明文密钥转存钥匙串,不留在配置文件里
            match carried.ssh.as_ref().and_then(|s| s.secret.clone()) {
                Some(secret) if !carried.env.stores_password_in_plaintext() => {
                    credentials::save_ssh_secret(&state.backend, carried, &secret)?
                }
                _ => carried,
            }
        }
    };
    // 去掉了 SSH 配置:顺手清掉钥匙串里的旧 SSH 密钥
    if stored.ssh.is_none() {
        if let Some(e) = existing.as_ref().filter(|e| e.ssh.is_some()) {
            credentials::delete_ssh_secret(&state.backend, e)?;
        }
    }
    match all.iter().position(|c| c.id == stored.id) {
        Some(i) => all[i] = stored.clone(),
        None => all.push(stored.clone()),
    }
    state.repo().save(&all)?;
    if session_changed {
        state.drop_session(&stored.id);
    }
    // 旧环境在钥匙串里的条目已经搬走或换了新值,删掉(失败不影响这次保存)
    if let Some(e) = moved {
        if drop_old_password {
            let _ = credentials::delete_password(&state.backend, e);
        }
        let _ = credentials::delete_ssh_secret(&state.backend, e);
    }
    Ok((sanitize(stored), session_changed))
}

pub fn delete_connection(state: &AppState, id: String) -> AppResult<()> {
    let _g = state.lock.lock().unwrap();
    let mut all = state.repo().load()?;
    let target =
        all.iter().find(|c| c.id == id).cloned().ok_or_else(|| {
            AppError::new(ErrorKind::NotFound, t!("core.err.connection_not_found"))
        })?;
    credentials::delete_password(&state.backend, &target)?;
    credentials::delete_ssh_secret(&state.backend, &target)?;
    all.retain(|c| c.id != id);
    state.repo().save(&all)?;
    state.drop_session(&id);
    Ok(())
}

/// 已保存连接的密码(编辑表单里没改密码时,「测试连接」用它)。
pub fn saved_password(state: &AppState, id: &str) -> AppResult<String> {
    let conn = state
        .repo()
        .load()?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| AppError::new(ErrorKind::NotFound, t!("core.err.connection_not_found")))?;
    credentials::load_password(&state.backend, &conn)
}

/// 已保存连接的 SSH 密钥(编辑表单里没改时,「测试连接」与选库用);不存在的连接返回空。
pub fn saved_ssh_secret(state: &AppState, id: &str) -> AppResult<String> {
    match state.repo().load()?.into_iter().find(|c| c.id == id) {
        Some(conn) => credentials::load_ssh_secret(&state.backend, &conn),
        None => Ok(String::new()),
    }
}

/// 克隆连接的命名/ID:去掉旧「/库名」「@库名」后缀再拼新库名,连环切库不叠加后缀。
fn switched_name(name: &str, old_db: &str, new_db: &str) -> String {
    let base = name.strip_suffix(&format!("/{old_db}")).unwrap_or(name);
    format!("{base}/{new_db}")
}
fn switched_id(id: &str, database: &str) -> String {
    let base = id.split('@').next().unwrap_or(id);
    format!("{base}@{database}")
}

/// 侧栏切库:同实例(kind/host/port/user、连接串、认证库、加密方式都相同)下目标库已有连接则直接复用,
/// 否则克隆当前连接(密码一并复制到钥匙串/明文字段)并持久化。返回目标连接(不含密码)。
pub fn switch_database(state: &AppState, id: String, database: String) -> AppResult<Connection> {
    let _g = state.lock.lock().unwrap();
    let mut all = state.repo().load()?;
    let src =
        all.iter().find(|c| c.id == id).cloned().ok_or_else(|| {
            AppError::new(ErrorKind::NotFound, t!("core.err.connection_not_found"))
        })?;
    if let Some(existing) = all.iter().find(|c| {
        c.kind == src.kind
            && c.host == src.host
            && c.port == src.port
            && c.user == src.user
            && c.database == database
            && c.ssl_mode == src.ssl_mode
            && match (&c.ssh, &src.ssh) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_endpoint(b),
                _ => false,
            }
    }) {
        return Ok(sanitize(existing.clone()));
    }
    let password = credentials::load_password(&state.backend, &src)?;
    let ssh_secret = credentials::load_ssh_secret(&state.backend, &src)?;
    let mut clone = src.clone();
    clone.id = switched_id(&src.id, &database);
    // 派生 id 撞上既有连接(如克隆后被改过 host)时退回随机后缀,保证 id 唯一
    if all.iter().any(|c| c.id == clone.id) {
        clone.id = format!(
            "{}-{}",
            clone.id,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        );
    }
    clone.name = switched_name(&src.name, &src.database, &database);
    clone.database = database;
    let stored = credentials::save_password(&state.backend, clone, &password)?;
    let stored = credentials::save_ssh_secret(&state.backend, stored, &ssh_secret)?;
    all.push(stored.clone());
    state.repo().save(&all)?;
    Ok(sanitize(stored))
}

/// 用表单当前填写的参数(而非已保存配置)做一次真实连通性测试,不缓存、不落盘。
pub async fn test_connection(
    kind: String,
    target: crate::ssh::Target,
    user: String,
    password: String,
    database: String,
    file_path: Option<String>,
    ssl: crate::core::connection::SslMode,
) -> AppResult<()> {
    match kind.as_str() {
        "pg" => {
            crate::pg::client::test_connect(&target, &user, &password, &database, ssl).await
        }
        "mysql" => {
            crate::my::client::test_connect(&target, &user, &password, &database, ssl).await
        }
        "redis" => {
            crate::rds::client::test_connect(&target, &user, &password, &database, ssl).await
        }
        "sqlite" => crate::sqlite::client::test_connect(file_path.as_deref().unwrap_or("")),
        _ => Err(AppError::new(
            ErrorKind::Connection,
            t!("core.err.unsupported_kind"),
        )),
    }
}

pub fn list_history(state: &AppState) -> AppResult<Vec<HistoryEntry>> {
    Ok(state.history.list(&state.history_repo()))
}

/// 去重/截断在仓库层做,返回完整列表(后台写盘),前端直接覆盖内存态。
pub fn append_history(state: &AppState, entry: HistoryEntry) -> AppResult<Vec<HistoryEntry>> {
    Ok(state.history.append(state.history_repo(), entry))
}

/// conn_id 为 Some 时只清该连接的历史(历史按数据库隔离),None 清全部。
/// 返回剩余的完整列表,前端直接覆盖内存态。
pub fn clear_history(state: &AppState, conn_id: Option<String>) -> AppResult<Vec<HistoryEntry>> {
    state.history.replace(&state.history_repo(), |entries| match &conn_id {
        Some(id) => entries.retain(|e| e.conn_id != *id),
        None => entries.clear(),
    })
}

/// 导入 SQL 文件的大小上限(20 MB):挡住误选超大文件把整段文本塞进前端。
const IMPORT_SQL_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// 读取用户通过系统对话框选中的 SQL 文件(UTF-8 文本)。
pub fn read_sql_file(path: String) -> Result<String, String> {
    let meta = std::fs::metadata(&path)
        .map_err(|e| t!("core.err.read_file_failed", error = e).to_string())?;
    if meta.len() > IMPORT_SQL_MAX_BYTES {
        return Err(t!(
            "core.err.file_too_large",
            size = format!("{:.1}", meta.len() as f64 / 1_048_576.0),
            limit = IMPORT_SQL_MAX_BYTES / 1_048_576
        )
        .to_string());
    }
    std::fs::read_to_string(&path)
        .map_err(|e| t!("core.err.read_file_utf8_failed", error = e).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::connection::{DbKind, Env};

    fn conn(id: &str, env: Env, pw: Option<&str>) -> Connection {
        Connection {
            id: id.into(),
            name: "n".into(),
            kind: DbKind::Pg,
            env,
            host: "h".into(),
            port: 5432,
            user: "u".into(),
            database: "d".into(),
            plaintext_password: pw.map(|s| s.into()),
            file_path: None,
            ssl_mode: Default::default(),
            mcp_access: Default::default(),
            ssh: None,
        }
    }

    #[test]
    fn carry_over_keeps_local_plaintext_from_existing() {
        // 前端传回的(已 sanitize)连接没有密码
        let incoming = conn("c1", Env::Local, None);
        // 已存连接里有明文密码
        let existing = conn("c1", Env::Local, Some("secret"));
        let merged = carry_over_password(incoming, Some(&existing));
        assert_eq!(merged.plaintext_password.as_deref(), Some("secret"));
    }

    #[test]
    fn carry_over_noop_when_no_existing() {
        let incoming = conn("c1", Env::Local, None);
        let merged = carry_over_password(incoming, None);
        assert_eq!(merged.plaintext_password, None);
    }

    #[test]
    fn switched_name_replaces_previous_db_suffix() {
        assert_eq!(
            switched_name("analytics-prod", "analytics", "reporting"),
            "analytics-prod/reporting"
        );
        // 克隆的克隆不叠加后缀
        assert_eq!(
            switched_name("analytics-prod/reporting", "reporting", "analytics_shadow"),
            "analytics-prod/analytics_shadow"
        );
    }

    #[test]
    fn switched_id_derives_from_base_id() {
        assert_eq!(switched_id("c1", "reporting"), "c1@reporting");
        assert_eq!(switched_id("c1@reporting", "analytics"), "c1@analytics");
    }

    #[test]
    fn saved_password_is_loaded_for_testing_an_edited_connection() {
        let dir = std::env::temp_dir().join(format!("datum-pw-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new(dir);
        save_connection(&state, conn("c1", Env::Local, None), Some("s3cret".into())).unwrap();
        assert_eq!(saved_password(&state, "c1").unwrap(), "s3cret");
        assert!(saved_password(&state, "missing").is_err());
    }

    #[test]
    fn switch_database_does_not_reuse_connection_with_other_tls() {
        let dir = std::env::temp_dir().join(format!("datum-switch2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new(dir);
        let mut a = conn("a", Env::Local, Some("pw"));
        a.ssl_mode = crate::core::connection::SslMode::Require;
        a.database = "app".into();
        let mut b = a.clone();
        b.id = "b".into();
        b.ssl_mode = crate::core::connection::SslMode::Disable;
        b.database = "logs".into();
        save_connection(&state, a, Some("pw".into())).unwrap();
        save_connection(&state, b, Some("pw".into())).unwrap();
        // b 的加密方式不同:切到 logs 不能复用 b,否则会丢掉 TLS
        let switched = switch_database(&state, "a".into(), "logs".into()).unwrap();
        assert_ne!(switched.id, "b");
        assert_eq!(switched.ssl_mode, crate::core::connection::SslMode::Require);
    }
}

// ---------------------------------------------------------------- 写操作记录

/// 追加一条写操作记录;写日志关掉时返回 None。
pub fn journal_append(state: &AppState, entry: JournalEntry) -> AppResult<Option<String>> {
    let _g = state.journal_lock.lock().unwrap();
    state.journal().append(entry)
}

pub fn journal_list(state: &AppState, conn_id: &str, filter: &JournalFilter) -> Vec<JournalSummary> {
    let _g = state.journal_lock.lock().unwrap();
    state.journal().list(conn_id, filter)
}

pub fn journal_get(state: &AppState, conn_id: &str, id: &str) -> Option<JournalDetail> {
    let _g = state.journal_lock.lock().unwrap();
    state.journal().get(conn_id, id)
}

pub fn journal_undoable(state: &AppState, conn_id: &str) -> Vec<(String, usize)> {
    let _g = state.journal_lock.lock().unwrap();
    state.journal().undoable(conn_id)
}

pub fn journal_export(state: &AppState, conn_id: &str, filter: &JournalFilter, format: &str) -> String {
    let _g = state.journal_lock.lock().unwrap();
    state.journal().export(conn_id, filter, format)
}

/// conn_id 为 None 时清空全部连接的写日志。
pub fn journal_clear(state: &AppState, conn_id: Option<&str>) -> AppResult<()> {
    let _g = state.journal_lock.lock().unwrap();
    match conn_id {
        Some(id) => state.journal().clear(id),
        None => state.journal().clear_all(),
    }
}

pub fn journal_settings(state: &AppState) -> JournalSettings {
    state.journal().settings()
}

pub fn journal_save_settings(state: &AppState, s: &JournalSettings) -> AppResult<JournalSettings> {
    let _g = state.journal_lock.lock().unwrap();
    state.journal().save_settings(s)
}
