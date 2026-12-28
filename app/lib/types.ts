// 跨原生边界的数据形状:与 datum-core 的 serde(camelCase)输出一一对应。
// 原生模块返回的是 `unknown`,经 lib/native.ts 的封装断言成这里的类型。

export type DbKind = "pg" | "mysql" | "redis" | "sqlite";
export type Env = "local" | "staging" | "prod";
export type SslMode = "disable" | "prefer" | "require" | "verifyFull";

/** 支持的连接类型(新建连接的类型菜单顺序)。 */
export const DB_KINDS: DbKind[] = ["pg", "mysql", "sqlite", "redis"];
export const ENVS: Env[] = ["local", "staging", "prod"];
export const SSL_MODES: SslMode[] = ["disable", "prefer", "require", "verifyFull"];

/** 连接对 MCP 客户端(Claude Code、Cursor 等)开放的档位;缺省为 "off"。"autoWrite" 只给 env=local。 */
export type McpAccess = "off" | "readOnly" | "confirmWrite" | "autoWrite";
export const MCP_ACCESSES: McpAccess[] = ["off", "readOnly", "confirmWrite", "autoWrite"];

export const KIND_LABEL: Record<DbKind, string> = {
  pg: "PostgreSQL",
  mysql: "MySQL",
  sqlite: "SQLite",
  redis: "Redis",
};

export const KIND_SCHEME: Record<DbKind, string> = {
  pg: "postgresql",
  mysql: "mysql",
  sqlite: "sqlite",
  redis: "redis",
};

/** 关系库:支持 SQL、有列信息。 */
export const supportsSql = (k: DbKind) => k === "pg" || k === "mysql" || k === "sqlite";

/** 能停止正在执行的语句(PG 取消会话上的语句、MySQL KILL QUERY、SQLite 中断)。 */
export const supportsCancel = (k: DbKind) => supportsSql(k);

export interface Connection {
  id: string;
  name: string;
  kind: DbKind;
  env: Env;
  host: string;
  port: number;
  user: string;
  database: string;
  plaintextPassword?: string | null;
  filePath?: string | null;
  sslMode: SslMode;
  /** 经 SSH 跳板机连接;缺省 / null 为直连 */
  ssh?: SshTunnel | null;
  /** MCP 访问档位;缺省为 "off" */
  mcpAccess?: McpAccess;
}

export type SshAuth = "password" | "key" | "agent";
export const SSH_AUTHS: SshAuth[] = ["password", "key", "agent"];

export interface SshTunnel {
  host: string;
  port: number;
  user: string;
  auth: SshAuth;
  /** 私钥路径;空则用 ~/.ssh 下的默认私钥 */
  keyPath: string;
  /** SSH 密码 / 私钥密码短语:保存时 null 为沿用原值;从 core 读回来的永远是 null */
  secret?: string | null;
  /** 先经过的跳板(ProxyJump 写法);空则按 ~/.ssh/config */
  proxyJump?: string;
}

export interface HistoryEntry {
  id: string;
  sql: string;
  connId: string;
  kind: string;
  connName: string;
  /** Unix 毫秒 */
  executedAt: number;
  elapsedMs: number;
  rowCount?: number | null;
  affected?: number | null;
  /** 写语句在写操作记录里的那一条(重启后从历史撤销靠它找回撤销数据) */
  journalId?: string | null;
}

export interface QueryResult {
  columns: string[];
  rows: (string | null)[][];
  affected?: number | null;
}

export interface ColumnInfo {
  name: string;
  dataType: string;
  default?: string | null;
  comment?: string | null;
  notNull: boolean;
  isPk: boolean;
}

export interface IndexInfo {
  name: string;
  columns: string;
  isPrimary: boolean;
  isUnique: boolean;
}

export interface TableDetail {
  columns: ColumnInfo[];
  indexes: IndexInfo[];
}

export interface ColumnBrief {
  name: string;
  dataType: string;
}

/** 表名 → 列 */
export type ColumnsByTable = Record<string, ColumnBrief[]>;

// ---------- ER 图(datum-core erd / schema)

export interface ErdSchema {
  fks: ForeignKey[];
  pkByTable: Record<string, string[]>;
}

export interface ErdColumn {
  name: string;
  dataType: string;
  isPk: boolean;
  isFk: boolean;
}

export interface ErdNode {
  table: string;
  /** 可见列(折叠时只含键列) */
  columns: ErdColumn[];
  collapsed: boolean;
  /** 未显示的列数(尾行「+N 个字段」) */
  hiddenCount: number;
  isFocus: boolean;
  /** 估算的绘制尺寸(点) */
  w: number;
  h: number;
}

export interface ErdEdge {
  id: string;
  /** 引用方表 */
  source: string;
  /** 被引用表 */
  target: string;
  /** "col → refCol",复合外键多行 */
  label: string;
  inferred: boolean;
}

export interface ErdGraph {
  nodes: ErdNode[];
  edges: ErdEdge[];
  /** 参与构图的外键(含推断),搜索按约束名匹配用 */
  fks: ForeignKey[];
}

export interface ErdBuildOptions {
  focus?: string | null;
  collapsed?: Record<string, boolean>;
  full?: Record<string, boolean>;
  inferred?: boolean;
}

/** 一行的全部主键列:[列名, 值](联合主键有多项) */
export type RowKey = [string, string][];

export interface CellEdit {
  table: string;
  pk: RowKey;
  column: string;
  /** 新值;`null` 写成 SQL NULL */
  newValue: string | null;
}

export interface RowDelete {
  table: string;
  pk: RowKey;
}

export interface RiskFinding {
  sql: string;
  level: "danger" | "warning";
  kind: string;
  object?: string | null;
  /** MySQL:改表结构的语句,执行前评估锁表与重建风险 */
  schemaChange?: boolean;
  /** MySQL:只因改表结构才列出(本身不算破坏性);非 prod 连接评估为高风险时才需要确认 */
  assessOnly?: boolean;
}

