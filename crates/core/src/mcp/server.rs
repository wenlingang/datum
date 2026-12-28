//! MCP 的 Streamable HTTP 传输(只用到 POST + JSON 响应,不开 SSE 流)。
//!
//! 只绑 127.0.0.1;每个请求校验 `Authorization: Bearer <令牌>`、`Host`(防 DNS rebinding)
//! 与 `Origin`(浏览器网页的跨站请求一律拒绝)。一个 TCP 连接只处理一个请求,响应后关闭。

use super::tools::{self, Tools};
pub use super::tools::{ConfirmFuture, Confirmer, WriteRequest};
use crate::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// 同时处理的请求上限(本机客户端,够用即可)
const MAX_CONCURRENT: usize = 16;

pub struct Server {
    pub state: Arc<AppState>,
    pub token: String,
    pub port: u16,
    pub confirmer: Arc<dyn Confirmer>,
    /// 会话 id → 客户端名(握手时记下,确认框与日志显示)
    sessions: Mutex<HashMap<String, String>>,
    /// 已停(关掉开关、重置令牌):还没开始的请求与批量里剩下的调用一律拒绝
    stopped: AtomicBool,
}

/// 同一连接上的工具调用排队执行。跨服务实例共享:重启服务时旧服务还在跑的调用也要排在一起。
static LOCKS: LazyLock<tools::ConnLocks> = LazyLock::new(Mutex::default);

impl Server {
    pub fn new(state: Arc<AppState>, token: String, port: u16, confirmer: Arc<dyn Confirmer>) -> Arc<Self> {
        Arc::new(Self { state, token, port, confirmer, sessions: Mutex::default(), stopped: AtomicBool::new(false) })
    }

    /// 停用这个服务实例:之后到达的请求(含已连上、还在读请求的)与批量里尚未执行的调用都被拒绝;
    /// 正在执行的那一条跑完。接受循环由调用方中止。
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// 绑定 127.0.0.1:port。端口被占用等错误直接返回给界面。
    pub async fn bind(&self) -> std::io::Result<TcpListener> {
        TcpListener::bind(("127.0.0.1", self.port)).await
    }

    /// 接受连接直到任务被中止。已经进来的请求不随之中止(正在执行的写入要跑完并记日志,
    /// 只读会话的设置要恢复);还在等确认的请求由确认方在停服务时作废。
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                // 文件描述符用尽等持续性错误:稍等再接,别空转占满一个核
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            };
            let me = self.clone();
            let permits = permits.clone();
            tokio::spawn(async move {
                let _ = me.handle(stream, permits).await;
            });
        }
    }

    async fn handle(&self, mut stream: TcpStream, permits: Arc<tokio::sync::Semaphore>) -> std::io::Result<()> {
        let req = match tokio::time::timeout(std::time::Duration::from_secs(10), read_request(&mut stream)).await {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) | Err(_) => return respond(&mut stream, 400, &[], b"").await,
            Ok(Err(e)) => return Err(e),
        };
        // 读完请求再占名额:不发数据的连接占不住处理名额
        let Ok(_permit) = permits.acquire().await else { return Ok(()) };
        let (status, headers, body) = self.route(&req).await;
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        respond(&mut stream, status, &headers, &body).await
    }

    /// 处理一个 HTTP 请求,返回状态码、额外响应头与响应体。
    pub async fn route(&self, req: &Request) -> (u16, Vec<(String, String)>, Vec<u8>) {
        if self.is_stopped() {
            return (503, vec![], b"stopped".to_vec());
        }
        if !self.host_ok(req.header("host")) || !origin_ok(req.header("origin")) {
            return (403, vec![], b"forbidden".to_vec());
        }
        if req.path.split('?').next() != Some("/mcp") {
            return (404, vec![], b"not found".to_vec());
        }
        let authorized = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
            .is_some_and(|t| !self.token.is_empty() && eq_ct(t.trim().as_bytes(), self.token.as_bytes()));
        if !authorized {
            return (401, vec![("WWW-Authenticate".into(), "Bearer".into())], b"unauthorized".to_vec());
        }
        if req.method != "POST" {
            // 不提供服务端推送流;会话结束(DELETE)也无需处理
            return (405, vec![("Allow".into(), "POST".into())], vec![]);
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else {
            return json_response(200, vec![], &rpc_error(Value::Null, -32700, "parse error"));
        };
        let session = req.header("mcp-session-id").map(str::to_string);
        let mut extra = vec![];
        let reply = match msg {
            Value::Array(items) => {
                let mut out = vec![];
                for m in items {
                    if let Some(r) = self.dispatch(m, session.as_deref(), &mut extra).await {
                        out.push(r);
                    }
                }
                if out.is_empty() { None } else { Some(Value::Array(out)) }
            }
            m => self.dispatch(m, session.as_deref(), &mut extra).await,
        };
        match reply {
            Some(v) => json_response(200, extra, &v),
            // 只有通知 / 响应:202 无正文
            None => (202, extra, vec![]),
        }
    }

    fn host_ok(&self, host: Option<&str>) -> bool {
        let Some(host) = host else { return true };
        let port = self.port.to_string();
        let (name, p) = host.rsplit_once(':').unwrap_or((host, ""));
        matches!(name, "127.0.0.1" | "localhost" | "[::1]") && (p.is_empty() || p == port)
    }

    /// 处理一条 JSON-RPC 消息;通知返回 None。
    async fn dispatch(&self, msg: Value, session: Option<&str>, extra: &mut Vec<(String, String)>) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or_default().to_string();
        let id = id?; // 通知(没有 id)与客户端发来的响应都不用回
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        if self.is_stopped() {
            return Some(rpc_error(id, -32000, "the Datum MCP server was stopped"));
        }
        let result = match method.as_str() {
            "initialize" => {
                let client = params["clientInfo"]["name"].as_str().unwrap_or("MCP client").to_string();
                let sid = uuid::Uuid::new_v4().simple().to_string();
                self.sessions.lock().unwrap().insert(sid.clone(), client);
                extra.push(("Mcp-Session-Id".into(), sid));
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "datum", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Query the databases the user configured in Datum. Call list_connections first. \
                        Only connections the user shared are visible; writes may need the user's approval in Datum. \
                        Datum must be running.",
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools::specs() }),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default().to_string();
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let client = session
                    .and_then(|s| self.sessions.lock().unwrap().get(s).cloned())
                    .unwrap_or_else(|| "MCP client".into());
                let tools = Tools { state: &self.state, confirmer: self.confirmer.clone(), client, locks: &LOCKS, stopped: &self.stopped };
                let r = tools.call(&name, &args).await;
                json!({ "content": [{ "type": "text", "text": r.text }], "isError": r.is_error })
            }
            _ => return Some(rpc_error(id, -32601, &format!("method not found: {method}"))),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }
}

