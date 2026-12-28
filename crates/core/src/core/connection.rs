use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum DbKind {
    Pg,
    Mysql,
    Redis,
    Sqlite,
}

impl DbKind {
    pub const ALL: [DbKind; 4] = [DbKind::Pg, DbKind::Mysql, DbKind::Sqlite, DbKind::Redis];

    /// 认得的类型名(配置文件里的 `kind`)。
    pub fn is_known(kind: &str) -> bool {
        Self::ALL.iter().any(|k| serde_json::to_value(k).ok().and_then(|v| v.as_str().map(|s| s == kind)) == Some(true))
    }

    /// 展示名(状态栏、类型选择)。
    pub fn label(&self) -> &'static str {
        match self {
            DbKind::Pg => "PostgreSQL",
            DbKind::Mysql => "MySQL",
            DbKind::Sqlite => "SQLite",
            DbKind::Redis => "Redis",
        }
    }

    /// 连接串预览的 scheme。
    pub fn scheme(&self) -> &'static str {
        match self {
            DbKind::Pg => "postgresql",
            DbKind::Mysql => "mysql",
            DbKind::Sqlite => "sqlite",
            DbKind::Redis => "redis",
        }
    }

    /// SQL 编辑器能力:关键字大写、SQL 补全、AI 对话、导入 / 导出 SQL、ERD。
    pub fn supports_sql(&self) -> bool {
        matches!(self, DbKind::Pg | DbKind::Mysql | DbKind::Sqlite)
    }

    /// 是否加载列 schema(补全与 AI 上下文)。
    pub fn has_columns(&self) -> bool {
        self.supports_sql()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Env {
    Local,
    Staging,
    Prod,
}

impl Env {
    pub const ALL: [Env; 3] = [Env::Local, Env::Staging, Env::Prod];

    /// 仅 Local 把密码明文存本地;其余走钥匙串。
    pub fn stores_password_in_plaintext(&self) -> bool {
        matches!(self, Env::Local)
    }
}

/// 网络连接的加密方式(PG / MySQL / Redis;SQLite 是本地文件,不涉及)。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum SslMode {
    /// 不加密
    Disable,
    /// 服务器支持就加密,不支持退回明文;不校验证书(与 libpq 的 prefer 一致)。
    /// Redis 无法在同一端口协商加密,此档等同不加密。
    #[default]
    Prefer,
    /// 必须加密,不校验证书(防窃听,不防中间人)
    Require,
    /// 必须加密,并用系统证书库校验证书与主机名
    VerifyFull,
}

impl SslMode {
    pub const ALL: [SslMode; 4] = [Self::Disable, Self::Prefer, Self::Require, Self::VerifyFull];
}

/// 外部 AI 客户端(Claude Code、Cursor 等)经 MCP 访问这个连接的档位。旧配置没有这一项时为「关闭」。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum McpAccess {
    /// 不对 MCP 可见
    #[default]
    Off,
    /// 只能查表结构和执行只读语句
    ReadOnly,
    /// 可以写,每条写语句都要在 datum 里确认
    ConfirmWrite,
    /// 可以写且不用确认:只有本地库能用,其他环境按「逐条确认」处理
    AutoWrite,
}

impl McpAccess {
    pub const ALL: [McpAccess; 4] = [Self::Off, Self::ReadOnly, Self::ConfirmWrite, Self::AutoWrite];

    /// 结合连接环境的实际档位:免确认写只给本地库,其他环境降为逐条确认。
    pub fn effective(self, env: Env) -> McpAccess {
        match (self, env) {
            (McpAccess::AutoWrite, Env::Local) => McpAccess::AutoWrite,
            (McpAccess::AutoWrite, _) => McpAccess::ConfirmWrite,
            (a, _) => a,
        }
    }

    pub fn can_write(self) -> bool {
        matches!(self, McpAccess::ConfirmWrite | McpAccess::AutoWrite)
    }

    pub fn label(self) -> &'static str {
        match self {
            McpAccess::Off => "off",
            McpAccess::ReadOnly => "read-only",
            McpAccess::ConfirmWrite => "read-write (each write confirmed by the user)",
            McpAccess::AutoWrite => "read-write",
        }
    }
}

/// SSH 跳板机的认证方式。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum SshAuth {
    #[default]
    Password,
    /// 私钥文件,`secret` 为可选的密码短语
    Key,
    /// 系统的 ssh-agent(Unix 的 SSH_AUTH_SOCK;Windows 的 OpenSSH agent / Pageant)
    Agent,
}

/// 经 SSH 跳板机转发到数据库(PG / MySQL / Redis)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SshTunnel {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub auth: SshAuth,
    /// 仅私钥认证:私钥文件路径;空则依次尝试 ~/.ssh/id_ed25519、id_ecdsa、id_rsa
    #[serde(default)]
    pub key_path: String,
    /// SSH 密码或私钥密码短语,规则同数据库密码:仅 Local 明文存这里,其余在钥匙串。
    /// 前端保存时:Some 为新值,None 为保留原值;返回给前端时永远是 None。
    #[serde(default)]
    pub secret: Option<String>,
    /// 先经过的跳板(OpenSSH 的 ProxyJump 写法:`[user@]host[:port]`,逗号分隔依次经过);
    /// 空则看 `~/.ssh/config` 里这台主机的 ProxyJump
    #[serde(default)]
    pub proxy_jump: String,
}