export type AlterAlgorithm = "instant" | "inplace" | "copy";
export type AlterRisk = "low" | "medium" | "high" | "unknown";

/** 改表结构的一个子操作的判定(按服务器默认算法);null 为未知。 */
export interface AlterOpVerdict {
  clause: string;
  /** 操作代码:add_column、modify_column… */
  op: string;
  target: string | null;
  algorithm: AlterAlgorithm | null;
  rebuild: boolean | null;
  concurrentDml: boolean | null;
  /** 依据说明代码 */
  note: string | null;
}

/** MySQL / MariaDB 改表结构语句的风险评估(规则表 + 表元数据,不执行 ALTER)。 */
export interface AlterAssessment {
  statement: string;
  table: string;
  /** 「MySQL 8.4.9」 */
  server: string;
  ops: AlterOpVerdict[];
  algorithm: AlterAlgorithm | null;
  rebuild: boolean | null;
  blocksWrites: boolean | null;
  /** 语句里显式写的 ALGORITHM / LOCK */
  requested: string | null;
  /** 显式子句满足不了:服务器会直接报错、不执行(原因代码) */
  fails: string | null;
  risk: AlterRisk;
  rows: number | null;
  bytes: number | null;
  /** 耗时量级:metadata | seconds | minutes | hours | days */
  duration: string | null;
  /** 加上保护子句的写法 */
  guarded: string | null;
  /** 建议改用 gh-ost / pt-online-schema-change */
  suggestOsc: boolean;
  /** 表级说明代码 */
  notes: string[];
}

/** 写语句的影响范围预估(改写成只读查询得出):条件匹配的行数与前几行。 */
export interface WriteImpact {
  count: number;
  /** 整表操作(TRUNCATE / DROP TABLE):数的是表里现有的行 */
  wholeTable: boolean;
  columns: string[];
  rows: (string | null)[][];
  /** 一次改多张表(MySQL)时每张表各自匹配的行数,count 为合计,不带预览行;单表时为空 */
  tables: { table: string; count: number }[];
}

export type ThemePreference = "light" | "dark" | "system";
export type LanguagePreference = "system" | "zhCn" | "zhTw" | "en";

export interface Prefs {
  theme: ThemePreference;
  language: LanguagePreference;
  fontFamily: string;
  fontSize: number;
  fontWeight: number;
  maxRows: number;
  aiInputHeight: number;
  /** 用户改过的快捷键:动作名 → 按键(null 为解绑);没改过的动作用默认键位(store/keymap.ts)。 */
  keymap?: Record<string, string | null>;
  /** 跳过的版本号:后台发现的新版本等于它时不提示;更高版本照常提示。 */
  skippedUpdate?: string | null;
  /** 导出 / 复制 CSV 时防止表格软件执行公式;默认关闭 */
  csvFormulaGuard?: boolean;
}

export type Protocol = "openai" | "anthropic" | string;

export interface ModelEntry {
  id: string;
  enabled: boolean;
}

export interface ProviderConfig {
  id: string;
  name: string;
  protocol: Protocol;
  baseUrl: string;
  apiKey: string;
  enabled: boolean;
  models: ModelEntry[];
}

export interface ModelRef {
  providerId: string;
  model: string;
}

export interface AiSettings {
  providers: ProviderConfig[];
  current?: ModelRef | null;
  knowledgeName: string;
  knowledgePath: string;
  /** 允许 AI 读取生产连接的数据(查询结果、一句话筛选的样例行);默认不允许 */
  allowProdData?: boolean;
}

export interface AiStatus {
  ready: boolean;
  model?: string | null;
  error?: string | null;
}

/** 本机 MCP 服务的状态(设置 › MCP)。 */
export interface McpStatus {
  enabled: boolean;
  port: number;
  token: string;
  running: boolean;
  error: string | null;
}

/** AI 客户端经 MCP 发来、等用户确认的一条写语句。 */
export interface McpRequest {
  id: string;
  /** 客户端名(MCP 握手的 clientInfo,如 Claude Code / Cursor) */
  client: string;
  connId?: string;
  connName: string;
  env: Env;
  kind: string;
  sql: string;
  risks: { level: "danger" | "warning"; kind: string }[];
  /** 预计影响行数;估不出为 null */
  affected: number | null;
  /** 服务已停(关掉开关 / 重置令牌):这条请求作废,撤下即可 */
  cancelled?: boolean;
}

export interface KnowledgeDoc {
  name: string;
  content: string;
  warning?: string | null;
}

export type ChatEvent =
  | { type: "delta"; text: string }
  | { type: "done"; full: string }
  | { type: "error"; message: string };

/** 带工具的对话(AI 自己查数据)的事件:在 ChatEvent 之外多了工具开始 / 结束。 */
export type AgentEvent =
  | ChatEvent
  | { type: "toolStart"; id: string; name: string; args: Record<string, unknown> }
  | { type: "toolEnd"; id: string; ok: boolean; summary: string; detail: ToolDetail };

/** 工具结果的展示数据:查询给 sql / columns / rows,表结构给 table / columns,出错给 error。 */
// ==== 敏感数据遮罩 ====

/** 敏感列的类别(决定遮罩样式)。 */
export type MaskKind = "secret" | "email" | "phone" | "idNumber" | "card" | "address" | "name";

/** 某列的手动覆盖:强制遮罩 / 永不遮罩。 */
export type MaskOverride = "mask" | "plain";

