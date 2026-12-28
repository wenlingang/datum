//! AI 相关命令:配置读写、状态、测试、模型列表、知识库与流式对话。
//!
//! 与 update.rs 一致用 `Result<_, String>` 返回用户可读错误;
//! 配置读写走 AppState.config_dir 下的 ai_settings.json。

use crate::ai::chat::{self, ChatEvent, ChatMessage};
use crate::ai::provider;
use crate::ai::settings::{AiSettings, AiSettingsRepo, ProviderConfig};
use crate::commands::AppState;
use rust_i18n::t;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiStatus {
    /// 当前能否发起对话;false 时 error 给出引导文案。
    pub ready: bool,
    pub model: Option<String>,
    pub error: Option<String>,
}

fn repo(state: &AppState) -> AiSettingsRepo {
    AiSettingsRepo::new(&state.config_dir)
}

pub fn ai_status(state: &AppState) -> AiStatus {
    status_of(&repo(state).load())
}

pub fn status_of(settings: &AiSettings) -> AiStatus {
    let resolved = provider::resolve(settings);
    AiStatus {
        ready: resolved.is_ok(),
        model: resolved.as_ref().ok().map(|p| p.model.clone()),
        error: resolved.err(),
    }
}

pub fn ai_get_settings(state: &AppState) -> AiSettings {
    repo(state).load()
}

pub fn ai_save_settings(state: &AppState, settings: &AiSettings) -> Result<(), String> {
    let _g = state.lock.lock().unwrap();
    repo(state).save(settings)
}

/// 设置页「测试」:用表单里当前填的服务商(未必已保存)+ 指定模型发一句话验证可用性。
pub async fn ai_test_config(provider: ProviderConfig, model: String) -> Result<(), String> {
    let ep = provider::build(&provider, &model)?;
    chat::test_connection(&ep).await
}

/// 拉取服务商的模型列表(设置页「获取模型」)。
pub async fn ai_list_models(provider: ProviderConfig) -> Result<Vec<String>, String> {
    let ep = provider::build_for_listing(&provider)?;
    chat::list_models(&ep).await
}

/// 知识库文档大小上限:超出会把整份指南塞进每次请求的 system prompt,
/// 明显失衡的量(如误选了一个大文件)先挡掉,而不是静默截断产生半份指南。
const KNOWLEDGE_MAX_BYTES: u64 = 300 * 1024;

/// 内置默认知识库:编译期打进二进制,不依赖任何本地文件路径,换机器/换用户都自带。
/// 源文件维护在 docs/database-guidelines.md,改动后重新编译即生效。
/// 英文界面用英文版 docs/database-guidelines.en.md;简体/繁体界面都用中文版。
const DEFAULT_KNOWLEDGE_ZH: &str = include_str!("../../../../docs/database-guidelines.md");
const DEFAULT_KNOWLEDGE_EN: &str = include_str!("../../../../docs/database-guidelines.en.md");

/// 按 locale 选内置知识库正文:中文(zh-CN / zh-TW / zh-*)→ 中文版,其余 → 英文版。
fn default_knowledge_content(locale: &str) -> &'static str {
    if locale.to_ascii_lowercase().starts_with("zh") {
        DEFAULT_KNOWLEDGE_ZH
    } else {
        DEFAULT_KNOWLEDGE_EN
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDoc {
    pub name: String,
    pub content: String,
    /// 配置了自定义文件但读取失败时说明原因;此时 name/content 已回退为内置默认,
    /// 不会让对话因为一个坏路径直接不可用。
    pub warning: Option<String>,
}

fn default_knowledge() -> KnowledgeDoc {
    KnowledgeDoc {
        name: t!("ai.knowledge.default_name").to_string(),
        content: default_knowledge_content(&rust_i18n::locale()).to_string(),
        warning: None,
    }
}

fn read_custom_knowledge(path: &str) -> Result<String, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| t!("ai.err.read_file", error = e).to_string())?;
    if meta.len() > KNOWLEDGE_MAX_BYTES {
        return Err(t!(
            "ai.err.file_too_large",
            size = format!("{:.1}", meta.len() as f64 / 1024.0),
            max = KNOWLEDGE_MAX_BYTES / 1024
        )
        .to_string());
    }
    std::fs::read_to_string(path).map_err(|e| t!("ai.err.read_file_utf8", error = e).to_string())
}

