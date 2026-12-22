//! MCP 服务:让 Claude Code、Cursor 等外部 AI 客户端用 datum 里配好的连接查库。
//!
//! - 服务只绑 127.0.0.1,每个请求都要带访问令牌(见 [`settings`]);
//! - 每个连接单独设档位([`McpAccess`]),默认关闭,对 MCP 不可见;
//! - 读:复用 AI 助手的只读工具(静态判定 + 数据库只读会话 + 敏感列遮罩),PG 走辅助会话;
//! - 写:单条语句,标风险、预估影响行数,除本地库的「免确认」外都要用户在 datum 里点「执行」,
//!   执行后写进操作日志(来源 `mcp`),能抓快照的可以撤销。

pub mod server;
pub mod settings;
pub mod tools;

pub use server::Server;
pub use tools::{ConfirmFuture, Confirmer, WriteRequest};
pub use settings::McpSettings;

pub use crate::core::connection::McpAccess;