/** 连接的遮罩设置(`Mask.settings`)。 */
export interface MaskSettingsView {
  /** 当前生效的开关(含环境默认与演示模式) */
  enabled: boolean;
  /** 用户设的开关;null 为跟随环境(本地关,预发 / 生产开) */
  explicit: boolean | null;
  autoDetect: boolean;
  /** `表.列` → 覆盖 */
  overrides: Record<string, MaskOverride>;
  demo: boolean;
}

/** 「数据与隐私」里列出的一列:按列名认出的类别,或只有手动覆盖。 */
export interface DetectedColumn {
  table: string;
  column: string;
  kind: MaskKind | null;
  override: MaskOverride | null;
}

export interface ToolDetail {
  sql?: string;
  columns?: unknown[];
  rows?: (string | null)[][];
  capped?: boolean;
  table?: string;
  tables?: string[];
  error?: string;
}

// ==== chat ====

/** AI 回复的一段:普通文本(Markdown)或 SQL 代码块。 */
export interface ReplySegment {
  kind: "text" | "sql";
  text: string;
}

/** 拼 system prompt 的上下文(`chat.systemPrompt`)。 */
export interface PromptContext {
  kind: DbKind;
  /** 对话绑定的连接标签(「连接名 / 库名」) */
  database: string;
  tables: string[];
  /** 已按需加载的表结构(当前浏览的表 + 用户消息里命中的表) */
  details?: Record<string, TableDetail>;
  /** 全库表→列速览 */
  columns?: ColumnsByTable | null;
}

/** 服务商预设(设置页新建服务商时预填)。 */
export interface ProviderPreset {
  name: string;
  /** 按当前语言的展示名 */
  displayName: string;
  protocol: Protocol;
  baseUrl: string;
}

// ==== dialogs ====

export interface AiProtocolOption {
  id: Protocol;
  label: string;
}

// ==== tab ====

/** Redis key 的值:统一成 列 + 行 的表格形态。 */
export interface RedisKeyValue {
  key: string;
  keyType: string;
  columns: string[];
  rows: string[][];
  /** 元素太多只取了前 1000 个(字符串前 1 MB) */
  truncated?: boolean;
  /** 有元素不是合法 UTF-8(显示的是替换后的文本):按它去改会对不上原值,编辑器只读 */
  binary?: boolean;
  /** 非 UTF-8 单元格的原始字节(base64),查看时识别格式用 */
  raw?: RedisRawCell[];
}

/** 一个单元格的原始字节:`row` / `col` 为在 rows 里的位置(Stream 条目里 row 为字段下标,col 0 字段名、1 值)。 */
export interface RedisRawCell {
  row: number;
  col: number;
  b64: string;
}

/** Redis 值的查看格式;gzip / zlib 解压后再自动识别内层。 */
export type RedisViewFormat = "auto" | "text" | "hex" | "json" | "msgpack" | "gzip" | "zlib" | "java" | "protobuf";

/** 解码结果(core 的 `rds::decode::Decoded`)。 */
export interface RedisDecoded {
  /** 最终展示的格式:text / hex / json / msgpack / java / protobuf */
  format: RedisViewFormat;
  /** 依次解开的压缩层 */
  layers: RedisViewFormat[];
  /** 文本视图:原文、格式化的 JSON 或十六进制转储 */
  text: string;
  /** 树视图的 JSON 文本;不是树形格式为 null */
  tree: string | null;
  /** 手动选的格式解不出来,回退到了文本 / 十六进制 */
  fallback: boolean;
  notes: ("hex_truncated" | "inflate_limit" | "java_partial" | "too_large")[];
  /** 展示内容的字节数(解压后) */
  size: number;
}

/** Redis key 的一次元素级编辑(core 的 `KeyEdit`);分数用文本,允许 inf / -inf。 */
export type RedisEdit =
  | { op: "stringSet"; old: string; value: string }
  | { op: "hashAdd"; field: string; value: string }
  | { op: "hashSet"; field: string; value: string; oldField: string | null }
  | { op: "hashDel"; field: string }
  | { op: "listSet"; index: number; old: string; value: string }
  | { op: "listPush"; value: string; head: boolean }
  | { op: "listDel"; index: number; old: string }
  | { op: "setAdd"; member: string }
  | { op: "setDel"; member: string }
  | { op: "zsetAdd"; member: string; score: string }
  | { op: "zsetSet"; member: string; score: string; oldMember: string | null }
  | { op: "zsetDel"; member: string }
  | { op: "streamAdd"; id: string; fields: [string, string][] }
  | { op: "streamDel"; id: string };

/** 编辑结果:实际改动的元素数(删一个已不在的元素为 0);追加 Stream 条目时带回 ID。 */
export interface RedisEditResult {
  changed: number;
  id: string | null;
}

/** 新建 key。`items` 每项按类型:string `[值]`、hash / stream `[字段, 值]`、list / set `[元素]`、zset `[成员, 分数]`。 */
export interface RedisNewKey {
  key: string;
  keyType: string;
  items: string[][];
  /** 秒;null 不过期 */
  ttl: number | null;
}

export interface RedisStreamEntry {
  id: string;
  fields: [string, string][];
  raw?: RedisRawCell[];
}

/** Stream 的一页;`next` 是下一页的起点(含),正序作 start、倒序作 end;没有更多为 null。 */
export interface RedisStreamPage {
  entries: RedisStreamEntry[];
  next: string | null;
  length: number;
}

export interface RedisStreamConsumer {
  name: string;
  pending: number;
  idleMs: number;
  inactiveMs: number | null;
}

export interface RedisStreamGroup {
  name: string;
  consumers: number;
  pending: number;
  lastDeliveredId: string;
  entriesRead: number | null;
  lag: number | null;
  pendingMin: string | null;
  pendingMax: string | null;
  consumerList: RedisStreamConsumer[];
}

/** Redis key 详情。`ttl`:-1 永不过期,-2 不存在。 */
export interface KeyDetail {
  key: string;
  keyType: string;
  ttl: number;
  size: number;
}