/// 返回当前生效的知识库文档:未配置自定义文件 → 内置默认;配置了 → 现读现取
/// (不缓存,文档更新后下一次对话立即生效);自定义文件读取失败 → 回退内置默认并带上 warning。
pub fn ai_read_knowledge(state: &AppState) -> KnowledgeDoc {
    let settings = repo(state).load();
    let path = settings.knowledge_path.trim();
    if path.is_empty() {
        return default_knowledge();
    }
    match read_custom_knowledge(path) {
        Ok(content) => {
            let name = if settings.knowledge_name.trim().is_empty() {
                path.to_string()
            } else {
                settings.knowledge_name.clone()
            };
            KnowledgeDoc {
                name,
                content,
                warning: None,
            }
        }
        Err(e) => KnowledgeDoc {
            warning: Some(t!("ai.err.knowledge_fallback", error = e).to_string()),
            ..default_knowledge()
        },
    }
}

/// 流式对话:前端传全量 messages(含 system),增量经 Channel 回推。
pub async fn ai_chat(
    state: &AppState,
    messages: Vec<ChatMessage>,
    on_event: impl Fn(ChatEvent) + Send + Sync,
) -> Result<(), String> {
    let settings = repo(state).load();
    let ep = provider::resolve(&settings)?;
    if let Err(e) = chat::stream_chat(&ep, &messages, &on_event).await {
        // 错误同时走 Channel(流中断场景前端只盯着 Channel)与返回值。
        on_event(ChatEvent::Error { message: e.clone() });
        return Err(e);
    }
    Ok(())
}

/// 能否把连接 `conn_id` 里的数据(查询结果、样例行)发给 AI:生产库要在设置里允许;
/// 读不到连接配置时按生产库处理。
pub fn data_allowed(state: &AppState, settings: &crate::ai::settings::AiSettings, conn_id: &str) -> bool {
    if settings.allow_prod_data {
        return true;
    }
    crate::core::repository::ConnectionRepo::new(&state.config_dir)
        .load()
        .map(|cs| cs.iter().any(|c| c.id == conn_id && c.env != crate::core::connection::Env::Prod))
        .unwrap_or(false)
}

/// 一句话筛选:生产库未允许发数据时丢掉样例行,只按列名与类型翻译;
/// 允许时样例行里的敏感列先遮罩(`table` 为表浏览的表名,手动覆盖按它匹配)。
pub async fn ai_nl_filter(
    state: &AppState,
    conn_id: &str,
    table: Option<&str>,
    question: &str,
    columns: &[crate::ai::nl_filter::ColumnInfo],
    samples: Vec<Vec<Option<String>>>,
) -> Result<crate::ai::nl_filter::NlFilter, String> {
    let samples = nl_samples(state, conn_id, table, columns, samples);
    crate::ai::nl_filter::translate(state, question, columns, &samples).await
}

/// 一句话筛选实际发出的样例行(拆出来便于测试):不允许发数据 → 空;否则遮罩敏感列。
pub fn nl_samples(
    state: &AppState,
    conn_id: &str,
    table: Option<&str>,
    columns: &[crate::ai::nl_filter::ColumnInfo],
    mut samples: Vec<Vec<Option<String>>>,
) -> Vec<Vec<Option<String>>> {
    if !data_allowed(state, &repo(state).load(), conn_id) {
        return vec![];
    }
    let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    crate::mask::policy(state, conn_id).mask_result(table, &names, &mut samples);
    samples
}

/// 界面发来的一条对话消息:正文,或按顺序排列的文字段与结果表(执行结果、工具查询结果)。
/// 结果表由 core 渲染成文本:不允许发数据时丢掉,允许时先遮罩敏感列——历史里的数据行同样受保护。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub parts: Vec<WirePart>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum WirePart {
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        /// 没带上的行数(只带前几行)
        #[serde(default)]
        more: usize,
        /// 产生这份结果的 SQL(手动覆盖按来源表匹配)
        #[serde(default)]
        sql: Option<String>,
    },
    Text {
        text: String,
        /// `text` 里原样带着的数据库报错(可能含数据值),发出前去掉其中的值
        #[serde(default)]
        errors: Vec<WireError>,
    },
}

