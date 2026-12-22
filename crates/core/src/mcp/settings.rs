//! MCP 服务的全局设置(`mcp.json`):总开关、端口、访问令牌。

use crate::error::{AppError, AppResult, ErrorKind};
use crate::AppState;
use serde::{Deserialize, Serialize};

/// 默认端口:避开常见数据库与开发服务器端口。
pub const DEFAULT_PORT: u16 = 47321;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpSettings {
    /// 总开关,默认关闭
    pub enabled: bool,
    pub port: u16,
    /// 访问令牌;空表示还没生成
    pub token: String,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self { enabled: false, port: DEFAULT_PORT, token: String::new() }
    }
}

/// 新的随机令牌(两个 v4 UUID,共 244 位随机数)。
pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn path(state: &AppState) -> std::path::PathBuf {
    state.config_dir.join("mcp.json")
}

/// 读设置;文件不存在或损坏时取默认值。
pub fn load(state: &AppState) -> McpSettings {
    std::fs::read(path(state))
        .ok()
        .and_then(|b| serde_json::from_slice::<McpSettings>(&b).ok())
        .map(|mut s| {
            if s.port == 0 {
                s.port = DEFAULT_PORT;
            }
            s
        })
        .unwrap_or_default()
}

pub fn save(state: &AppState, s: &McpSettings) -> AppResult<()> {
    let _g = state.lock.lock().unwrap();
    std::fs::create_dir_all(&state.config_dir)
        .map_err(|e| AppError::new(ErrorKind::Config, e.to_string()))?;
    let bytes = serde_json::to_vec_pretty(s).map_err(|e| AppError::new(ErrorKind::Config, e.to_string()))?;
    let p = path(state);
    std::fs::write(&p, bytes).map_err(|e| AppError::new(ErrorKind::Config, e.to_string()))?;
    // 令牌只给本机用户读
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 打开或关闭总开关;第一次打开时生成令牌。
pub fn set_enabled(state: &AppState, enabled: bool) -> AppResult<McpSettings> {
    let mut s = load(state);
    s.enabled = enabled;
    if enabled && s.token.is_empty() {
        s.token = new_token();
    }
    save(state, &s)?;
    Ok(s)
}

/// 重置令牌:旧令牌立即失效(服务端按新令牌校验)。
pub fn reset_token(state: &AppState) -> AppResult<McpSettings> {
    let mut s = load(state);
    s.token = new_token();
    save(state, &s)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_off_and_token_generated_on_enable() {
        let dir = std::env::temp_dir().join(format!("datum-mcp-settings-{}", uuid::Uuid::new_v4()));
        let st = AppState::new(dir.clone());
        let s = load(&st);
        assert!(!s.enabled);
        assert_eq!(s.port, DEFAULT_PORT);
        assert!(s.token.is_empty());
        let on = set_enabled(&st, true).unwrap();
        assert!(on.enabled && on.token.len() == 64);
        assert_eq!(load(&st), on);
        let reset = reset_token(&st).unwrap();
        assert_ne!(reset.token, on.token);
        let off = set_enabled(&st, false).unwrap();
        assert!(!off.enabled);
        assert_eq!(off.token, reset.token);
        std::fs::remove_dir_all(dir).ok();
    }
}
