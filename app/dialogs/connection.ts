// 连接表单的纯逻辑:草稿 ↔ Connection、按类型填默认值、连接串预览、保存前校验。
// 对应 GPUI 版 dialogs/connection_form.rs 里不涉及界面的部分。

import { t } from "nsh/i18n";
import { type Connection, type DbKind, type Env, KIND_SCHEME, type McpAccess, type SshAuth, type SslMode } from "../lib/types";

/** 表单草稿:输入框里的原文(端口也是文本)。 */
export interface ConnDraft {
  kind: DbKind;
  env: Env;
  ssl: SslMode;
  name: string;
  host: string;
  port: string;
  user: string;
  password: string;
  database: string;
  filePath: string;
  /** SSH 隧道(SQLite 不适用) */
  ssh: boolean;
  sshHost: string;
  sshPort: string;
  sshUser: string;
  sshAuth: SshAuth;
  sshKeyPath: string;
  /** SSH 密码或私钥密码短语;编辑时留空 = 沿用已保存的 */
  sshSecret: string;
  /** 先经过的跳板(ProxyJump 写法) */
  sshProxyJump: string;
  /** MCP 访问档位 */
  mcpAccess: McpAccess;
  /** 切换类型时记下离开的那个类型填的值,切回来原样恢复 */
  memo?: Partial<Record<DbKind, KindFields>>;
  /** 切到 SQLite(只能是本地)之前选的环境 */
  netEnv?: Env;
}

type KindFields = Pick<ConnDraft, "port" | "user" | "database">;

const NO_SSH = {
  ssh: false,
  sshHost: "",
  sshPort: "22",
  sshUser: "",
  sshAuth: "password" as SshAuth,
  sshKeyPath: "",
  sshSecret: "",
  sshProxyJump: "",
};

/** 新建时的初始值(PostgreSQL 本地库)。 */
export function emptyDraft(): ConnDraft {
  return {
    kind: "pg",
    env: "local",
    ssl: "prefer",
    name: "",
    host: "127.0.0.1",
    port: "5432",
    user: "postgres",
    password: "",
    database: "postgres",
    filePath: "",
    ...NO_SSH,
    mcpAccess: "off",
  };
}

/** 已有连接 → 草稿。`database` 给定时预填库名(切库后编辑)。 */
export function draftFrom(conn: Connection | undefined, database?: string): ConnDraft {
  if (!conn) {
    const d = emptyDraft();
    return database ? { ...d, database } : d;
  }
  const db = database ?? conn.database;
  return {
    kind: conn.kind,
    env: conn.env,
    ssl: conn.sslMode,
    name: conn.name,
    host: conn.host,
    port: conn.port === 0 ? "" : String(conn.port),
    user: conn.user,
    password: "",
    database: db,
    filePath: conn.filePath ?? "",
    mcpAccess: mcpAccessFor(conn.mcpAccess ?? "off", conn.env),
    ...(conn.ssh
      ? {
          ssh: true,
          sshHost: conn.ssh.host,
          sshPort: conn.ssh.port === 0 ? "" : String(conn.ssh.port),
          sshUser: conn.ssh.user,
          sshAuth: conn.ssh.auth,
          sshKeyPath: conn.ssh.keyPath,
          sshSecret: "",
          sshProxyJump: conn.ssh.proxyJump ?? "",
        }
      : NO_SSH),
  };
}

/** SSL 的默认档:staging / prod 上的 PG、MySQL 默认校验证书(防中间人;「优先」在握手失败时会退回明文),
 *  本地库用「优先」。Redis 不能在同一端口协商加密,保持「优先」(即不加密),由用户按实例选择。 */
export function defaultSsl(kind: DbKind, env: Env): SslMode {
  return env !== "local" && (kind === "pg" || kind === "mysql") ? "verifyFull" : "prefer";
}

/** 切换环境 / 类型后的草稿:用户没手动选过 SSL 时跟着换成该组合的默认档。 */
export function withSslDefault(d: ConnDraft, sslTouched: boolean): ConnDraft {
  return sslTouched || d.kind === "sqlite" ? d : { ...d, ssl: defaultSsl(d.kind, d.env) };
}