/** 单元格的灰阶档位(Datum 灰阶三档 + 单一语义色)。 */
export type CellTier = "strong" | "normal" | "dim" | "hash" | "null" | "negative";

export interface CellStyle {
  tier: CellTier;
  mono: boolean;
}

export type ColAlign = "left" | "right" | "center";

export type FilterOp =
  | "contains"
  | "eq"
  | "ne"
  | "starts"
  | "ends"
  | "gt"
  | "lt"
  | "gte"
  | "lte"
  | "empty"
  | "notEmpty";

export const FILTER_OPS: FilterOp[] = [
  "contains",
  "eq",
  "ne",
  "starts",
  "ends",
  "gt",
  "lt",
  "gte",
  "lte",
  "empty",
  "notEmpty",
];

/** 条件之间的连接词(全局统一)。 */
export type Conj = "and" | "or";

/** 一条筛选条件。`col` 为空串表示尚未选择列。 */
export interface FilterRow {
  id: number;
  col: string;
  op: FilterOp;
  value: string;
  /** JSON 列里的字段路径(在 JSON 树上点字段生成);没有表示比较整列 */
  path?: JsonPath;
  /** 被点字段的类型:等于 / 大小比较按数值、布尔还是文本 */
  jsonType?: JsonKind | null;
}

// ---- JSON 单元格(datum_core::json)

/** JSON 路径:对象键或数组下标。 */
export type JsonPath = (string | number)[];

export type JsonKind = "object" | "array" | "string" | "number" | "bool" | "null";

/** 无损解析出的 JSON 值:对象保留原文键顺序,数字保留原文写法。 */
export type JsonNode =
  | { kind: "object"; entries: { key: string; node: JsonNode }[] }
  | { kind: "array"; items: JsonNode[] }
  | { kind: "string" | "number" | "bool" | "null"; text: string };

/** JSON 解析失败的位置与原因(kind 对应 `json.err.*` 文案)。 */
export interface JsonError {
  kind: "eof" | "unexpected" | "trailing" | "escape" | "number" | "control" | "too_deep";
  line: number;
  column: number;
  found: string | null;
}

export type JsonParse = { ok: true; node: JsonNode } | { ok: false; error: JsonError };

/** 取样推断的 JSON 键结构(补全键名用):每层的键按出现次数降序,数组元素的结构在 items。 */
export interface JsonKeyTree {
  keys: { name: string; count: number; tree: JsonKeyTree }[];
  items?: JsonKeyTree;
}

/** 光标处于 JSON 列的键名位置(偏移为 UTF-16)。 */
export interface JsonKeyContext {
  table: string;
  column: string;
  dataType: string;
  path: JsonPath;
  start: number;
  end: number;
  prefix: string;
}

/** 编辑器补全的一项。 */
export interface CompletionItem {
  label: string;
  detail: string;
  /** LSP 的 CompletionItemKind 名(keyword / class / field / text / snippet / function / constant);
   *  snippet 的 insert 是 LSP 片段语法(`${1:默认}`、`${1|a,b|}`、`$0`),text 为原样插入的整段文本 */
  kind: string;
  insert: string;
}

/** 编辑器补全:替换范围为 UTF-16 偏移。 */
export interface CompletionResult {
  start: number;
  end: number;
  items: CompletionItem[];
}

// ---------------------------------------------------------------- Redis 分析

/** INFO 里分析页关心的几项(原样字符串)。 */
export interface RedisOverview {
  version: string | null;
  usedMemory: string | null;
  usedMemoryPeak: string | null;
  maxMemory: string | null;
  maxMemoryPolicy: string | null;
  fragmentationRatio: string | null;
  connectedClients: string | null;
  /** 命中率(%) */
  hitRate: number | null;
  evictedKeys: string | null;
  expiredKeys: string | null;
  keys: number | null;
  expires: number | null;
}

/** Lua 脚本的静态检查(core 的 `rds::lua::Analysis`;命令名大写、去重)。 */
export interface LuaAnalysis {
  commands: string[];
  writes: string[];
  /** FLUSHALL / FLUSHDB / SWAPDB / KEYS */
  dangerous: string[];
  /** 不在只读与写清单里的命令(按可能写入处理) */
  unknown: string[];
  /** 有无法静态判断的调用(命令名不是字面量、动态加载代码) */
  dynamic: boolean;
  mayWrite: boolean;
}

/** KEYS 的集群槽。 */
export interface LuaSlotCheck {
  slots: { key: string; slot: number }[];
  same: boolean;
}

/** 脚本返回值(RESP2)。字符串的 `stored < len` 表示只保留了开头;数组的 `items.length < len` 表示后面的没保留。 */
export type LuaValue =
  | { type: "nil" }
  | { type: "int"; text: string }
  | { type: "status"; text: string }
  | { type: "error"; text: string }
  | { type: "str"; text: string; b64?: string; stored: number; len: number }
  | { type: "array"; items: LuaValue[]; len: number };

export type LuaErrorHint =
  | "disabled"
  | "noPerm"
  | "noScript"
  | "compile"
  | "runtime"
  | "killed"
  | "crossSlot"
  | "moved"
  | "readOnly"
  | "busy"
  | "oom"
  | "notAllowed";

/** 一次 EVAL 的结果(core 的 `rds::lua::EvalOutcome`)。 */
export interface LuaOutcome {
  value: LuaValue;
  /** 顶层是错误回复时的分类 */
  hint: LuaErrorHint | null;
  elapsedMs: number;
  /** 有被截掉的部分(超长字符串、超多元素、过深嵌套) */
  truncated: boolean;
  db: number;
}

export interface LuaKillResult {
  status: "killed" | "notBusy" | "unkillable" | "failed";
  message: string;
}

