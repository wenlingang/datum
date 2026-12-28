use crate::core::connection::SslMode;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::ssh::Target;
use redis::aio::MultiplexedConnection;
use redis::FromRedisValue;
use rust_i18n::t;
use serde::Serialize;
use std::collections::HashMap;
use tokio::sync::Mutex;

/// key 的值,统一成 列 + 行 的表格形态,前端按类型渲染。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyValue {
    pub key: String,
    pub key_type: String, // string/hash/list/set/zset/none
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// 元素太多只取了前 [`MAX_ELEMENTS`] 个
    #[serde(default)]
    pub truncated: bool,
    /// 有元素不是合法 UTF-8,显示的是替换过的文本:按显示的文本去改 / 删会对不上原值,界面据此只读
    #[serde(default)]
    pub binary: bool,
    /// 不是合法 UTF-8 的单元格的原始字节:`rows` 里是替换过的文本,查看时识别格式(MessagePack、gzip…)要用原始字节。
    /// 合法 UTF-8 的单元格不重复带,文本本身就能还原出原始字节
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw: Vec<RawCell>,
}

/// 一个单元格的原始字节(base64)。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RawCell {
    pub row: usize,
    pub col: usize,
    pub b64: String,
}

/// 字节转文本;不是合法 UTF-8 时用替换符,并把原始字节记进 `raw`。
pub(super) fn cell_text(b: Vec<u8>, row: usize, col: usize, raw: &mut Vec<RawCell>) -> String {
    use base64::Engine;
    match String::from_utf8(b) {
        Ok(s) => s,
        Err(e) => {
            let b = e.into_bytes();
            raw.push(RawCell { row, col, b64: base64::engine::general_purpose::STANDARD.encode(&b) });
            String::from_utf8_lossy(&b).into_owned()
        }
    }
}

/// 查看集合类 key 时最多取的元素数:大 key 一次全读会拖住实例,也撑爆界面。
pub const MAX_ELEMENTS: usize = 1000;
/// 字符串值最多读取的字节数。
const MAX_STRING_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyDetail {
    pub key: String,
    pub key_type: String,
    pub ttl: i64,  // -1 永不过期,-2 不存在
    pub size: i64, // 字符串长度 / 元素个数
}

#[derive(Default)]
pub struct RedisPool {
    conns: std::sync::Mutex<HashMap<String, MultiplexedConnection>>,
    /// 建连参数(集群分析时照着它连其余节点);经 SSH 隧道的连接没有(隧道只通当前节点)
    infos: std::sync::Mutex<HashMap<String, redis::ConnectionInfo>>,
    /// 各连接最近一次的分析(进行中或已结束)
    analyses: Mutex<HashMap<String, std::sync::Arc<super::analysis::Analysis>>>,
    /// 建实时会话专用连接的参数(与普通连接同一目标 / 认证 / TLS,含 SSH 隧道)
    live_params: std::sync::Mutex<HashMap<String, super::live::LiveParams>>,
    /// 实时会话(Pub/Sub、MONITOR),按会话 id
    lives: std::sync::Mutex<HashMap<String, std::sync::Arc<super::live::LiveSession>>>,
    /// 进行中的 Lua 脚本执行:执行 id → (连接 id, 任务)。放弃等待 / 断开连接时中止任务、关掉它的专用连接
    evals: std::sync::Mutex<HashMap<String, (String, tokio::task::AbortHandle)>>,
    /// 建连时所在的运行时:保存连接配置(同步调用)时要在后台停掉实时会话
    rt: std::sync::OnceLock<tokio::runtime::Handle>,
}

pub(super) fn qerr(e: redis::RedisError) -> AppError {
    AppError::new(ErrorKind::Query, t!("core.err.redis_command_failed")).with_detail(e.to_string())
}

/// 主连接(编辑器、key 浏览走的那条)上的错误:连接断了归「已断开」(之后一直如此,直到重新连接);
/// 命令超时只是这一次失败,不算断线。专用连接(集群分析、实时会话、EVAL)用 [`qerr`]。
pub(super) fn main_err(e: redis::RedisError) -> AppError {
    if e.is_timeout() {
        return AppError::new(ErrorKind::Query, t!("core.err.redis_timeout")).with_detail(e.to_string());
    }
    if e.is_connection_dropped() || e.is_io_error() {
        return AppError::connection_lost(e.to_string());
    }
    qerr(e)
}