/// 一条执行报错与产生它的 SQL。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct WireError {
    pub text: String,
    pub sql: String,
}

/// 把界面发来的对话渲染成发给服务商的消息。`conn_id`:对话绑定的连接(决定能否发数据、怎么遮罩);
/// 没有连接时结果表一律不发。
pub fn render_history(state: &AppState, conn_id: Option<&str>, wire: Vec<WireMessage>) -> Vec<ChatMessage> {
    let allow = conn_id.is_some_and(|id| data_allowed(state, &repo(state).load(), id));
    let policy = match conn_id {
        Some(id) if allow => crate::mask::policy(state, id),
        _ => crate::mask::Policy::off(),
    };
    wire.into_iter()
        .map(|m| {
            if m.parts.is_empty() {
                return ChatMessage { role: m.role, content: m.content };
            }
            let mut out: Vec<String> = vec![];
            for p in m.parts {
                match p {
                    // 和 run_query 的报错一致:遮罩开着、或这个库不允许发数据时去掉报错里的值
                    WirePart::Text { mut text, errors } => {
                        if !allow || policy.enabled {
                            for e in errors.iter().filter(|e| !e.text.is_empty()) {
                                text = text.replace(&e.text, &crate::ai::db_tools::redact_error(&e.text, &e.sql));
                            }
                        }
                        out.push(text)
                    }
                    WirePart::Table { .. } if !allow => {}
                    WirePart::Table { columns, mut rows, more, sql } => {
                        let table = sql.as_deref().and_then(crate::mask::source_table);
                        let plan = policy.plan_sql(sql.as_deref(), table.as_deref(), &columns, &rows);
                        crate::mask::apply_plan(&plan, &mut rows);
                        let mut lines = vec![columns.join("\t")];
                        lines.extend(rows.iter().map(|r| {
                            r.iter().map(|v| v.as_deref().unwrap_or("NULL")).collect::<Vec<_>>().join("\t")
                        }));
                        if more > 0 {
                            lines.push(format!("… {more} more"));
                        }
                        out.push(lines.join("\n"));
                    }
                }
            }
            ChatMessage { role: m.role, content: out.join("\n") }
        })
        .collect()
}

/// 带工具的对话:模型可自行列表、看表结构、跑只读查询(在 `id` 这个连接上),
/// 直到给出回答。事件依次推给 `on_event`;出错时同时推 Error 并返回。
pub async fn ai_agent_chat(
    state: &AppState,
    kind: crate::core::connection::DbKind,
    id: String,
    messages: Vec<ChatMessage>,
    cancel: crate::ai::agent::Cancel,
    on_event: impl Fn(crate::ai::agent::AgentEvent) + Send + Sync,
) -> Result<(), String> {
    use crate::ai::agent::{self, AgentEvent};
    let mut messages = messages;
    // 工具规则追加到 system prompt 末尾(没有 system 就新加一条)
    let rules = crate::ai::prompt::agent_rules();
    match messages.iter_mut().find(|m| m.role == "system") {
        Some(m) => m.content = format!("{}\n\n{rules}", m.content),
        None => messages.insert(0, ChatMessage { role: "system".into(), content: rules }),
    }
    let settings = repo(state).load();
    let ep = provider::resolve(&settings)?;
    // 生产库默认不让 AI 读数据(查询结果会发给服务商):只给表结构类工具,并告诉模型
    let allow_data = data_allowed(state, &settings, &id);
    if !allow_data {
        if let Some(m) = messages.iter_mut().find(|m| m.role == "system") {
            m.content.push_str(&format!("\n{}", crate::ai::prompt::prod_data_off_rule()));
        }
    }
    let tools = crate::ai::db_tools::specs_for(allow_data);
    let runner = crate::ai::db_tools::DbTools { state, kind, id, allow_data, aux_session: false };
    if let Err(e) = agent::run(&ep, &messages, &tools, &runner, &cancel, &on_event).await {
        on_event(AgentEvent::Error { message: e.clone() });
        return Err(e);
    }
    Ok(())
}
