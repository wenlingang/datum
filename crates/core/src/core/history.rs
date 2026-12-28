//! SQL 查询历史(query_history.json)——记录执行成功的 SQL,供前端浮层展示与再次执行。
//!
//! 去重/截断都在这一层做,落盘文件是唯一权威:前端 append 后直接用返回的完整列表
//! 覆盖内存态,避免两端各自实现去重逻辑产生漂移。

use crate::error::{AppError, AppResult, ErrorKind};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// 历史上限:超出后丢最旧的。
pub const MAX_ENTRIES: usize = 200;
/// 单条 SQL 超过这个长度(字节)不进历史:大脚本反复执行会让每次整份重写的历史文件越来越大;
/// 截断后的 SQL 再次执行会出错,所以不记而不是截断。
pub const MAX_SQL_BYTES: usize = 64 * 1024;

/// kind 存 String 而非 DbKind 枚举:历史文件里出现未知 kind 时不至于整个文件解析失败。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryEntry {
    pub id: String,
    pub sql: String,
    pub conn_id: String,
    pub kind: String,
    /// 连接名快照:连接删除/改名后历史仍可读。
    pub conn_name: String,
    /// Unix 毫秒。
    pub executed_at: i64,
    pub elapsed_ms: u64,
    pub row_count: Option<u64>,
    pub affected: Option<u64>,
    /// 写语句在写操作记录里的那一条(重启后从历史撤销靠它找回撤销数据)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_id: Option<String>,
}

/// 头插新条目,超出上限丢最旧的;与头部条目 sql+connId 相同时原地更新(反复 ⌘↵ 同一条 SQL 不刷屏)。
/// SQL 太长不记,返回 false。
fn insert(entries: &mut Vec<HistoryEntry>, entry: HistoryEntry) -> bool {
    if entry.sql.len() > MAX_SQL_BYTES {
        return false;
    }
    match entries.first_mut() {
        Some(head) if head.sql == entry.sql && head.conn_id == entry.conn_id => {
            head.executed_at = entry.executed_at;
            head.elapsed_ms = entry.elapsed_ms;
            head.row_count = entry.row_count;
            head.affected = entry.affected;
            head.journal_id = entry.journal_id;
        }
        _ => {
            entries.insert(0, entry);
            entries.truncate(MAX_ENTRIES);
        }
    }
    true
}

/// 历史的内存副本:每执行一条语句只改内存,由后台线程写盘,连着执行很多条时合并成几次写,
/// 界面线程不等整份重写与 fsync。
#[derive(Default)]
pub struct HistoryStore {
    inner: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// 后台写完一轮时通知
    idle: Condvar,
}

#[derive(Default)]
struct State {
    /// None:还没读过文件
    entries: Option<Vec<HistoryEntry>>,
    /// 内存副本对应的文件版本;文件被别的进程改过就重新读
    stamp: Option<Stamp>,
    dirty: bool,
    writing: bool,
}

type Stamp = (std::time::SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl HistoryStore {
    /// 内存副本;没读过、或手上没有待写内容而文件已被别处改过时(重新)读文件。
    fn entries<'a>(repo: &HistoryRepo, s: &'a mut State) -> &'a mut Vec<HistoryEntry> {
        if s.entries.is_none() || (!s.dirty && !s.writing && s.stamp != stamp(&repo.path)) {
            s.stamp = stamp(&repo.path);
            s.entries = Some(repo.load());
        }
        s.entries.as_mut().expect("刚填上")
    }

    pub fn list(&self, repo: &HistoryRepo) -> Vec<HistoryEntry> {
        Self::entries(repo, &mut self.inner.state.lock().unwrap()).clone()
    }

    /// 加一条,返回完整列表;写盘在后台进行。
    pub fn append(&self, repo: HistoryRepo, entry: HistoryEntry) -> Vec<HistoryEntry> {
        let mut s = self.inner.state.lock().unwrap();
        let changed = insert(Self::entries(&repo, &mut s), entry);
        let list = s.entries.clone().unwrap_or_default();
        if !changed {
            return list;
        }
        s.dirty = true;
        if !s.writing {
            s.writing = true;
            let shared = self.inner.clone();
            std::thread::spawn(move || shared.write_until_clean(&repo));
        }
        list
    }

    /// 改写全部内容并立即写盘(清空历史):先等后台那次写完,免得旧内容又盖回来。
    pub fn replace(&self, repo: &HistoryRepo, f: impl FnOnce(&mut Vec<HistoryEntry>)) -> AppResult<Vec<HistoryEntry>> {
        let mut s = self.inner.state.lock().unwrap();
        while s.writing {
            s = self.inner.idle.wait(s).unwrap();
        }
        let mut entries = Self::entries(repo, &mut s).clone();
        f(&mut entries);
        repo.save(&entries)?;
        s.stamp = stamp(&repo.path);
        s.entries = Some(entries.clone());
        Ok(entries)
    }

    /// 等后台写完(退出前、测试用)。
    pub fn flush(&self) {
        let mut s = self.inner.state.lock().unwrap();
        while s.writing {
            s = self.inner.idle.wait(s).unwrap();
        }
    }
}