/** 「可写(免确认)」只给本地库:换到 staging / prod 时退回「可写(逐条确认)」。 */
export function mcpAccessFor(access: McpAccess, env: Env): McpAccess {
  return access === "autoWrite" && env !== "local" ? "confirmWrite" : access;
}

/** 各类型的惯用默认值:切换类型时填入,也用作占位符和预览的兜底。 */
export const KIND_DEFAULTS: Record<Exclude<DbKind, "sqlite">, { port: string; user: string; database: string }> = {
  pg: { port: "5432", user: "postgres", database: "postgres" },
  mysql: { port: "3306", user: "root", database: "" },
  redis: { port: "6379", user: "", database: "0" },
};

/** 某类型的默认值(SQLite 没有网络参数,返回空串)。 */
export function kindDefaults(kind: DbKind): { port: string; user: string; database: string } {
  return kind === "sqlite" ? { port: "", user: "", database: "" } : KIND_DEFAULTS[kind];
}

/** 切换类型:切回填过的类型时恢复原来的值;没填过的按类型填惯用默认值,用户改过的端口、用户、库名保留
 *  (SQLite 只能是本地,切走再切回来环境也恢复)。Redis 保留已填的用户名,库名只认数字。 */
export function withKind(d: ConnDraft, kind: DbKind): ConnDraft {
  if (kind === d.kind) return d;
  const memo = { ...d.memo, [d.kind]: { port: d.port, user: d.user, database: d.database } };
  if (kind === "sqlite") return { ...d, kind, env: "local", memo, netEnv: d.env };
  const env = d.kind === "sqlite" ? (d.netEnv ?? d.env) : d.env;
  const back = memo[kind];
  if (back) return { ...d, kind, env, memo, ...back };
  const def = KIND_DEFAULTS[kind];
  const pick = (f: keyof KindFields) =>
    d[f].trim() === "" || Object.values(KIND_DEFAULTS).some((x) => x[f] === d[f]) ? def[f] : d[f];
  const keepDb = kind === "redis" ? /^\d+$/.test(d.database.trim()) : d.kind !== "redis";
  return {
    ...d,
    kind,
    env,
    memo,
    port: pick("port"),
    user: kind === "redis" ? d.user : pick("user"),
    database: keepDb ? pick("database") : def.database,
  };
}

/** 影响「能不能连上」的字段:改了其中任何一个,之前的测试结果就作废。 */
const TESTED: readonly (keyof ConnDraft)[] = [
  "kind", "ssl", "host", "port", "user", "password", "database", "filePath",
  "ssh", "sshHost", "sshPort", "sshUser", "sshAuth", "sshKeyPath", "sshSecret", "sshProxyJump",
];

export const testOutdated = (prev: ConnDraft, next: ConnDraft): boolean => TESTED.some((k) => prev[k] !== next[k]);

/** 端口文本 → 端口号;留空 = 0(按类型默认端口),非法也是 0 —— 保存前由 [`fieldErrors`] 拦下。 */
const parsePort = (v: string): number => {
  const s = v.trim();
  if (!/^\d+$/.test(s)) return 0;
  const port = Number(s);
  return port >= 1 && port <= 65535 ? port : 0;
};

/** 端口文本的校验:留空可以(用默认端口),否则必须是 1–65535 的整数。 */
function portError(v: string): string | null {
  const s = v.trim();
  if (s === "") return null;
  return parsePort(s) === 0 ? t("conn_form.port_invalid") : null;
}

/** 可单独校验的字段。 */
export type ConnField = "host" | "port" | "filePath" | "sshHost" | "sshPort";

/** 逐字段校验:返回有问题的字段及给用户看的一行提示;全部通过返回空对象。 */
export function fieldErrors(d: ConnDraft): Partial<Record<ConnField, string>> {
  const out: Partial<Record<ConnField, string>> = {};
  if (d.kind === "sqlite") {
    if (!d.filePath.trim()) out.filePath = t("conn_form.file_required");
    return out;
  }
  if (!d.host.trim()) out.host = t("conn_form.host_required");
  const port = portError(d.port);
  if (port) out.port = port;
  if (d.ssh) {
    if (!d.sshHost.trim()) out.sshHost = t("conn_form.ssh_host_required");
    const sshPort = portError(d.sshPort);
    if (sshPort) out.sshPort = sshPort;
  }
  return out;
}