impl SshTunnel {
    /// 是否同一跳板机与身份(不比较密钥本身)。
    pub fn same_endpoint(&self, other: &SshTunnel) -> bool {
        self.host == other.host
            && self.port == other.port
            && self.user == other.user
            && self.auth == other.auth
            && self.key_path == other.key_path
            && self.proxy_jump == other.proxy_jump
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    pub env: Env,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    /// 仅当 env == Local 时这里才有明文密码;否则为 None(密码在钥匙串)。
    #[serde(default)]
    pub plaintext_password: Option<String>,
    /// 仅 SQLite 使用:数据库文件的绝对路径。其他类型为 None。
    #[serde(default)]
    pub file_path: Option<String>,
    /// 加密方式;旧配置没有这一项时取默认的「优先」
    #[serde(default)]
    pub ssl_mode: SslMode,
    /// 经 SSH 隧道连接;None 为直连。SQLite 忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshTunnel>,
    /// MCP 访问档位(默认关闭)
    #[serde(default)]
    pub mcp_access: McpAccess,
}

impl Connection {
    /// 建连用的参数是否相同(不比较密码);名称、颜色、环境、MCP 档位不影响会话。
    /// 界面侧 `app/store/conns.ts` 的 `sameSession` 要保持一致。
    pub fn same_session(&self, other: &Connection) -> bool {
        self.kind == other.kind
            && self.host == other.host
            && self.port == other.port
            && self.user == other.user
            && self.database == other.database
            && self.file_path == other.file_path
            && self.ssl_mode == other.ssl_mode
            && match (&self.ssh, &other.ssh) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_endpoint(b),
                _ => false,
            }
    }
}

impl Connection {
    /// 需要走的 SSH 隧道(SQLite 不走)。
    pub fn tunnel(&self) -> Option<&SshTunnel> {
        match self.kind {
            DbKind::Pg | DbKind::Mysql | DbKind::Redis => self.ssh.as_ref(),
            DbKind::Sqlite => None,
        }
    }

    pub fn env_label(&self) -> &'static str {
        match self.env {
            Env::Local => "local",
            Env::Staging => "staging",
            Env::Prod => "prod",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_stores_plaintext_other_envs_do_not() {
        assert!(Env::Local.stores_password_in_plaintext());
        assert!(!Env::Staging.stores_password_in_plaintext());
        assert!(!Env::Prod.stores_password_in_plaintext());
    }
    #[test]
    fn roundtrips_json() {
        let c = Connection {
            id: "c1".into(),
            name: "prod-pg".into(),
            kind: DbKind::Pg,
            env: Env::Prod,
            host: "db.example.com".into(),
            port: 5432,
            user: "app".into(),
            database: "appdb".into(),
            plaintext_password: None,
            file_path: None,
            ssl_mode: Default::default(),
            mcp_access: Default::default(),
            ssh: None,
        };
        let json = serde_json::to_string(&c).unwrap();
        let back: Connection = serde_json::from_str(&json).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn deserializes_mysql_kind_from_frontend_json() {
        // 保存连接时前端传来的 JSON 形态;kind 缺少 Mysql 变体曾导致反序列化失败
        let json = r#"{"id":"c2","name":"local-mysql","kind":"mysql","env":"local",
            "host":"127.0.0.1","port":3306,"user":"root","database":"test"}"#;
        let c: Connection = serde_json::from_str(json).unwrap();
        assert_eq!(c.kind, DbKind::Mysql);
        assert!(serde_json::to_string(&c)
            .unwrap()
            .contains(r#""kind":"mysql""#));
    }

    #[test]
    fn mcp_access_defaults_off_and_auto_write_is_local_only() {
        let json = r#"{"id":"c1","name":"n","kind":"pg","env":"prod","host":"h","port":5432,"user":"u","database":"d"}"#;
        let c: Connection = serde_json::from_str(json).unwrap();
        assert_eq!(c.mcp_access, McpAccess::Off);
        let c: Connection = serde_json::from_str(&json.replace("\"database\":\"d\"", "\"database\":\"d\",\"mcpAccess\":\"autoWrite\"")).unwrap();
        assert_eq!(c.mcp_access, McpAccess::AutoWrite);
        assert_eq!(McpAccess::AutoWrite.effective(Env::Prod), McpAccess::ConfirmWrite);
        assert_eq!(McpAccess::AutoWrite.effective(Env::Staging), McpAccess::ConfirmWrite);
        assert_eq!(McpAccess::AutoWrite.effective(Env::Local), McpAccess::AutoWrite);
        for env in Env::ALL {
            assert_eq!(McpAccess::Off.effective(env), McpAccess::Off);
            assert_eq!(McpAccess::ReadOnly.effective(env), McpAccess::ReadOnly);
            assert!(!McpAccess::ReadOnly.effective(env).can_write());
        }
    }

    #[test]
    fn capability_truth_table() {
        use DbKind::*;
        for (k, sql, cols) in [(Pg, true, true), (Mysql, true, true), (Sqlite, true, true), (Redis, false, false)] {
            assert_eq!(k.supports_sql(), sql, "{k:?} supports_sql");
            assert_eq!(k.has_columns(), cols, "{k:?} has_columns");
        }
        assert_eq!(DbKind::ALL.len(), 4);
        assert!(DbKind::is_known("pg") && DbKind::is_known("redis") && !DbKind::is_known("cassandra"));
    }

    /// 旧配置里已不用的字段(如 uri、authSource)不影响读取。
    #[test]
    fn old_config_with_retired_fields_deserializes() {
        let json = r#"{"id":"c1","name":"n","kind":"pg","env":"local","host":"h","port":5432,"user":"u","database":"d","uri":null,"authSource":"admin"}"#;
        let c: Connection = serde_json::from_str(json).unwrap();
        assert_eq!(c.kind, DbKind::Pg);
    }
}