/// 应用自己发到主连接上的命令最多等多久(命令控制台里用户输入的命令不受限)。
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// 集群里别的节点上的连接断了,不代表这个连接断了:降回普通错误。
fn on_node<T>(node: Option<&str>, r: AppResult<T>) -> AppResult<T> {
    match r {
        Err(e) if node.is_some() && e.kind == ErrorKind::ConnectionLost => {
            Err(AppError::new(ErrorKind::Query, t!("core.err.redis_command_failed")).with_detail(e.detail.unwrap_or(e.message)))
        }
        r => r,
    }
}

/// 用给定参数尝试建立一次连接以验证可达性与认证(不缓存)。
/// 构造连接串:redis://[user][:password]@host:port/db;加密用 rediss://。
/// Redis 无法在同一端口协商加密,「优先」等同不加密;「必须」用 rediss 且不校验证书(#insecure)。
pub fn build_url(host: &str, port: u16, user: &str, pass: &str, db: &str, ssl: SslMode) -> String {
    let dbn = db.trim().parse::<u8>().unwrap_or(0);
    let auth = if !user.is_empty() {
        format!("{user}:{pass}@")
    } else if !pass.is_empty() {
        format!(":{pass}@")
    } else {
        String::new()
    };
    match ssl {
        SslMode::Disable | SslMode::Prefer => format!("redis://{auth}{host}:{port}/{dbn}"),
        SslMode::Require => format!("rediss://{auth}{host}:{port}/{dbn}#insecure"),
        SslMode::VerifyFull => format!("rediss://{auth}{host}:{port}/{dbn}"),
    }
}

pub async fn test_connect(
    target: &Target,
    user: &str,
    pass: &str,
    db: &str,
    ssl: SslMode,
) -> AppResult<()> {
    let url = build_url(&target.host, target.port, user, pass, db, ssl);
    open_target(target, &url, ssl).await?;
    Ok(())
}

/// 按目标建连。经 SSH 通道时(不开本地端口)在通道上建多路复用连接,需要加密时自己在通道上做 TLS
/// (「校验证书」按数据库原主机名校验,「必须」只加密不校验)。走本地转发端口且要校验证书时同理:
/// redis 自己建的 TLS 只能按连接地址(127.0.0.1)校验主机名。
pub async fn open_target(target: &Target, url: &str, ssl: SslMode) -> AppResult<MultiplexedConnection> {
    let via_stream = matches!(target.via, Some(crate::ssh::Via::Stream(_)));
    if !via_stream && !(target.tunneled() && ssl == SslMode::VerifyFull) {
        return open(url).await;
    }
    crate::tls::install_default_provider();
    let info = redis::Client::open(url)
        .map_err(|e| {
            AppError::new(ErrorKind::Connection, t!("core.err.invalid_redis_url")).with_detail(e.to_string())
        })?
        .get_connection_info()
        .redis
        .clone();
    let failed = |e: String| {
        AppError::new(ErrorKind::Connection, t!("core.err.connect_failed", db = "Redis")).with_detail(e)
    };
    async fn over<S>(info: &redis::RedisConnectionInfo, stream: S, tls: Option<(&str, bool)>) -> Result<MultiplexedConnection, String>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        match tls {
            None => {
                let (con, driver) = MultiplexedConnection::new(info, stream).await.map_err(|e| e.to_string())?;
                tokio::spawn(driver);
                Ok(con)
            }
            Some((host, verify)) => {
                let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
                let tls = tokio_rustls::TlsConnector::from(std::sync::Arc::new(crate::tls::client_config(verify)))
                    .connect(name, stream)
                    .await
                    .map_err(|e| e.to_string())?;
                let (con, driver) = MultiplexedConnection::new(info, tls).await.map_err(|e| e.to_string())?;
                tokio::spawn(driver);
                Ok(con)
            }
        }
    }
    let tls = match ssl {
        SslMode::Disable | SslMode::Prefer => None,
        SslMode::Require => Some((target.tls_host.as_str(), false)),
        SslMode::VerifyFull => Some((target.tls_host.as_str(), true)),
    };
    let connect = async {
        match target.open_stream().await {
            Some(stream) => over(&info, stream.map_err(|e| e.display())?, tls).await,
            None => {
                let tcp = tokio::net::TcpStream::connect((target.host.as_str(), target.port)).await.map_err(|e| e.to_string())?;
                over(&info, tcp, tls).await
            }
        }
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Ok(r) => r.map_err(failed),
        Err(_) => Err(failed(t!("core.err.connect_timeout").to_string())),
    }
}

