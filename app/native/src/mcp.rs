//! MCP 服务的开关与写确认:服务本身在 datum-core(`mcp::Server`),这里负责
//! 启停、把等待确认的写语句转给界面,并把用户的选择送回去。

use crate::runtime::{err, json, state};
use datum_core::mcp::{self, ConfirmFuture, Confirmer, WriteRequest};
use nsh_core::JsonValue;
use nsh_core::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// 用户多久没处理就当作拒绝。
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// 正在跑的服务(停止用)与最近一次启动失败的原因。
static SERVER: Mutex<Option<(tokio::task::AbortHandle, Arc<mcp::Server>)>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);
/// 界面的订阅:等待确认的写语句发到这里。
static UI: Mutex<Option<mpsc::UnboundedSender<JsonValue>>> = Mutex::new(None);
/// 等待用户选择的写语句:请求 id → 回传通道。
static PENDING: Mutex<Option<HashMap<String, oneshot::Sender<bool>>>> = Mutex::new(None);
/// 服务的代次:每次停服务加一。旧服务收进来的请求(还没走到确认、或正在等确认)一律按拒绝处理,
/// 关掉开关、重置令牌之后不会再弹出旧请求的确认框,也不会因为晚到的点击而执行。
static GENERATION: AtomicU64 = AtomicU64::new(0);

struct UiConfirmer {
    generation: u64,
}

impl UiConfirmer {
    fn current(&self) -> bool {
        GENERATION.load(Ordering::SeqCst) == self.generation
    }
}

impl Confirmer for UiConfirmer {
    fn confirm(&self, req: WriteRequest) -> ConfirmFuture {
        let generation = self.generation;
        let current = move || GENERATION.load(Ordering::SeqCst) == generation;
        if !self.current() {
            return Box::pin(async { false });
        }
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            let id = req.id.clone();
            let Ok(payload) = serde_json::to_value(&req) else { return false };
            {
                // 与 stop_server 的清空互斥:登记时服务已停就不再登记
                let mut pending = PENDING.lock().unwrap();
                if !current() {
                    return false;
                }
                pending.get_or_insert_with(HashMap::new).insert(id.clone(), tx);
            }
            let sent = UI.lock().unwrap().as_ref().is_some_and(|ui| ui.send(payload).is_ok());
            let approved = sent && matches!(tokio::time::timeout(CONFIRM_TIMEOUT, rx).await, Ok(Ok(true)));
            if let Some(p) = PENDING.lock().unwrap().as_mut() {
                p.remove(&id);
            }
            approved && current()
        })
    }
}

/// 停掉服务:不再接受新请求;还在等确认的写语句一律按拒绝作废,并通知界面撤下确认框。
/// 已经批准、正在执行的写入让它跑完(记日志与撤销信息)。
fn stop_server() {
    if let Some((h, server)) = SERVER.lock().unwrap().take() {
        server.stop();
        h.abort();
    }
    let pending: Vec<_> = {
        let mut p = PENDING.lock().unwrap();
        GENERATION.fetch_add(1, Ordering::SeqCst);
        p.as_mut().map(|p| p.drain().collect()).unwrap_or_default()
    };
    for (id, tx) in pending {
        let _ = tx.send(false);
        if let Some(ui) = UI.lock().unwrap().as_ref() {
            let _ = ui.send(serde_json::json!({ "id": id, "cancelled": true }));
        }
    }
}

/// 启停互斥:界面启动时的 on_request 与设置页的开关可能同时触发,避免两次绑定抢端口。
static APPLY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 按设置启停服务:开着就用当前端口与令牌重启,关着就停。
async fn apply() {
    let _one_at_a_time = APPLY.lock().await;
    stop_server();
    let st = state();
    let s = mcp::settings::load(&st);
    *LAST_ERROR.lock().unwrap() = None;
    if !s.enabled || s.token.is_empty() {
        return;
    }
    let confirmer = UiConfirmer { generation: GENERATION.load(Ordering::SeqCst) };
    let server = mcp::Server::new(st, s.token, s.port, Arc::new(confirmer));
    let bound = background(async move {
        // 刚停掉的旧服务可能还没释放端口:稍等重试几次
        let mut last = None;
        for _ in 0..10 {
            match server.bind().await {
                Ok(l) => return Ok((server, l)),
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(last.map(|e| e.to_string()).unwrap_or_default())
    })
    .await;
    match bound {
        Ok(Ok((server, listener))) => {
            let task = background(server.clone().serve(listener));
            *SERVER.lock().unwrap() = Some((task.abort_handle(), server));
        }
        Ok(Err(e)) => *LAST_ERROR.lock().unwrap() = Some(e),
        Err(e) => *LAST_ERROR.lock().unwrap() = Some(e.to_string()),
    }
}

fn status_json() -> Result<JsonValue, String> {
    let s = mcp::settings::load(&state());
    json(serde_json::json!({
        "enabled": s.enabled,
        "port": s.port,
        "token": s.token,
        "running": SERVER.lock().unwrap().is_some(),
        "error": LAST_ERROR.lock().unwrap().clone(),
    }))
}

/// MCP 服务:让 Claude Code、Cursor 用这里配好的连接查库。
#[module]
pub struct Mcp;

#[module]
impl Mcp {
    /// `{ enabled, port, token, running, error }`
    pub fn status() -> Result<JsonValue, String> {
        status_json()
    }

    /// 打开 / 关闭总开关(第一次打开时生成令牌),随即启停服务。
    pub async fn set_enabled(enabled: bool) -> Result<JsonValue, String> {
        mcp::settings::set_enabled(&state(), enabled).map_err(err)?;
        apply().await;
        status_json()
    }

    /// 重置令牌:旧令牌立即失效(服务用新令牌重启)。
    pub async fn reset_token() -> Result<JsonValue, String> {
        mcp::settings::reset_token(&state()).map_err(err)?;
        apply().await;
        status_json()
    }

    /// 界面启动时调用一次:按设置启动服务,并持续收到等待确认的写语句
    /// `{ id, client, connId, connName, env, kind, sql, risks: [{ level, kind }], affected }`;
    /// 服务停掉时,还没处理的请求会再发一次 `{ id, cancelled: true }`,界面据此撤下。
    /// 用 `respond(id, approved)` 回复;60 秒没回复按拒绝处理。
    pub async fn on_request(#[args(event)] on_request: Callback<JsonValue>) -> Result<(), String> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        *UI.lock().unwrap() = Some(tx);
        apply().await;
        while let Some(req) = rx.recv().await {
            on_request.post(req);
        }
        Ok(())
    }

    /// 用户对一条写语句的选择。
    pub fn respond(id: String, approved: bool) {
        if let Some(tx) = PENDING.lock().unwrap().as_mut().and_then(|p| p.remove(&id)) {
            let _ = tx.send(approved);
        }
    }
}