/** Redis 实时的一个订阅:频道或模式(PSUBSCRIBE);`active` 为服务器已确认。 */
export interface RedisSub {
  pattern: boolean;
  name: string;
  active?: boolean;
}

/** MONITOR 的过滤(本地过滤,服务器仍输出全部命令):命令名(空格 / 逗号分隔)与参数子串。 */
export interface RedisMonitorFilter {
  command: string;
  key: string;
}

/** 实时消息列表里的一条(core 的 `rds::live::LiveItem`;内容只带前 4 KB)。 */
export interface RedisLiveItem {
  seq: number;
  /** 毫秒时间戳:Pub/Sub 为收到的时间,MONITOR 为服务器记录的时间 */
  time: number;
  channel: string;
  pattern?: string;
  text: string;
  size: number;
  /** 列表里的内容不完整 */
  truncated: boolean;
  binary: boolean;
  /** 粗略识别的格式(列表标签);详情里另做完整识别 */
  format: RedisViewFormat;
  client?: string;
  db?: number;
  command?: string;
}

/** 一次轮询(core 的 `rds::live::LivePoll`)。 */
export interface RedisLivePoll {
  kind: "pubsub" | "monitor";
  running: boolean;
  ended: "stopped" | "timeout" | "closed" | "error" | null;
  error: string | null;
  items: RedisLiveItem[];
  more: boolean;
  /** 缓冲里最旧一条的序号:比上次拿到的序号大 1 以上说明中间的被丢了 */
  firstSeq: number;
  count: number;
  dropped: number;
  received: number;
  filtered: number;
  subs: RedisSub[];
  filter: RedisMonitorFilter;
  started: number;
  deadline: number | null;
  maxMessages: number;
}

/** 一条消息保存下来的完整内容(最多 1 MB)。 */
export interface RedisLiveDetail {
  seq: number;
  time: number;
  channel: string;
  pattern: string | null;
  text: string;
  b64: string | null;
  size: number;
  /** 保存下来的字节数;小于 size 说明只保存了开头 */
  stored: number;
  client: string;
  db: number | null;
  command: string;
}

export interface RedisSlowEntry {
  id: number;
  /** Unix 秒 */
  time: number;
  micros: number;
  command: string;
  client: string;
}

export interface RedisKeyStat {
  key: string;
  type: string;
  bytes: number | null;
  /** 剩余毫秒;-1 永不过期 */
  ttlMs: number;
  freq: number | null;
  /** 集群模式:所在主节点 host:port */
  node?: string;
}

export interface RedisNodeStat {
  addr: string;
  keys: number;
  error: string | null;
}

export interface RedisGroupStat {
  name: string;
  keys: number;
  bytes: number;
}

export interface RedisReport {
  scanned: number;
  total: number;
  done: boolean;
  cancelled: boolean;
  /** 达到上限提前停止:结果是抽样 */
  truncated: boolean;
  error: string | null;
  memorySupported: boolean;
  lfu: boolean;
  totalBytes: number;
  biggest: RedisKeyStat[];
  hottest: RedisKeyStat[];
  /** 第一级前缀(name 不含 `:*`) */
  prefixes: RedisGroupStat[];
  /** 前缀 → 下一级子前缀(name 为完整前缀);最后一段是 `…` 的是放不下的「其余」 */
  prefixChildren: Record<string, RedisGroupStat[]>;
  cluster: boolean;
  nodes: RedisNodeStat[];
  types: RedisGroupStat[];
  ttl: { persistent: number; withinHour: number; withinDay: number; withinWeek: number; longer: number };
}

/** 写语句的撤销准备:反向语句(空则不能撤销)、会恢复的行数、不能撤销的原因。 */
export interface UndoPrep {
  statements: string[];
  rows: number;
  reason: string | null;
  /** 前端合成的整体撤销:由哪几条语句各自的撤销组成(撤销整体后,它们在历史里也不能再撤销) */
  parts?: UndoPrep[];
  /** 各条写语句改动前的行(写操作记录的预览与撤销前核对用) */
  snapshots?: UndoSnapshot[];
  /** 这份撤销对应的写操作记录(撤销时记一条指回它的撤销记录) */
  journalId?: string | null;
  /** 来自写操作记录(不是刚执行完的那次):确认框里多一条提醒 */
  journal?: { check: UndoCheck | null; checking: boolean };
}

// ---------------------------------------------------------------- 写操作记录

/** 写操作的来源。 */
export type JournalSource = "editor" | "ai" | "grid" | "undo" | "import" | "alter" | "redis" | "lua" | "testdata" | "mcp";

/** 一条写语句改动前的行。 */
export interface UndoSnapshot {
  table: string;
  /** true:DELETE(撤销插回去);false:UPDATE(撤销改回去) */
  delete: boolean;
  columns: string[];
  /** 前 20 行,给人看的值 */
  rows: (string | null)[][];
  total: number;
  primaryKey: string[];
  keys: string[][];
}

/** 写日志里的一条(完整)。 */
export interface JournalEntry {
  id: string;
  ts: number;
  session: string;
  connId: string;
  connName: string;
  env: string;
  kind: string;
  database: string;
  source: JournalSource;
  batch: string | null;
  sql: string;
  truncated: boolean;
  affected: number | null;
  ok: boolean;
  error: string | null;
  elapsedMs: number;
  undo: { statements: string[]; rows: number; snapshots: UndoSnapshot[] } | null;
  undoReason: string | null;
  undoes: string[];
}

/** 列表里的一条:不带撤销数据,SQL 只有开头。 */
export interface JournalSummary {
  id: string;
  ts: number;
  connId: string;
  connName: string;
  env: string;
  kind: string;
  database: string;
  source: JournalSource;
  batch: string | null;
  sql: string;
  truncated: boolean;
  affected: number | null;
  ok: boolean;
  error: string | null;
  elapsedMs: number;
  undoRows: number | null;
  undoReason: string | null;
  undoes: string[];
  undoneBy: string | null;
  previousSession: boolean;
}