/** 名称留空时的自动名:SQLite 取文件名,其余取「主机/库」(没有库就只用主机)。 */
export function autoName(d: ConnDraft): string {
  if (d.kind === "sqlite") {
    const path = d.filePath.trim();
    return path.split(/[\\/]/).pop() || path;
  }
  const host = d.host.trim();
  const db = d.database.trim();
  return db ? `${host}/${db}` : host;
}

/** 草稿 → 连接。SSH 的 `secret` 留 null,由 [`connectionAndPassword`] 按是否沿用填写。 */
export function buildConnection(d: ConnDraft, id: string): Connection {
  const sqlite = d.kind === "sqlite";
  return {
    id,
    name: d.name.trim(),
    kind: d.kind,
    env: d.env,
    host: sqlite ? "" : d.host.trim(),
    port: sqlite ? 0 : parsePort(d.port),
    user: sqlite ? "" : d.user.trim(),
    database: sqlite ? "" : d.database.trim(),
    plaintextPassword: null,
    filePath: sqlite ? d.filePath.trim() : null,
    sslMode: d.ssl,
    mcpAccess: mcpAccessFor(d.mcpAccess, d.env),
    ssh:
      sqlite || !d.ssh
        ? null
        : {
            host: d.sshHost.trim(),
            port: d.sshPort.trim() === "" ? 22 : parsePort(d.sshPort),
            user: d.sshUser.trim(),
            auth: d.sshAuth,
            keyPath: d.sshAuth === "key" ? d.sshKeyPath.trim() : "",
            secret: null,
            proxyJump: d.sshProxyJump.trim(),
          },
  };
}

/** 表单当前对应的 (连接, 密码)。密码 null 表示编辑时沿用已存的。 */
export function connectionAndPassword(
  d: ConnDraft,
  id: string,
  editing: boolean,
): { conn: Connection; password: string | null } {
  const conn = buildConnection(d, id);
  // SSH 密钥同理:编辑时留空 = 沿用已保存的;agent 认证不需要
  if (conn.ssh) {
    conn.ssh.secret = conn.ssh.auth === "agent" ? "" : editing && d.sshSecret === "" ? null : d.sshSecret;
  }
  // 编辑时密码留空 = 不修改;新建时留空 = 无密码
  return { conn, password: editing && d.password === "" ? null : d.password };
}

/** 保存前校验:返回给用户看的错误,通过返回 null。 */
export function validate(conn: Connection): string | null {
  if (!conn.name) return t("conn_form.name_required");
  if (conn.kind === "sqlite" && !conn.filePath) return t("conn_form.file_required");
  if (conn.ssh && !conn.ssh.host) return t("conn_form.ssh_host_required");
  return null;
}

const or = (v: string, d: string) => (v.trim() === "" ? d : v);

const SSL_QUERY: Record<SslMode, string> = {
  disable: "?sslmode=disable",
  prefer: "?sslmode=prefer",
  require: "?sslmode=require",
  verifyFull: "?sslmode=verify-full",
};

/** 连接串预览(密码以圆点掩码)。 */
export function previewString(d: ConnDraft, hide = false): string {
  // 演示模式(hide):主机、端口、用户名、文件路径换成占位
  const h = (s: string) => (hide && s ? "•••" : s);
  if (d.kind === "sqlite") return `sqlite://${d.filePath === "" ? t("conn_form.file_preview") : h(d.filePath)}`;
  const def = kindDefaults(d.kind);
  const host = h(or(d.host, "127.0.0.1"));
  const user = h(or(d.user, def.user));
  const db = or(d.database, def.database).trim();
  const auth = d.password === "" ? (user ? `${user}@` : "") : `${user}:••••@`;
  const port = d.port.trim() === "" ? "" : `:${h(d.port.trim())}`;
  const redis = d.kind === "redis";
  const scheme = redis && (d.ssl === "require" || d.ssl === "verifyFull") ? "rediss" : KIND_SCHEME[d.kind];
  const query = redis ? "" : SSL_QUERY[d.ssl];
  const jump = d.ssh && d.sshProxyJump.trim() ? ` ⇢ ${h(d.sshProxyJump.trim())}` : "";
  const sshUser = d.sshUser.trim() ? `${h(d.sshUser.trim())}@` : "";
  const via = d.ssh ? `${jump}  ⇢ ssh ${sshUser}${h(or(d.sshHost, "?"))}:${h(or(d.sshPort, "22"))}` : "";
  return `${scheme}://${auth}${host}${port}/${db}${query}${via}`;
}