impl Drop for HistoryStore {
    fn drop(&mut self) {
        self.flush();
    }
}

impl Shared {
    fn write_until_clean(&self, repo: &HistoryRepo) {
        let mut s = self.state.lock().unwrap();
        while s.dirty {
            s.dirty = false;
            let entries = s.entries.clone().unwrap_or_default();
            drop(s);
            // 写失败不打断用户:内容还在内存里,下一条执行后会再整份写一次
            let _ = repo.save(&entries);
            s = self.state.lock().unwrap();
            s.stamp = stamp(&repo.path);
        }
        s.writing = false;
        self.idle.notify_all();
    }
}

/// 仿 ConnectionRepo:config_dir + 固定文件名的 JSON 读写。
pub struct HistoryRepo {
    path: PathBuf,
}

impl HistoryRepo {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join("query_history.json"),
        }
    }

    /// 文件缺失/损坏都回空列表:历史丢了不值得让整个应用报错。
    pub fn load(&self) -> Vec<HistoryEntry> {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// 头插新条目并写盘,返回截断后的完整列表。
    pub fn append(&self, entry: HistoryEntry) -> AppResult<Vec<HistoryEntry>> {
        let mut entries = self.load();
        if insert(&mut entries, entry) {
            self.save(&entries)?;
        }
        Ok(entries)
    }

    pub fn clear(&self) -> AppResult<()> {
        self.save(&[])
    }

    /// 只清除指定连接的历史(历史按数据库隔离展示,清空也只影响当前库)。
    /// 返回剩余的完整列表。
    pub fn clear_conn(&self, conn_id: &str) -> AppResult<Vec<HistoryEntry>> {
        let entries: Vec<HistoryEntry> = self
            .load()
            .into_iter()
            .filter(|e| e.conn_id != conn_id)
            .collect();
        self.save(&entries)?;
        Ok(entries)
    }

    fn save(&self, entries: &[HistoryEntry]) -> AppResult<()> {
        // 紧凑 JSON:每执行一条都要整份重写,文件越小越快
        let json = serde_json::to_vec(entries).map_err(|e| {
            AppError::new(ErrorKind::Config, t!("core.err.serialize_history_failed"))
                .with_detail(e.to_string())
        })?;
        // SQL 文本可能含敏感字面量:仅本用户可读写
        crate::core::fsutil::write_private(&self.path, &json).map_err(|e| {
            AppError::new(ErrorKind::Config, t!("core.err.write_history_failed"))
                .with_detail(e.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 连着加很多条:返回的列表立即可见,写完后文件与内存一致;清空后旧内容不会被后台写回来。
    #[test]
    fn store_writes_in_background_and_clear_wins() {
        let (dir, _) = temp_repo("store");
        let repo = || HistoryRepo::new(&dir);
        let store = HistoryStore::default();
        for i in 0..250 {
            let list = store.append(repo(), entry(&format!("h{i}"), &format!("select {i}"), if i % 2 == 0 { "c1" } else { "c2" }));
            assert_eq!(list[0].id, format!("h{i}"));
        }
        store.flush();
        assert_eq!(repo().load(), store.list(&repo()));
        assert_eq!(repo().load().len(), MAX_ENTRIES);
        store.append(repo(), entry("last", "select x", "c1"));
        let rest = store.replace(&repo(), |e| e.retain(|e| e.conn_id != "c1")).unwrap();
        assert!(rest.iter().all(|e| e.conn_id == "c2") && !rest.is_empty());
        store.flush();
        assert_eq!(repo().load(), rest);
        // 文件被别的进程改过:重新读
        repo().save(&[entry("other", "select other process", "c9")]).unwrap();
        assert_eq!(store.append(repo(), entry("mine", "select 1", "c1")).len(), 2);
        drop(store);
        assert_eq!(repo().load()[1].id, "other");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn temp_repo(tag: &str) -> (PathBuf, HistoryRepo) {
        let dir = std::env::temp_dir().join(format!("datum-hist-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        (dir.clone(), HistoryRepo::new(&dir))
    }

    fn entry(id: &str, sql: &str, conn_id: &str) -> HistoryEntry {
        HistoryEntry {
            id: id.into(),
            sql: sql.into(),
            conn_id: conn_id.into(),
            kind: "pg".into(),
            conn_name: "local-pg".into(),
            executed_at: 1_700_000_000_000,
            elapsed_ms: 12,
            row_count: Some(3),
            affected: None,
            journal_id: None,
        }
    }

    #[test]
    fn load_missing_file_returns_empty() {
        let (_, repo) = temp_repo("missing");
        assert!(repo.load().is_empty());
    }

    #[test]
    fn load_corrupt_file_returns_empty() {
        let (dir, repo) = temp_repo("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("query_history.json"), b"{ not json").unwrap();
        assert!(repo.load().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn append_puts_newest_first() {
        let (dir, repo) = temp_repo("order");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        let list = repo.append(entry("b", "select 2", "c1")).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "b");
        assert_eq!(repo.load(), list);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn oversized_sql_is_not_recorded() {
        let (dir, repo) = temp_repo("big");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        let big = format!("select '{}'", "x".repeat(MAX_SQL_BYTES));
        let list = repo.append(entry("b", &big, "c1")).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(repo.load()[0].id, "a");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 连续重复(同 sql + connId):不新增,原地更新头部条目的执行信息,保留原 id。
    #[test]
    fn consecutive_duplicate_updates_head_in_place() {
        let (dir, repo) = temp_repo("dup");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        let mut dup = entry("b", "select 1", "c1");
        dup.executed_at = 1_700_000_099_000;
        dup.elapsed_ms = 99;
        dup.row_count = Some(7);
        let list = repo.append(dup).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "a");
        assert_eq!(list[0].executed_at, 1_700_000_099_000);
        assert_eq!(list[0].elapsed_ms, 99);
        assert_eq!(list[0].row_count, Some(7));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 同 sql 不同连接不算重复;穿插执行别的 SQL 后同 sql 也正常新增。
    #[test]
    fn non_consecutive_or_other_conn_not_deduped() {
        let (dir, repo) = temp_repo("nodedup");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        let list = repo.append(entry("b", "select 1", "c2")).unwrap();
        assert_eq!(list.len(), 2);
        repo.append(entry("c", "select 2", "c1")).unwrap();
        let list = repo.append(entry("d", "select 1", "c2")).unwrap();
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].id, "d");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn truncates_to_max_entries_dropping_oldest() {
        let (dir, repo) = temp_repo("trunc");
        for i in 0..=MAX_ENTRIES {
            repo.append(entry(&format!("id{i}"), &format!("select {i}"), "c1"))
                .unwrap();
        }
        let list = repo.load();
        assert_eq!(list.len(), MAX_ENTRIES);
        assert_eq!(list[0].id, format!("id{MAX_ENTRIES}"));
        assert_eq!(list.last().unwrap().id, "id1"); // id0 最旧,被丢弃
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clear_empties_history() {
        let (dir, repo) = temp_repo("clear");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        repo.clear().unwrap();
        assert!(repo.load().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 按连接清除:只删指定 connId 的条目,其他连接的历史原样保留。
    #[test]
    fn clear_conn_only_removes_matching_entries() {
        let (dir, repo) = temp_repo("clearconn");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        repo.append(entry("b", "select 2", "c2")).unwrap();
        repo.append(entry("c", "select 3", "c1")).unwrap();
        let rest = repo.clear_conn("c1").unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "b");
        assert_eq!(repo.load(), rest); // 落盘一致
        std::fs::remove_dir_all(&dir).ok();
    }

    /// SQL 文本可能含敏感字面量,收紧到仅本用户可读。
    #[cfg(unix)]
    #[test]
    fn saved_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, repo) = temp_repo("perm");
        repo.append(entry("a", "select 1", "c1")).unwrap();
        let mode = std::fs::metadata(dir.join("query_history.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 旧版本/手编字段缺失时不 panic,靠 default 补齐。
    #[test]
    fn partial_json_falls_back_to_defaults() {
        let e: HistoryEntry = serde_json::from_str(r#"{"sql":"select 1"}"#).unwrap();
        assert_eq!(e.sql, "select 1");
        assert!(e.conn_id.is_empty());
        assert_eq!(e.row_count, None);
    }
}