export interface JournalDetail {
  entry: JournalEntry;
  undoneBy: string | null;
  previousSession: boolean;
  laterWrites: number;
}

export interface JournalFilter {
  source?: JournalSource | null;
  status?: "ok" | "error" | null;
  text?: string | null;
  from?: number | null;
  to?: number | null;
  limit?: number | null;
}

export interface JournalSettings {
  enabled: boolean;
  storeRows: boolean;
  retentionDays: number;
}

/** 从写日志撤销前的核对。 */
export interface UndoCheck {
  previousSession: boolean;
  laterWrites: number;
  undoneBy: string | null;
  checked: boolean;
  missing: number;
  existing: number;
  /** UPDATE:执行后又被改过的行数(撤销会覆盖那些改动) */
  changed: number;
  error: string | null;
}

// ---------------------------------------------------------------- 关系库诊断

/** 诊断里能触发的写操作。 */
export type DiagAction =
  | "cancel"
  | "terminate"
  | "kill_query"
  | "kill"
  | "vacuum_table"
  | "optimize_table"
  | "vacuum"
  | "analyze";

/** 诊断分区说明(PG / MySQL / SQLite 各自一组)。 */
export interface DiagSection {
  key: string;
  /** cards:只有一行,按列显示成卡片 */
  layout: "table" | "cards";
  /** 每行可做的操作;参数取自 targetColumns 指定的列 */
  rowActions: DiagAction[];
  targetColumns: string[];
  /** 整库操作(分区标题旁的按钮) */
  dbActions: DiagAction[];
  /** 开销大,点「运行」才查 */
  manual: boolean;
}

/** 一个分区的结果;依赖没开(扩展 / 开关 / 权限)时 unavailable 说明原因。 */
export interface DiagResult {
  columns: string[];
  rows: (string | null)[][];
  unavailable: { reason: string; detail: string | null } | null;
  /** 整个分区的修复脚本(MySQL 字符集体检:转 utf8mb4),放进编辑器、不直接执行 */
  script: string | null;
}

/** 自然语言筛选的转换结果(条件已在原生侧校验过列名与操作符)。 */
export interface NlFilter {
  conj: Conj;
  filters: { col: string; op: FilterOp; value: string }[];
  note: string | null;
  /** 被丢弃的条件(列不存在、操作符不支持等) */
  dropped: string[];
}

/** 外键列配对(物理外键或按命名推断的;复合外键按约束展开为多行)。ER 图与补全 JOIN 的 ON 条件共用。 */
export interface ForeignKey {
  constraint: string;
  table: string;
  column: string;
  refTable: string;
  /** sqlite 引用隐式主键时为空串 */
  refColumn: string;
  /** 按 xxx_id 命名推断,库里没有物理约束 */
  inferred: boolean;
}

/** 光标处于某列的取值位置(偏移为 UTF-16)。 */
export interface ValueContext {
  table: string;
  column: string;
  dataType: string;
  start: number;
  end: number;
  prefix: string;
  quoted: boolean;
}

/** 执行计划树的一个节点(三种库统一的形状)。 */
export interface PlanNode {
  label: string;
  detail: string;
  cost: number | null;
  selfCost: number | null;
  rows: number | null;
  actualMs: number | null;
  actualRows: number | null;
  fullScan: boolean;
  children: PlanNode[];
}

/** 一次 Explain 的结果:计划树(解析不了为 null)与原始输出。 */
export interface Plan {
  tree: PlanNode | null;
  raw: QueryResult;
  analyzed: boolean;
  totalMs: number | null;
}

/** 索引建议:验证方式。 */
export type AdviceMode = "hypopg" | "sqlite_txn" | "unverified";
/** 验证结论。 */
export type Verdict = "helps" | "no_gain" | "not_used" | "skipped" | "error";

/** 一次验证:成本前后、是否用上索引、加索引后的计划。 */
export interface IndexVerify {
  verdict: Verdict;
  costBefore: number | null;
  costAfter: number | null;
  /** 成本下降的百分比(负数是变贵) */
  improvementPct: number | null;
  usesIndex: boolean;
  fullScansBefore: number;
  fullScansAfter: number;
  sortsBefore: number;
  sortsAfter: number;
  plan: Plan | null;
  message: string | null;
}

/** 一个候选索引与它的验证结果(未验证为 null)。 */
export interface IndexCandidate {
  table: string;
  tableSql: string;
  columns: { name: string; desc: boolean }[];
  reason: string;
  source: "rule" | "ai";
  name: string;
  ddl: string;
  /** 放进编辑器的语句(PG CONCURRENTLY / MySQL 在线 DDL) */
  editorSql: string;
  verify: IndexVerify | null;
}

/** 索引建议的结果。 */
export interface IndexAdvice {
  sql: string;
  mode: AdviceMode;
  note: string;
  /** hypopg 可用但没装时的安装语句 */
  installSql: string | null;
  baseline: Plan | null;
  baselineError: string | null;
  candidates: IndexCandidate[];
  combo: { names: string[]; used: string[]; verify: IndexVerify } | null;
  ai: { added: number; dropped: string[]; error: string | null; masked: boolean } | null;
}

/** 表结构对比的一张表。 */
export interface TableDiff {
  kind: "table" | "view" | "trigger" | "sequence" | "routine";
  name: string;
  status: "added" | "removed" | "changed";
  changes: string[];
}

/** 表结构对比报告:差异与迁移脚本(在目标库上执行)。 */
export interface DiffReport {
  tables: TableDiff[];
  same: number;
  sql: string;
}