/** SSL 档位的展示名。 */
export function sslLabel(m: SslMode): string {
  switch (m) {
    case "disable":
      return t("conn_form.ssl_disable");
    case "prefer":
      return t("conn_form.ssl_prefer");
    case "require":
      return t("conn_form.ssl_require");
    case "verifyFull":
      return t("conn_form.ssl_verify_full");
  }
}

/** 主机名 / 库名里像生产环境的词:prod、production、prd 作为独立片段(以 `.` `-` `_` 分隔)。 */
const PROD_TOKEN = /(^|[.\-_])(prod|production|prd)([.\-_]|$)/i;

/** 环境没选 prod,但主机、库名或连接名看起来像生产库:表单在环境控件下提醒确认(不拦保存)。 */
export function looksLikeProd(d: ConnDraft): boolean {
  if (d.kind === "sqlite" || d.env === "prod") return false;
  return [d.host, d.database, d.name].some((v) => PROD_TOKEN.test(v.trim()));
}

/** 测试连接失败的类别;`other` 只显示原始报错。 */
export type TestFailure = "auth" | "network" | "timeout" | "other";

/** 认证失败:PG 28P01 / 28000(密码错、pg_hba 不放行、角色不存在),MySQL 1045,Redis WRONGPASS / NOAUTH,SSH 认证失败。 */
const AUTH_PATTERNS = [
  /password authentication failed/i,
  /\b28P01\b/,
  // 28000 / 1045 只认带上下文的写法,免得把端口号之类误判成认证失败
  /\(28000\)|SQLSTATE\W*28000\b/i,
  /no pg_hba\.conf entry/i,
  /role "[^"]*" does not exist/i,
  /access denied for user/i,
  /\b(error|code)\W*1045\b/i,
  /\bWRONGPASS\b/,
  /\bNOAUTH\b/,
  /invalid (username-)?password/i,
  /authentication (failed|required)/i,
  /认证失败/,
  /認證失敗/,
];

/** 超时:后端的握手 / SSH 超时(本地化文案)、驱动的 timed out,以及表单自己的 10 秒兜底。 */
const TIMEOUT_PATTERNS = [/timed out/i, /\btimeout\b/i, /超时/, /逾時/];

/** 网络不通:拒绝连接、路由不可达、DNS 解析失败、连不上 SSH 跳板机。 */
const NETWORK_PATTERNS = [
  /connection refused/i,
  /no route to host/i,
  /network is unreachable/i,
  /host is unreachable/i,
  /failed to lookup address/i,
  /nodename nor servname/i,
  /name or service not known/i,
  /could not resolve/i,
  /\bdns\b/i,
  /could not connect to the SSH server/i,
  /无法连接 SSH 跳板机/,
  /無法連線 SSH 跳板機/,
];

/** 按报错原文归类测试连接的失败原因(认证 → 超时 → 网络,都不像就是 other)。 */
export function classifyTestError(raw: string): TestFailure {
  if (AUTH_PATTERNS.some((p) => p.test(raw))) return "auth";
  if (TIMEOUT_PATTERNS.some((p) => p.test(raw))) return "timeout";
  if (NETWORK_PATTERNS.some((p) => p.test(raw))) return "network";
  return "other";
}

/** 失败类别的一行说明(加粗显示在原始报错上方);`other` 没有说明。 */
export function testFailureTitle(kind: TestFailure): string | null {
  switch (kind) {
    case "auth":
      return t("conn_form.test_failed_auth");
    case "network":
      return t("conn_form.test_failed_network");
    case "timeout":
      return t("conn_form.test_failed_timeout");
    case "other":
      return null;
  }
}