/// 握手 + 认证的总时限。rediss 连到明文端口时服务端不会回应 TLS 握手,不设时限会一直挂住。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn open(url: &str) -> AppResult<MultiplexedConnection> {
    crate::tls::install_default_provider();
    let client = redis::Client::open(url).map_err(|e| {
        AppError::new(ErrorKind::Connection, t!("core.err.invalid_redis_url"))
            .with_detail(e.to_string())
    })?;
    let failed = || {
        AppError::new(
            ErrorKind::Connection,
            t!("core.err.connect_failed", db = "Redis"),
        )
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, client.get_multiplexed_async_connection()).await {
        Ok(Ok(con)) => Ok(con),
        Ok(Err(e)) => Err(failed().with_detail(e.to_string())),
        Err(_) => Err(failed().with_detail(t!("core.err.connect_timeout").to_string())),
    }
}

/// 把任意 Redis 回复转成可读字符串(版本无关,基于 FromRedisValue)。
fn format_reply(v: &redis::Value) -> String {
    if let Ok(s) = String::from_redis_value(v) {
        return s;
    }
    if let Ok(bytes) = Vec::<u8>::from_redis_value(v) {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    if let Ok(list) = Vec::<Vec<u8>>::from_redis_value(v) {
        return list
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
    }
    format!("{:?}", v)
}

/// 读一个 key 的值,统一成表格。集合类最多取 [`MAX_ELEMENTS`] 个元素(hash / set 用 SCAN 分批取,
/// 不用 HGETALL / SMEMBERS 一次读完),字符串最多 1 MB;超出时 `truncated`。
async fn read_value(con: &mut MultiplexedConnection, key: &str) -> AppResult<KeyValue> {
    let t: String = redis::cmd("TYPE").arg(key).query_async(con).await.map_err(main_err)?;
    let max = MAX_ELEMENTS as i64;
    let mut truncated = false;
    // HSCAN / SSCAN 分批取到上限;返回的是扁平列表
    async fn scan_all(con: &mut MultiplexedConnection, cmd: &str, key: &str, cap: usize) -> AppResult<(Vec<Vec<u8>>, bool)> {
        let mut out = vec![];
        let mut cursor: u64 = 0;
        loop {
            let (next, batch): (u64, Vec<Vec<u8>>) = redis::cmd(cmd)
                .arg(key)
                .arg(cursor)
                .arg("COUNT")
                .arg(200)
                .query_async(con)
                .await
                .map_err(main_err)?;
            out.extend(batch);
            cursor = next;
            if out.len() >= cap {
                let more = cursor != 0 || out.len() > cap;
                out.truncate(cap);
                return Ok((out, more));
            }
            if cursor == 0 {
                return Ok((out, false));
            }
        }
    }
    // 各类型先取原始字节,最后统一转文本(顺带记下非 UTF-8 单元格的原始字节)
    let (columns, cells): (Vec<String>, Vec<Vec<Vec<u8>>>) = match t.as_str() {
        "string" => {
            let len: i64 = redis::cmd("STRLEN").arg(key).query_async(con).await.unwrap_or(0);
            let v: Option<Vec<u8>> = if len as usize > MAX_STRING_BYTES {
                truncated = true;
                redis::cmd("GETRANGE").arg(key).arg(0).arg(MAX_STRING_BYTES as i64 - 1).query_async(con).await.map_err(main_err)?
            } else {
                redis::cmd("GET").arg(key).query_async(con).await.map_err(main_err)?
            };
            (vec!["value".into()], vec![vec![v.unwrap_or_default()]])
        }
        "hash" => {
            let (flat, more) = scan_all(con, "HSCAN", key, MAX_ELEMENTS * 2).await?;
            truncated = more;
            (
                vec!["field".into(), "value".into()],
                flat.chunks(2).map(|p| vec![p[0].clone(), p.get(1).cloned().unwrap_or_default()]).collect(),
            )
        }
        "list" => {
            let len: i64 = redis::cmd("LLEN").arg(key).query_async(con).await.unwrap_or(0);
            truncated = len > max;
            let l: Vec<Vec<u8>> = redis::cmd("LRANGE").arg(key).arg(0).arg(max - 1).query_async(con).await.map_err(main_err)?;
            (
                vec!["index".into(), "value".into()],
                l.into_iter().enumerate().map(|(i, v)| vec![i.to_string().into_bytes(), v]).collect(),
            )
        }
        "set" => {
            let (members, more) = scan_all(con, "SSCAN", key, MAX_ELEMENTS).await?;
            truncated = more;
            (vec!["member".into()], members.into_iter().map(|m| vec![m]).collect())
        }
        "zset" => {
            let len: i64 = redis::cmd("ZCARD").arg(key).query_async(con).await.unwrap_or(0);
            truncated = len > max;
            let z: Vec<(Vec<u8>, String)> = redis::cmd("ZRANGE")
                .arg(key)
                .arg(0)
                .arg(max - 1)
                .arg("WITHSCORES")
                .query_async(con)
                .await
                .map_err(main_err)?;
            (vec!["member".into(), "score".into()], z.into_iter().map(|(m, sc)| vec![m, sc.into_bytes()]).collect())
        }
        // stream 不在这里读:按 ID 范围分页浏览,见 edit::stream_range
        _ => (vec![], vec![]),
    };
    let mut raw = vec![];
    let rows = cells
        .into_iter()
        .enumerate()
        .map(|(r, row)| row.into_iter().enumerate().map(|(c, b)| cell_text(b, r, c, &mut raw)).collect())
        .collect();
    Ok(KeyValue { key: key.into(), key_type: t, columns, rows, truncated, binary: !raw.is_empty(), raw })
}

async fn read_detail(con: &mut MultiplexedConnection, key: &str) -> AppResult<KeyDetail> {
    let t: String = redis::cmd("TYPE").arg(key).query_async(con).await.map_err(main_err)?;
    let ttl: i64 = redis::cmd("TTL").arg(key).query_async(con).await.map_err(main_err)?;
    let size_cmd = match t.as_str() {
        "string" => Some("STRLEN"),
        "hash" => Some("HLEN"),
        "list" => Some("LLEN"),
        "set" => Some("SCARD"),
        "zset" => Some("ZCARD"),
        "stream" => Some("XLEN"),
        _ => None,
    };
    let size: i64 = match size_cmd {
        Some(c) => redis::cmd(c).arg(key).query_async(con).await.unwrap_or(0),
        None => 0,
    };
    Ok(KeyDetail { key: key.into(), key_type: t, ttl, size })
}

impl RedisPool {
    pub async fn connect(&self, id: &str, url: &str) -> AppResult<()> {
        let con = open(url).await?;
        self.conns.lock().unwrap().insert(id.to_string(), con);
        self.remember_info(id, url, false).await;
        if let Some(p) = super::live::LiveParams::from_plain_url(url) {
            self.live_params.lock().unwrap().insert(id.to_string(), p);
        }
        Ok(())
    }

    /// 按连接地址建连(可能经 SSH 隧道,见 [`open_target`])。
    pub async fn connect_target(&self, id: &str, target: &Target, url: &str, ssl: SslMode) -> AppResult<()> {
        let con = open_target(target, url, ssl).await?;
        let _ = self.rt.set(tokio::runtime::Handle::current());
        self.conns.lock().unwrap().insert(id.to_string(), con);
        self.remember_info(id, url, target.tunneled()).await;
        if let Some(p) = super::live::LiveParams::from_url(target.clone(), url, ssl) {
            self.live_params.lock().unwrap().insert(id.to_string(), p);
        }
        Ok(())
    }

    async fn remember_info(&self, id: &str, url: &str, tunneled: bool) {
        let mut infos = self.infos.lock().unwrap();
        match redis::Client::open(url) {
            Ok(c) if !tunneled => {
                infos.insert(id.to_string(), c.get_connection_info().clone());
            }
            _ => {
                infos.remove(id);
            }
        }
    }

    /// 概览(INFO);`db` 为当前库号。
    pub async fn overview(&self, id: &str, db: u8) -> AppResult<super::analysis::Overview> {
        super::analysis::overview(&mut self.con(id).await?, db).await
    }

    /// 最近 `count` 条慢日志。
    pub async fn slowlog(&self, id: &str, count: u32) -> AppResult<Vec<super::analysis::SlowEntry>> {
        super::analysis::slowlog(&mut self.con(id).await?, count).await
    }

    /// 开始整库扫描分析(已有进行中的先取消)。多路复用连接:扫描与浏览、命令的请求交错进行,互不阻塞。
    pub async fn start_analysis(&self, id: &str) -> AppResult<()> {
        let con = self.con(id).await?;
        if let Some(old) = self.analyses.lock().await.remove(id) {
            old.cancel();
        }
        let base = self.infos.lock().unwrap().get(id).cloned();
        let a = super::analysis::start(con, base).await?;
        self.analyses.lock().await.insert(id.to_string(), a);
        Ok(())
    }

    /// 分析的当前汇总;没开始过为 None。
    pub async fn analysis_report(&self, id: &str) -> Option<super::analysis::Report> {
        self.analyses.lock().await.get(id).map(|a| a.report())
    }

    pub async fn cancel_analysis(&self, id: &str) {
        if let Some(a) = self.analyses.lock().await.get(id) {
            a.cancel();
        }
    }

    /// 分析排行榜里的 key 所在的连接:集群模式用扫描时连上的那个节点。
    async fn con_for(&self, id: &str, node: Option<&str>) -> AppResult<MultiplexedConnection> {
        match node {
            Some(addr) => self
                .analyses
                .lock()
                .await
                .get(id)
                .and_then(|a| a.node_con(addr))
                .ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.not_connected"))),
            None => self.con(id).await,
        }
    }

    /// 查看某个节点上的 key(集群分析的排行榜用;`node` 为 None 即当前连接)。
    pub async fn get_value_on(&self, id: &str, node: Option<&str>, key: &str) -> AppResult<KeyValue> {
        on_node(node, read_value(&mut self.con_for(id, node).await?, key).await)
    }

    /// 删除一个 key:优先 UNLINK(后台释放内存,大 key 不阻塞实例),老版本退回 DEL。返回删掉的个数。
    pub async fn delete_key(&self, id: &str, node: Option<&str>, key: &str) -> AppResult<i64> {
        on_node(node, self.delete_key_inner(id, node, key).await)
    }

    async fn delete_key_inner(&self, id: &str, node: Option<&str>, key: &str) -> AppResult<i64> {
        let mut con = self.con_for(id, node).await?;
        let n: i64 = match redis::cmd("UNLINK").arg(key).query_async(&mut con).await {
            Ok(n) => n,
            Err(e) if e.to_string().to_ascii_lowercase().contains("unknown command") => {
                redis::cmd("DEL").arg(key).query_async(&mut con).await.map_err(main_err)?
            }
            Err(e) => return Err(main_err(e)),
        };
        if let Some(a) = self.analyses.lock().await.get(id) {
            a.forget(key, node);
        }
        Ok(n)
    }

    /// MultiplexedConnection 可廉价 clone,克隆出来避免在 await 期间持锁。
    /// 应用自己发的命令带超时(超时只是这一次失败,见 [`main_err`])。
    async fn con(&self, id: &str) -> AppResult<MultiplexedConnection> {
        let mut con = self.con_untimed(id).await?;
        con.set_response_timeout(COMMAND_TIMEOUT);
        Ok(con)
    }

    /// 不设命令超时的克隆:命令控制台里用户输入的命令可能本来就要等(如 `BLPOP k 0`)。
    async fn con_untimed(&self, id: &str) -> AppResult<MultiplexedConnection> {
        self.conns
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.not_connected")))
    }

    /// 唤醒探测:主连接上 `PING`,超过 `PING_TIMEOUT` 没回应按断线处理。
    pub async fn ping(&self, id: &str) -> AppResult<crate::service::PingResult> {
        let mut con = self.con_untimed(id).await?;
        let cmd = redis::cmd("PING");
        let ping = cmd.query_async::<String>(&mut con);
        match tokio::time::timeout(crate::service::PING_TIMEOUT, ping).await {
            Ok(Ok(_)) => Ok(crate::service::PingResult::Ok),
            Ok(Err(e)) => Err(main_err(e)),
            Err(_) => Ok(crate::service::PingResult::Timeout),
        }
    }

    /// 断开:移除主连接与建连参数(断开后再用报「未连接」,而不是留着一条坏连接)。
    pub async fn disconnect(&self, id: &str) {
        self.detach(id);
    }

    /// 立即移除,名下的实时会话与脚本执行一并停掉(在后台退订、关连接)。
    pub(crate) fn detach(&self, id: &str) {
        self.abandon_evals(id);
        let lives = self.take_lives(id);
        if let Some(rt) = self.rt.get().filter(|_| !lives.is_empty()) {
            rt.spawn(async move {
                for s in lives {
                    s.stop().await;
                }
            });
        }
        self.conns.lock().unwrap().remove(id);
        self.infos.lock().unwrap().remove(id);
        self.live_params.lock().unwrap().remove(id);
    }

    /// 把 `from` 名下的连接与建连参数挪到 `to`(替换原有的);见 [`crate::service::connect`]。
    pub(crate) fn adopt(&self, from: &str, to: &str) {
        fn mv<T>(map: &std::sync::Mutex<HashMap<String, T>>, from: &str, to: &str) {
            let mut map = map.lock().unwrap();
            match map.remove(from) {
                Some(v) => map.insert(to.to_string(), v),
                None => map.remove(to),
            };
        }
        mv(&self.conns, from, to);
        mv(&self.infos, from, to);
        mv(&self.live_params, from, to);
    }

    /// SCAN 遍历匹配的 key,最多返回 2000 个(避免超大库卡死)。
    pub async fn scan(&self, id: &str, pattern: &str) -> AppResult<Vec<String>> {
        let mut con = self.con(id).await?;
        let mut cursor: u64 = 0;
        let mut keys: Vec<String> = vec![];
        let mut seen = 0usize;
        loop {
            // 按字节读:库里只要有一个非 UTF-8 的 key(如 Spring 默认的 JDK 序列化 key),
            // 按 String 解码整批都会失败、key 列表就打不开。界面和编辑都按文本 key 操作,
            // 非 UTF-8 的 key 不列出(有损解码出来的名字指不回原 key)。
            let (next, batch): (u64, Vec<Vec<u8>>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(500)
                .query_async(&mut con)
                .await
                .map_err(main_err)?;
            seen += batch.len();
            keys.extend(batch.into_iter().filter_map(|k| String::from_utf8(k).ok()));
            cursor = next;
            // 上限按扫到的 key 数算(含不列出的):全是二进制 key 的大库也不会把整个库扫一遍
            if cursor == 0 || seen >= 2000 {
                break;
            }
        }
        keys.sort();
        Ok(keys)
    }

    pub async fn get_value(&self, id: &str, key: &str) -> AppResult<KeyValue> {
        read_value(&mut self.con(id).await?, key).await
    }

    pub async fn key_detail(&self, id: &str, key: &str) -> AppResult<KeyDetail> {
        read_detail(&mut self.con(id).await?, key).await
    }

    /// 同 [`Self::key_detail`],集群模式下在 `node` 上读。
    pub async fn key_detail_on(&self, id: &str, node: Option<&str>, key: &str) -> AppResult<KeyDetail> {
        on_node(node, read_detail(&mut self.con_for(id, node).await?, key).await)
    }

    /// 元素级编辑(见 [`super::edit::KeyEdit`]);集群模式下在 key 所在的 `node` 上执行。
    pub async fn edit_key(&self, id: &str, node: Option<&str>, key: &str, edit: &super::edit::KeyEdit) -> AppResult<super::edit::EditResult> {
        on_node(node, super::edit::apply(&mut self.con_for(id, node).await?, key, edit).await)
    }

    /// 设置(`Some(秒)`)或移除(`None`)TTL。
    pub async fn set_ttl(&self, id: &str, node: Option<&str>, key: &str, seconds: Option<i64>) -> AppResult<()> {
        super::edit::set_ttl(&mut self.con_for(id, node).await?, key, seconds).await
    }

    /// 重命名(RENAMENX)。分析排行榜里的旧名一并拿掉。
    pub async fn rename_key(&self, id: &str, node: Option<&str>, key: &str, new_key: &str) -> AppResult<()> {
        super::edit::rename(&mut self.con_for(id, node).await?, key, new_key).await?;
        if let Some(a) = self.analyses.lock().await.get(id) {
            a.forget(key, node);
        }
        Ok(())
    }

    pub async fn create_key(&self, id: &str, node: Option<&str>, spec: &super::edit::NewKey) -> AppResult<()> {
        super::edit::create(&mut self.con_for(id, node).await?, spec).await
    }

    pub async fn stream_range(&self, id: &str, node: Option<&str>, key: &str, q: &super::edit::StreamRange) -> AppResult<super::edit::StreamPage> {
        super::edit::stream_range(&mut self.con_for(id, node).await?, key, q).await
    }

    pub async fn stream_groups(&self, id: &str, node: Option<&str>, key: &str) -> AppResult<Vec<super::edit::StreamGroup>> {
        super::edit::stream_groups(&mut self.con_for(id, node).await?, key).await
    }

    /// PUBLISH(走共享连接,发布不需要专用连接),返回收到的订阅者数。
    pub async fn publish(&self, id: &str, channel: &str, message: &str) -> AppResult<i64> {
        redis::cmd("PUBLISH").arg(channel).arg(message).query_async(&mut self.con(id).await?).await.map_err(main_err)
    }

    async fn live_params(&self, id: &str) -> AppResult<super::live::LiveParams> {
        self.live_params
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::new(ErrorKind::Connection, t!("core.err.not_connected")))
    }

    /// 登记新会话。会话数到上限时先清掉已结束的;仍满则拒绝(并关掉刚建的连接)。
    async fn add_live(&self, s: std::sync::Arc<super::live::LiveSession>) -> AppResult<String> {
        // 标准锁不能跨 await 拿着:登记完(或发现满了)就放开
        let added = {
            let mut lives = self.lives.lock().unwrap();
            if lives.len() >= super::live::MAX_SESSIONS {
                lives.retain(|_, x| x.running());
            }
            (lives.len() < super::live::MAX_SESSIONS).then(|| {
                let sid = uuid::Uuid::new_v4().to_string();
                lives.insert(sid.clone(), s.clone());
                sid
            })
        };
        match added {
            Some(sid) => Ok(sid),
            None => {
                s.stop().await;
                Err(AppError::new(ErrorKind::Connection, t!("core.err.redis_live_too_many", max = super::live::MAX_SESSIONS)))
            }
        }
    }

    /// 开始 Pub/Sub 会话(专用连接),返回会话 id。
    pub async fn start_pubsub(&self, id: &str, subs: Vec<super::live::Sub>, limits: super::live::Limits) -> AppResult<String> {
        let p = self.live_params(id).await?;
        let s = super::live::start_pubsub(id, &p, subs, limits).await?;
        self.add_live(s).await
    }

    /// 开始 MONITOR(专用连接,`secs` 秒后自动停止),返回会话 id。
    pub async fn start_monitor(&self, id: &str, secs: u64, filter: super::live::MonitorFilter, limits: super::live::Limits) -> AppResult<String> {
        let p = self.live_params(id).await?;
        let s = super::live::start_monitor(id, &p, secs, filter, limits).await?;
        self.add_live(s).await
    }

    pub async fn live(&self, sid: &str) -> AppResult<std::sync::Arc<super::live::LiveSession>> {
        self.lives
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .ok_or_else(|| AppError::new(ErrorKind::NotFound, t!("core.err.redis_live_ended")))
    }

    /// 停止一个会话(退订、关专用连接、结束后台任务);缓冲留着,界面还能看已收到的消息的详情。
    pub async fn stop_live(&self, sid: &str) {
        let s = self.lives.lock().unwrap().get(sid).cloned();
        if let Some(s) = s {
            s.stop().await;
        }
    }

    /// 停止并移除一个会话(关 tab、开始新会话时),缓冲随之释放;不存在也不报错。
    pub async fn close_live(&self, sid: &str) {
        let s = self.lives.lock().unwrap().remove(sid);
        if let Some(s) = s {
            s.stop().await;
        }
    }

    fn take_lives(&self, id: &str) -> Vec<std::sync::Arc<super::live::LiveSession>> {
        let mut lives = self.lives.lock().unwrap();
        let ids: Vec<String> = lives.iter().filter(|(_, s)| s.conn_id == id).map(|(k, _)| k.clone()).collect();
        ids.iter().filter_map(|k| lives.remove(k)).collect()
    }

    /// 断开连接时:停掉它名下的所有实时会话。
    pub async fn stop_lives(&self, id: &str) {
        for s in self.take_lives(id) {
            s.stop().await;
        }
    }

    /// 执行 Lua 脚本(EVAL,专用连接,见 [`super::lua`])。`run` 是界面给的执行 id,用于 [`Self::eval_abandon`]。
    pub async fn eval(&self, id: &str, run: &str, req: super::lua::EvalRequest) -> AppResult<super::lua::EvalOutcome> {
        let p = self.live_params(id).await?;
        let task = tokio::spawn(async move { super::lua::eval(&p, &req).await });
        self.evals.lock().unwrap().insert(run.to_string(), (id.to_string(), task.abort_handle()));
        let r = task.await;
        self.evals.lock().unwrap().remove(run);
        match r {
            Ok(x) => x,
            Err(e) if e.is_cancelled() => Err(AppError::new(ErrorKind::Query, t!("core.err.redis_eval_abandoned"))),
            Err(e) => Err(AppError::new(ErrorKind::Query, t!("core.err.redis_command_failed")).with_detail(e.to_string())),
        }
    }

    /// 放弃等待一次执行:关掉它的专用连接。服务器上的脚本不会因此停下(要停只能 SCRIPT KILL)。
    pub async fn eval_abandon(&self, run: &str) {
        if let Some((_, h)) = self.evals.lock().unwrap().remove(run) {
            h.abort();
        }
    }

    /// 断开连接时:放弃它名下所有进行中的执行。
    pub fn abandon_evals(&self, id: &str) {
        let mut evals = self.evals.lock().unwrap();
        evals.retain(|_, (conn, h)| {
            if conn == id {
                h.abort();
            }
            conn != id
        });
    }

    /// 是否集群模式(INFO cluster 的 cluster_enabled);读不到(禁用了 INFO 等)按非集群。
    pub async fn cluster_enabled(&self, id: &str) -> AppResult<bool> {
        let text: String = redis::cmd("INFO").arg("cluster").query_async(&mut self.con(id).await?).await.unwrap_or_default();
        Ok(text.lines().any(|l| l.trim() == "cluster_enabled:1"))
    }

    /// SCRIPT KILL(另开一条专用连接:EVAL 所在的连接正被脚本占着)。
    pub async fn script_kill(&self, id: &str) -> AppResult<super::lua::KillResult> {
        super::lua::script_kill(&self.live_params(id).await?).await
    }

    /// 执行任意命令(按空白拆分),返回可读文本。
    pub async fn exec(&self, id: &str, command: &str) -> AppResult<String> {
        let mut con = self.con_untimed(id).await?;
        let parts: Vec<&str> = command.split_whitespace().collect();
        if parts.is_empty() {
            return Ok(String::new());
        }
        if let Some(name) = session_command(&parts) {
            return Err(AppError::new(ErrorKind::Query, t!("core.err.redis_session_command", cmd = name)));
        }
        let mut cmd = redis::cmd(parts[0]);
        for a in &parts[1..] {
            cmd.arg(*a);
        }
        let val: redis::Value = cmd.query_async(&mut con).await.map_err(main_err)?;
        Ok(format_reply(&val))
    }
}

/// 会改变连接状态的命令:exec 走的是界面共用的多路复用连接,`SELECT 1` 之后 key 浏览、删除都会
/// 落到另一个库上(prod 确认框却仍写着 db0);MULTI 之后界面的每条命令都只回 QUEUED;
/// SUBSCRIBE / MONITOR / CLIENT REPLY 让连接不再正常应答。
fn session_command(parts: &[&str]) -> Option<String> {
    let name = parts.first()?.to_ascii_uppercase();
    const BLOCKED: &[&str] = &[
        "SELECT", "MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH", "SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE",
        "UNSUBSCRIBE", "PUNSUBSCRIBE", "SUNSUBSCRIBE", "MONITOR", "RESET", "QUIT", "AUTH", "HELLO", "READONLY",
        "READWRITE", "SYNC", "PSYNC",
    ];
    if BLOCKED.contains(&name.as_str()) {
        return Some(name);
    }
    let sub = parts.get(1).map(|s| s.to_ascii_uppercase());
    match (name.as_str(), sub.as_deref()) {
        ("CLIENT", Some(s @ ("REPLY" | "TRACKING" | "SETNAME" | "NO-EVICT" | "NO-TOUCH"))) => Some(format!("CLIENT {s}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_changing_commands_are_refused() {
        for cmd in ["select 1", "SELECT 0", "multi", "subscribe ch", "MONITOR", "client reply off", "Client Tracking on", "reset", "hello 3"] {
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            assert!(session_command(&parts).is_some(), "{cmd}");
        }
        for cmd in ["get k", "client list", "client kill id 1", "info", "scan 0", "publish ch x", "swapdb 0 1"] {
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            assert!(session_command(&parts).is_none(), "{cmd}");
        }
    }

    #[test]
    fn main_err_classifies() {
        let dropped = redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert_eq!(main_err(dropped).kind, ErrorKind::ConnectionLost);
        let timeout = redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
        assert_eq!(main_err(timeout).kind, ErrorKind::Query);
        let server = redis::RedisError::from((redis::ErrorKind::ResponseError, "WRONGTYPE"));
        assert_eq!(main_err(server).kind, ErrorKind::Query);
    }
    fn url() -> String {
        std::env::var("DBSTUDIO_TEST_REDIS").unwrap_or_else(|_| "redis://127.0.0.1:6379/0".into())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn scan_get_and_exec() {
        let pool = RedisPool::default();
        pool.connect("t", &url()).await.unwrap();
        // 自种数据(前缀避免与真实数据冲突)
        pool.exec("t", "SET dbstudio:greeting hello").await.unwrap();
        pool.exec("t", "HSET dbstudio:user name Alice age 30")
            .await
            .unwrap();

        let keys = pool.scan("t", "dbstudio:*").await.unwrap();
        assert!(keys.contains(&"dbstudio:greeting".to_string()));

        let v = pool.get_value("t", "dbstudio:greeting").await.unwrap();
        assert_eq!(v.key_type, "string");
        assert_eq!(v.rows[0][0], "hello");

        let h = pool.get_value("t", "dbstudio:user").await.unwrap();
        assert_eq!(h.key_type, "hash");
        assert!(h.rows.iter().any(|r| r[0] == "name" && r[1] == "Alice"));

        let d = pool.key_detail("t", "dbstudio:user").await.unwrap();
        assert_eq!(d.key_type, "hash");
        assert_eq!(d.size, 2);

        let pong = pool.exec("t", "PING").await.unwrap();
        assert_eq!(pong, "PONG");

        // 清理
        pool.exec("t", "DEL dbstudio:greeting dbstudio:user")
            .await
            .unwrap();
    }
}