/** 数据对比的一边:连接 + 表名。 */
export interface DataDiffSide {
  connId: string;
  table: string;
}

/** 数据对比:两张表的结构对照(可用的键、两边都有 / 只在一边的列)。 */
export interface DataDiffInspection {
  primaryKey: string[];
  targetPrimaryKey: string[];
  uniqueKeys: { name: string; columns: string[] }[];
  common: string[];
  onlySource: string[];
  onlyTarget: string[];
}

/** 数据对比参数;`key` 为空表示用源表主键。 */
export interface DataDiffSpec {
  kind: DbKind;
  source: DataDiffSide;
  target: DataDiffSide;
  key: string[];
  filter: string | null;
  maxRows: number;
}

export type DataDiffKind = "onlySource" | "onlyTarget" | "different";

/** 一条差异行;值与报告的 columns 对齐(二进制列为十六进制)。 */
export interface DataDiffRow {
  kind: DataDiffKind;
  key: (string | null)[];
  source: (string | null)[] | null;
  target: (string | null)[] | null;
  /** 值不同的列下标 */
  changed: number[];
}

/** 数据对比报告:计数准确,差异行最多保留一万条(truncated 为 true 时有省略)。 */
export interface DataDiffReport {
  sourceTable: string;
  targetTable: string;
  columns: string[];
  classes: ("number" | "binary" | "json" | "text" | null)[];
  key: string[];
  onlySourceColumns: string[];
  onlyTargetColumns: string[];
  identical: number;
  onlySource: number;
  onlyTarget: number;
  different: number;
  sourceRows: number;
  targetRows: number;
  rows: DataDiffRow[];
  truncated: boolean;
  capped: boolean;
  maxRows: number;
  cancelled: boolean;
}

/** 数据对比后台任务的进度;完成后 report 有值(出错时 error 有值)。 */
export interface DataDiffProgress {
  sourceRows: number;
  targetRows: number;
  done: boolean;
  cancelled: boolean;
  error: string | null;
  report: DataDiffReport | null;
}

/** 跨库迁移:目标表已存在 / 不存在时怎么办。 */
export type TransferMode = "create" | "createOrAppend" | "append" | "recreate";

/** 迁移的一张表;`types` 为列名 → 手动改写的目标类型。 */
export interface TransferTableChoice {
  source: string;
  target?: string | null;
  mode?: TransferMode | null;
  types?: Record<string, string>;
}

/** 一次迁移的选项(规划与执行用同一份)。 */
export interface TransferOptions {
  sourceId: string;
  targetId: string;
  tables: TransferTableChoice[];
  mode: TransferMode;
  includeIndexes: boolean;
  includeForeignKeys: boolean;
  batchSize?: number;
  stopOnError: boolean;
  /** 界面已确认写入 staging / prod */
  confirmed: boolean;
}

export type TransferAction = "create" | "append" | "recreate";

export interface TransferColumnPlan {
  name: string;
  targetName: string;
  sourceType: string;
  /** 实际使用的目标类型(含手动改写) */
  targetType: string;
  /** 自动映射出的类型 */
  mappedType: string;
  notNull: boolean;
  autoInc: boolean;
  default: string | null;
  /** 追加时目标表里没有这一列,不复制 */
  skipped: boolean;
}

export interface TransferTablePlan {
  source: string;
  target: string;
  action: TransferAction;
  targetExists: boolean;
  columns: TransferColumnPlan[];
  pk: string[];
  createSql: string;
  warnings: string[];
  skippedColumns: string[];
  estRows: number | null;
  /** 规划时就知道做不了的原因 */
  error: string | null;
}

/** 迁移规划:表按外键依赖排好序(被引用的在前)。 */
export interface TransferPlan {
  sourceKind: DbKind;
  targetKind: DbKind;
  targetEnv: Env;
  tables: TransferTablePlan[];
  foreignKeys: { table: string; sql: string }[];
  /** 目标库上要执行的结构语句(数据复制以注释标出) */
  sql: string;
  destructive: boolean;
  needsConfirm: boolean;
  /** 不允许执行的原因(prod 上删除重建) */
  blocked: string | null;
}

export type TransferStatus = "pending" | "running" | "done" | "failed" | "cancelled" | "skipped";

export interface TransferTableProgress {
  source: string;
  target: string;
  action: TransferAction;
  status: TransferStatus;
  rows: number;
  total: number | null;
  ms: number;
  warnings: string[];
  error: string | null;
}

/** 迁移后台任务的进度。 */
export interface TransferProgress {
  tables: TransferTableProgress[];
  /** 正在复制的表(下标) */
  current: number | null;
  done: boolean;
  cancelled: boolean;
  /** 整体失败(连不上等) */
  error: string | null;
  fkErrors: string[];
  ms: number;
}

/** SQLite 连接上会被脚本改动的设置(多语句执行出错后按它恢复)。 */
export interface SqliteSessionFlags {
  legacyAlterTable: boolean;
  foreignKeys: boolean;
  /** 当时已经在事务里:不是脚本开的,善后时不回滚 */
  inTransaction: boolean;
}

/** SQLite 改表结构:一列。`orig` 是原表里的列名(新加的列为 null),改名 / 删列 / 调顺序靠它对应。 */
export interface AlterColumn {
  orig: string | null;
  name: string;
  dataType: string;
  notNull: boolean;
  /** 默认值表达式,原样写进 DEFAULT(字符串自带引号) */
  default: string | null;
  pk: boolean;
  /** 生成列(只读,不复制数据) */
  generated: boolean;
}

/** SQLite 改表结构:外键;列名用改名后的新名字,refColumns 为空表示引用主键。 */
export interface AlterFk {
  columns: string[];
  refTable: string;
  refColumns: string[];
  onDelete: string;
  onUpdate: string;
}