/// 浏览器发起的请求带 Origin:只放行本机页面(令牌仍要对)。命令行客户端不带 Origin。
fn origin_ok(origin: Option<&str>) -> bool {
    let Some(o) = origin else { return true };
    let rest = o.strip_prefix("http://").or_else(|| o.strip_prefix("https://"));
    let Some(rest) = rest else { return false };
    let host = rest.split('/').next().unwrap_or_default();
    let name = host.rsplit_once(':').map(|(n, _)| n).unwrap_or(host);
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

/// 常数时间比较(令牌)。
fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn json_response(status: u16, mut headers: Vec<(String, String)>, v: &Value) -> (u16, Vec<(String, String)>, Vec<u8>) {
    headers.push(("Content-Type".into(), "application/json".into()));
    (status, headers, serde_json::to_vec(v).unwrap_or_default())
}

/// 解析后的 HTTP 请求。
#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// 头名已转小写
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEADER {
            return Ok(None);
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let Some(mut req) = parse_head(&buf[..header_end]) else { return Ok(None) };
    let len: usize = req.header("content-length").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    if len > MAX_BODY || req.header("transfer-encoding").is_some() {
        return Ok(None);
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < len {
        let mut chunk = [0u8; 8192];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    req.body = body;
    Ok(Some(req))
}

fn parse_head(head: &[u8]) -> Option<Request> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Some(Request { method, path, headers, body: vec![] })
}

async fn respond(stream: &mut TcpStream, status: u16, headers: &[(&str, &str)], body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_and_host_checks() {
        assert!(origin_ok(None));
        assert!(origin_ok(Some("http://localhost:3000")));
        assert!(origin_ok(Some("http://127.0.0.1")));
        assert!(!origin_ok(Some("https://evil.example")));
        assert!(!origin_ok(Some("http://localhost.evil.example")));
        assert!(!origin_ok(Some("null")));
        struct No;
        impl Confirmer for No {
            fn confirm(&self, _: WriteRequest) -> ConfirmFuture {
                Box::pin(async { false })
            }
        }
        let dir = std::env::temp_dir().join(format!("datum-mcp-host-{}", uuid::Uuid::new_v4()));
        let s = Server::new(Arc::new(AppState::new(dir)), "t".into(), 47321, Arc::new(No));
        assert!(s.host_ok(Some("127.0.0.1:47321")));
        assert!(s.host_ok(Some("localhost:47321")));
        assert!(!s.host_ok(Some("attacker.example:47321")));
        assert!(!s.host_ok(Some("127.0.0.1:80")));
    }

    #[test]
    fn parses_request_head() {
        let r = parse_head(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:1\r\nAuthorization: Bearer x").unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/mcp"));
        assert_eq!(r.header("authorization"), Some("Bearer x"));
        assert!(eq_ct(b"abc", b"abc") && !eq_ct(b"abc", b"abd") && !eq_ct(b"ab", b"abc"));
    }
}