/** SQLite 改表结构:目标结构(列的顺序即新表列顺序;原表有而这里没有的列会被删掉)。 */
export interface AlterPlan {
  table: string;
  newName: string;
  columns: AlterColumn[];
  fks: AlterFk[];
}

/** SQLite 表的现状。 */
export interface AlterSnapshot {
  table: string;
  createSql: string;
  columns: AlterColumn[];
  fks: AlterFk[];
  foreignKeysOn: boolean;
}

/** 生成的脚本:noop 无变化;simple 用 ALTER TABLE;rebuild 重建表。`statements` 是事务里依次执行的语句。 */
export interface AlterScript {
  mode: "noop" | "simple" | "rebuild";
  sql: string;
  statements: string[];
  fkCheck: string[];
  foreignKeysOff: boolean;
  warnings: string[];
}

/** 外键检查不过的一行。 */
export interface FkViolation {
  table: string;
  rowid: number | null;
  parent: string;
  fkid: number;
}

/** 执行结果:applied 为 false 时已整体回滚(violations 列出违规行)。 */
export interface AlterOutcome {
  applied: boolean;
  violations: FkViolation[];
}

/** SQLite 导入 CSV / JSON 的列类型。 */
export type ImportColType = "INTEGER" | "REAL" | "TEXT";
export type ImportDelimiter = "auto" | "comma" | "tab" | "semicolon";
export type ImportQuote = "double" | "single" | "none";
export type ImportEncoding = "utf8" | "gbk";

/** 读哪个文件、怎么解析(CSV 选项对 JSON 无效)。 */
export interface ImportSource {
  path: string;
  format: "csv" | "json";
  delimiter: ImportDelimiter;
  quote: ImportQuote;
  encoding: ImportEncoding;
  hasHeader: boolean;
}

/** 预览:列(来源键、建议列名、推断类型)与前若干行。 */
export interface ImportPreview {
  format: "csv" | "json";
  /** CSV 实际用的分隔符(自动时为探测结果) */
  delimiter: Exclude<ImportDelimiter, "auto"> | null;
  jsonLines: boolean;
  columns: { key: string; name: string; type: ImportColType }[];
  rows: (string | null)[][];
  sampled: number;
  tableName: string;
  /** 解码遇到非法字节:多半选错了编码 */
  badEncoding: boolean;
  fileSize: number;
}

/** 确认后的一列;index / key 原样取自预览。 */
export interface ImportColumnSpec {
  index: number;
  key: string;
  name: string;
  type: ImportColType;
  include: boolean;
}

export interface ImportPlan {
  source: ImportSource;
  table: string;
  mode: "create" | "append";
  columns: ImportColumnSpec[];
}

export interface ImportProgress {
  rows: number;
  bytes: number;
  totalBytes: number;
  done: boolean;
  cancelled: boolean;
  error: string | null;
  /** 追加时表里没有、被跳过的列 */
  skipped: string[];
}

/** 导入 SQL 后台任务的进度(`db.importSqlProgress`)。 */
export interface SqlImportProgress {
  /** 已执行(未提交)的语句数 */
  doneStatements: number;
  total: number;
  done: boolean;
  /** 用户取消,整个事务已回滚 */
  cancelled: boolean;
  error: string | null;
  /** 成功提交的语句数 */
  count: number | null;
}

// ==== 测试数据生成 ====

/** 列的基础类型(决定能生成什么值、值的上下限)。 */
export type TdBaseType =
  | { kind: "int"; min: number; max: number }
  | { kind: "decimal"; precision: number | null; scale: number }
  | { kind: "text"; maxLen: number | null }
  | { kind: "bytes"; maxLen: number | null }
  | { kind: "float" | "bool" | "date" | "time" | "timestamp" | "json" | "uuid" | "inet" | "enum" | "other" };

export interface TdColumnMeta {
  name: string;
  dataType: string;
  base: TdBaseType;
  nullable: boolean;
  hasDefault: boolean;
  /** 不写入的列:标识 / 自增 / rowid 别名 / 生成列 */
  auto: "identity" | "autoIncrement" | "rowId" | "generated" | null;
  primary: boolean;
  unique: boolean;
  values: string[];
  checkMin: number | null;
  checkMax: number | null;
  /** 所在外键约束名 */
  fk: string | null;
}

export interface TdFkGroup {
  constraint: string;
  columns: string[];
  refTable: string;
  refColumns: string[];
}

export interface TdTableMeta {
  table: string;
  columns: TdColumnMeta[];
  uniques: string[][];
  fks: TdFkGroup[];
}

/** 一列的生成方式;`kind` 之外的字段是该类生成器的参数。 */
export interface TdGenerator {
  kind: string;
  value?: string;
  values?: string[];
  min?: number;
  max?: number;
  scale?: number;
  start?: number;
  step?: number;
  from?: string;
  to?: string;
  minLen?: number;
  maxLen?: number;
  len?: number;
}

export interface TdColumnPlan {
  name: string;
  generator: TdGenerator;
  nullRatio: number;
}

export type TdLocale = "en" | "zh";

export interface TdPlan {
  table: string;
  rows: number;
  seed: number;
  locale: TdLocale;
  columns: TdColumnPlan[];
}

export interface TdAnalysis {
  meta: TdTableMeta;
  plan: TdPlan;
  /** 父表还没有数据的外键 */
  parentEmpty: { columns: string[]; parent: string; nullable: boolean }[];
  kinds: string[];
}

export interface TdPreview {
  columns: string[];
  rows: (string | null)[][];
}

export interface TdProgress {
  rows: number;
  committed: number;
  total: number;
  batched: boolean;
  done: boolean;
  cancelled: boolean;
  error: string | null;
}

export interface TdAiSuggestion {
  columns: TdColumnPlan[];
  dropped: string[];
  note: string | null;
}
