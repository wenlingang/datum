// datum/native 的类型化封装:原生导出返回 `unknown`(JSON),这里断言成 lib/types 的形状。
// 界面代码只从这里调用原生模块,不直接 import "datum/native"。

import { Ai, Db, Erd, Journal, Mask, Mcp, Prefs as NativePrefs, Sql, Store, TestData } from "datum/native";
import { AlertDialog } from "nsh/base";
import { t } from "nsh/i18n";
import type {
  AgentEvent,
  AlterAssessment,
  AiSettings,
  AiStatus,
  CellEdit,
  ChatEvent,
  ColumnsByTable,
  Connection,
  DbKind,
  ErdBuildOptions,
  ErdGraph,
  ErdSchema,
  ForeignKey,
  HistoryEntry,
  JournalDetail,
  JournalFilter,
  JournalSettings,
  JournalSummary,
  UndoCheck,
  KnowledgeDoc,
  Prefs,
  ProviderConfig,
  QueryResult,
  RiskFinding,
  RowDelete,
  TableDetail,
  WriteImpact,
  UndoPrep,
  RedisOverview,
  RedisReport,
  RedisSlowEntry,
  DiagAction,
  DiagResult,
  DiagSection,
  NlFilter,
  ValueContext,
  IndexAdvice,
  Plan,
  DiffReport,
  DetectedColumn,
  MaskKind,
  MaskOverride,
  MaskSettingsView,
  McpRequest,
  McpStatus,
  DataDiffInspection,
  DataDiffProgress,
  DataDiffSide,
  DataDiffSpec,
  TransferOptions,
  TransferPlan,
  TransferProgress,
  AlterOutcome,
  AlterPlan,
  AlterScript,
  AlterSnapshot,
  SqliteSessionFlags,
  ImportPlan,
  ImportPreview,
  ImportProgress,
  SqlImportProgress,
  ImportSource,
  TdAiSuggestion,
  TdAnalysis,
  TdColumnMeta,
  TdGenerator,
  TdLocale,
  TdPlan,
  TdPreview,
  TdProgress,
} from "./types";
import type { Rects } from "../erd/geom";

// ==== SSH 主机指纹确认 ====

interface PendingHostKey {
  host: string;
  port: number;
  keyType: string;
  fingerprint: string;
}

/**
 * 经 SSH 跳板的操作因「首次见到的主机」失败时:逐个显示指纹请用户确认,确认后写进 known_hosts 并重试;
 * 用户不信任就照常抛出原来的错误。多级跳板每一跳各确认一次(最多重试几轮)。
 */
async function withHostTrust<T>(run: () => Promise<T>): Promise<T> {
  for (let round = 0; ; round++) {
    try {
      return await run();
    } catch (e) {
      const pending = Store.sshPendingHostKeys() as PendingHostKey[];
      if (pending.length === 0 || round >= 4) throw e;
      for (const k of pending) {
        const { action } = await AlertDialog.show({
          title: t("ssh.trust_title"),
          description: t("ssh.trust_body", { host: `${k.host}:${k.port}`, type: k.keyType, fingerprint: k.fingerprint }),
          actions: [
            { id: "cancel", label: t("ssh.trust_cancel"), role: "cancel" },
            { id: "trust", label: t("ssh.trust_confirm") },
          ],
          closeOnEscape: true,
        });
        if (action !== "trust") {
          Store.sshForgetPendingHostKeys();
          throw e;
        }
        Store.sshTrustHostKey(k.host, k.port, k.fingerprint);
      }
    }
  }
}

export const store = {
  connections: () => Store.connections() as Connection[],
  saveConnection: (conn: Connection, password: string | null) =>
    Store.saveConnection(conn, password) as Connection & { sessionChanged: boolean },
  deleteConnection: (id: string) => Store.deleteConnection(id),
  switchDatabase: (id: string, database: string) => Store.switchDatabase(id, database) as Connection,
  testConnection: (conn: Connection, password: string | null) =>
    withHostTrust(() => Store.testConnection(conn, password) as Promise<void>),
  history: () => Store.history() as HistoryEntry[],
  recordHistory: (entry: Omit<HistoryEntry, "id">) =>
    Store.recordHistory({ ...entry, id: "" }) as HistoryEntry[] | null,
  clearHistory: (connId: string | null) => Store.clearHistory(connId) as HistoryEntry[],
  readSqlFile: (path: string) => Store.readSqlFile(path),
  writeTextFile: (path: string, contents: string) => Store.writeTextFile(path, contents),
  /** 上次退出时的会话(标签与内容);没有为 null。 */
  loadSession: () => Store.loadSession() as unknown,
  saveSession: (session: unknown) => Store.saveSession(session),
  /** 保存过的 AI 对话;没有为 null。 */
  loadAiConversations: () => Store.loadAiConversations() as unknown,
  saveAiConversations: (data: unknown) => Store.saveAiConversations(data),
  loadSnippets: () => Store.loadSnippets() as unknown,
  saveSnippets: (data: unknown) => Store.saveSnippets(data),
  loadRedisFormats: () => Store.loadRedisFormats() as unknown,
  saveRedisFormats: (data: unknown) => Store.saveRedisFormats(data),
};

export const db = {
  connect: (kind: DbKind, id: string) => withHostTrust(() => Db.connect(kind, id) as Promise<void>),
  /** 唤醒探测:会话正忙 "busy"、没在时限内回应 "timeout"(都算跳过);断了以断线错误抛出(见 isConnectionLost)。 */
  ping: async (kind: DbKind, id: string) => (await Db.ping(kind, id)) as "ok" | "busy" | "timeout",
  disconnect: (kind: DbKind, id: string) => Db.disconnect(kind, id),
  listObjects: async (kind: DbKind, id: string) => (await Db.listObjects(kind, id)) as string[],
  listDatabases: async (kind: DbKind, id: string) => (await Db.listDatabases(kind, id)) as string[],
  fetchColumns: async (kind: DbKind, id: string) => (await Db.fetchColumns(kind, id)) as ColumnsByTable,
  /** 补全用的整库结构:列与外键一次取齐(列只查一遍) */
  completionSchema: async (kind: DbKind, id: string) =>
    (await Db.completionSchema(kind, id)) as { columns: ColumnsByTable; foreignKeys: ForeignKey[] },
  /** `run` 是这次执行的 id(见 cancelQuery),不需要能停止的不用给 */
  query: async (kind: DbKind, id: string, sql: string, maxRows: number | null, run: string | null = null) =>
    (await Db.query(kind, id, sql, maxRows, run)) as QueryResult,
  queryReadOnly: async (kind: DbKind, id: string, sql: string, maxRows: number | null, run: string | null = null) =>
    (await Db.queryReadOnly(kind, id, sql, maxRows, run)) as QueryResult,
  /** 停止 `run` 这次执行:在跑就中止,在排队就不再执行;同一连接上别的执行不受影响 */
  cancelQuery: (kind: DbKind, id: string, run: string) => Db.cancelQuery(kind, id, run) as Promise<boolean>,
  /** 执行写语句前的撤销准备(抓快照、生成反向语句) */
  undoPrepare: async (kind: DbKind, id: string, sql: string, run: string | null = null) =>
    (await Db.undoPrepare(kind, id, sql, run)) as UndoPrep,
  /** 表格提交前的撤销准备:暂存的改动写成等价 SQL 抓快照。 */
  gridUndoPrepare: async (kind: DbKind, id: string, edits: CellEdit[], deletes: RowDelete[]) =>
    (await Db.gridUndoPrepare(kind, id, edits, deletes)) as { statements: string[]; undo: UndoPrep },
  /** 写语句的影响范围预估;改写不了的语句为 null */
  writeImpact: async (kind: DbKind, id: string, sql: string) =>
    (await Db.writeImpact(kind, id, sql)) as WriteImpact | null,
  /** MySQL 改表结构的风险评估(只读版本与表信息,不执行 ALTER);不是 MySQL 或不是改表结构的语句为 null。 */
  alterAssess: async (kind: DbKind, id: string, sql: string, run: string | null = null) =>
    (await Db.alterAssess(kind, id, sql, run)) as AlterAssessment | null,
  tableDetail: async (kind: DbKind, id: string, table: string) =>
    (await Db.tableDetail(kind, id, table)) as TableDetail,
  commitEdits: (kind: DbKind, id: string, edits: CellEdit[], deletes: RowDelete[]) =>
    Db.commitEdits(kind, id, edits, deletes),
  importSql: (kind: DbKind, id: string, statements: string[]) => Db.importSql(kind, id, statements),
  /** 导入 SQL:后台开始(单事务);用 importSqlProgress 轮询,importSqlCancel 取消(整体回滚)。 */
  importSqlStart: (kind: DbKind, id: string, statements: string[]) => Db.importSqlStart(kind, id, statements) as Promise<void>,
  importSqlProgress: (id: string) => Db.importSqlProgress(id) as SqlImportProgress | null,
  importSqlCancel: (id: string) => Db.importSqlCancel(id),
  /** SQLite:记下连接上 legacy_alter_table / foreign_keys 的当前值(多语句执行前)。 */
  sqliteSessionFlags: async (id: string, run: string | null = null) => (await Db.sqliteSessionFlags(id, run)) as SqliteSessionFlags,
  /** SQLite:多语句执行出错后回滚未结束的事务并恢复设置;返回是否回滚了事务。 */
  sqliteRecover: (id: string, before: SqliteSessionFlags, run: string | null = null) => Db.sqliteRecover(id, before, run) as Promise<boolean>,
  /** SQLite 改表结构:读出表的现状。 */
  sqliteAlterLoad: async (id: string, table: string) => (await Db.sqliteAlterLoad(id, table)) as AlterSnapshot,
  /** SQLite 改表结构:生成脚本(不执行);目标结构不合法时报错。 */
  sqliteAlterPreview: async (id: string, plan: AlterPlan) => (await Db.sqliteAlterPreview(id, plan)) as AlterScript,
  /** SQLite 改表结构:核对与预览一致后在一个事务里执行;外键检查不过整体回滚,applied 为 false。 */
  sqliteAlterApply: async (id: string, plan: AlterPlan, expectedSql: string) =>
    (await Db.sqliteAlterApply(id, plan, expectedSql)) as AlterOutcome,
  /** SQLite 导入 CSV / JSON:预览文件开头(列、推断类型、样例行)。 */
  sqliteImportPreview: async (source: ImportSource) => (await Db.sqliteImportPreview(source)) as ImportPreview,
  /** 后台开始导入(单事务);用 sqliteImportProgress 轮询。 */
  sqliteImportStart: (id: string, plan: ImportPlan) => Db.sqliteImportStart(id, plan) as Promise<void>,
  sqliteImportProgress: (id: string) => Db.sqliteImportProgress(id) as ImportProgress | null,
  /** 取消导入:整体回滚。 */
  sqliteImportCancel: (id: string) => Db.sqliteImportCancel(id),
  createTableDdl: (kind: DbKind, id: string, table: string) => Db.createTableDdl(kind, id, table),
  redisGetKey: async (id: string, key: string) => (await Db.redisGetKey(id, key)) as [unknown, unknown],
  redisExec: (id: string, command: string) => Db.redisExec(id, command),
  redisOverview: async (id: string) => (await Db.redisOverview(id)) as RedisOverview,
  redisSlowlog: async (id: string) => (await Db.redisSlowlog(id)) as RedisSlowEntry[],
  redisAnalysisStart: (id: string) => Db.redisAnalysisStart(id) as Promise<void>,
  redisAnalysisReport: async (id: string) => (await Db.redisAnalysisReport(id)) as RedisReport | null,
  redisAnalysisCancel: (id: string) => Db.redisAnalysisCancel(id) as Promise<void>,
  /** Redis 实时:开始 Pub/Sub 会话(专用连接),返回会话 id;关 tab 时务必 redisLiveClose。 */
  redisPubsubStart: (id: string, subs: TabTypes.RedisSub[]) => Db.redisPubsubStart(id, subs) as Promise<string>,
  /** Redis 实时:开始 MONITOR(专用连接,seconds 秒后自动停止)。 */
  redisMonitorStart: (id: string, seconds: number, filter: TabTypes.RedisMonitorFilter) =>
    Db.redisMonitorStart(id, seconds, filter) as Promise<string>,
  redisLivePoll: async (session: string, since: number, limit: number) =>
    (await Db.redisLivePoll(session, since, limit)) as TabTypes.RedisLivePoll,
  redisLiveDetail: async (session: string, seq: number) =>
    (await Db.redisLiveDetail(session, seq)) as TabTypes.RedisLiveDetail | null,
  redisLiveSubscribe: (session: string, subs: TabTypes.RedisSub[]) => Db.redisLiveSubscribe(session, subs) as Promise<void>,
  redisLiveUnsubscribe: (session: string, subs: TabTypes.RedisSub[]) => Db.redisLiveUnsubscribe(session, subs) as Promise<void>,
  redisLiveFilter: (session: string, filter: TabTypes.RedisMonitorFilter) => Db.redisLiveFilter(session, filter) as Promise<void>,
  redisLiveClear: (session: string) => Db.redisLiveClear(session) as Promise<void>,
  redisLiveStop: (session: string) => Db.redisLiveStop(session) as Promise<void>,
  redisLiveClose: (session: string) => Db.redisLiveClose(session) as Promise<void>,
  redisPublish: (id: string, channel: string, message: string) => Db.redisPublish(id, channel, message) as Promise<number>,
  /** Redis Lua:EVAL(专用连接,等到脚本结束);`run` 为执行 id,用于 redisEvalAbandon。 */
  redisEval: async (id: string, run: string, req: { script: string; keys: string[]; args: string[] }) =>
    (await Db.redisEval(id, run, req)) as TabTypes.LuaOutcome,
  redisEvalAbandon: (run: string) => Db.redisEvalAbandon(run) as Promise<void>,
  redisScriptKill: async (id: string) => (await Db.redisScriptKill(id)) as TabTypes.LuaKillResult,
  redisClusterEnabled: (id: string) => Db.redisClusterEnabled(id) as Promise<boolean>,
  /** 分析排行榜里的 key 的值(集群模式传所在节点) */
  redisKeyOn: async (id: string, node: string | null, key: string) =>
    (await Db.redisKeyOn(id, node, key)) as TabTypes.RedisKeyValue,
  /** 删除分析排行榜里的 key;返回删掉的个数 */
  redisDeleteKey: (id: string, node: string | null, key: string) => Db.redisDeleteKey(id, node, key) as Promise<number>,
  /** key 详情(TTL、大小);集群模式传所在节点 */
  redisKeyDetailOn: async (id: string, node: string | null, key: string) =>
    (await Db.redisKeyDetailOn(id, node, key)) as TabTypes.KeyDetail,
  /** 元素级编辑(集群模式在所在节点上执行) */
  redisEdit: async (id: string, node: string | null, key: string, edit: TabTypes.RedisEdit) =>
    (await Db.redisEdit(id, node, key, edit)) as TabTypes.RedisEditResult,
  /** 设置 TTL(秒);null 为移除 */
  redisSetTtl: (id: string, node: string | null, key: string, seconds: number | null) =>
    Db.redisSetTtl(id, node, key, seconds) as Promise<void>,
  /** 重命名(RENAMENX,目标已存在时报错) */
  redisRename: (id: string, node: string | null, key: string, newKey: string) =>
    Db.redisRename(id, node, key, newKey) as Promise<void>,
  redisCreateKey: (id: string, node: string | null, spec: TabTypes.RedisNewKey) =>
    Db.redisCreateKey(id, node, spec) as Promise<void>,
  /** Stream 按 ID 范围取一页;`rev` 为倒序(最新的在前) */
  redisStreamRange: async (id: string, node: string | null, key: string, start: string, end: string, count: number, rev: boolean) =>
    (await Db.redisStreamRange(id, node, key, start, end, count, rev)) as TabTypes.RedisStreamPage,
  redisStreamGroups: async (id: string, node: string | null, key: string) =>
    (await Db.redisStreamGroups(id, node, key)) as TabTypes.RedisStreamGroup[],
  /** 按查看格式解码一个值;`b64` 为非 UTF-8 单元格的原始字节。解不出来回退文本 / 十六进制,不抛错 */
  redisDecode: async (text: string, b64: string | null, format: TabTypes.RedisViewFormat) =>
    (await Db.redisDecode(text, b64, format)) as TabTypes.RedisDecoded,
  /** 表结构对比:脚本让目标库与源库一致(删除类语句已注释)。 */
  schemaDiff: async (kind: DbKind, sourceId: string, targetId: string) =>
    (await Db.schemaDiff(kind, sourceId, targetId)) as DiffReport,
  /** 数据对比:两张表的结构对照(主键、唯一键、共同列)。 */
  dataDiffInspect: async (kind: DbKind, source: DataDiffSide, target: DataDiffSide) =>
    (await Db.dataDiffInspect(kind, source, target)) as DataDiffInspection,
  /** 数据对比:后台开始,返回任务 id;用 dataDiffProgress 轮询。 */
  dataDiffStart: (spec: DataDiffSpec) => Db.dataDiffStart(spec) as Promise<string>,
  dataDiffProgress: (job: string) => Db.dataDiffProgress(job) as DataDiffProgress | null,
  dataDiffCancel: (job: string) => Db.dataDiffCancel(job) as void,
  dataDiffClose: (job: string) => Db.dataDiffClose(job) as void,
  /** 同步脚本(让目标表与源表一致);includeDeletes 为 false 时 DELETE 被注释。 */
  dataDiffScript: (job: string, includeDeletes: boolean) => Db.dataDiffScript(job, includeDeletes) as string,
  /** 跨库迁移:规划(只读两边的结构),给出目标结构、类型映射、提示与预览脚本。 */
  transferPlan: async (opts: TransferOptions) => (await Db.transferPlan(opts)) as TransferPlan,
  /** 跨库迁移:后台开始,返回任务 id;用 transferProgress 轮询。 */
  transferStart: (opts: TransferOptions) => Db.transferStart(opts) as Promise<string>,
  transferProgress: (job: string) => Db.transferProgress(job) as TransferProgress | null,
  transferCancel: (job: string) => Db.transferCancel(job) as void,
  /** 执行计划(树 + 原始输出);`analyze` 会真正执行,只接受只读语句。 */
  explainPlan: async (kind: DbKind, id: string, sql: string, analyze: boolean, run: string | null = null) =>
    (await Db.explainPlan(kind, id, sql, analyze, run)) as Plan,
  /** 索引建议:规则候选(`withAi` 时再请 AI 补充)并验证;只读 / 回滚,不建任何东西。 */
  indexAdvise: async (kind: DbKind, id: string, sql: string, withAi: boolean) =>
    (await Db.indexAdvise(kind, id, sql, withAi)) as IndexAdvice,
  /** 补全用的外键(物理 + 按命名推断)。 */
  foreignKeys: async (kind: DbKind, id: string) => (await Db.foreignKeys(kind, id)) as ForeignKey[],
  /** 低基数列的实际取值(最多 30 个);不是枚举类的列为 null。 */
  distinctValues: async (kind: DbKind, id: string, table: string, column: string, dataType: string) =>
    (await Db.distinctValues(kind, id, table, column, dataType)) as string[] | null,
  /** 补全 JSON 键名用的键树(取前若干行推断,只读 + 限时);只做 PG,其他库为 null。 */
  jsonKeyTree: async (kind: DbKind, id: string, table: string, column: string) =>
    (await Db.jsonKeyTree(kind, id, table, column)) as TabTypes.JsonKeyTree | null,
  diagSections: (kind: DbKind) => Db.diagSections(kind) as DiagSection[],
  diagRun: async (kind: DbKind, id: string, section: string) => (await Db.diagRun(kind, id, section)) as DiagResult,
  diagAct: (kind: DbKind, id: string, action: DiagAction, args: string[]) =>
    Db.diagAct(kind, id, action, args) as Promise<void>,
};

/** 写操作记录(写日志)。 */
export const journal = {
  newId: () => Journal.newId() as string,
  record: async (entry: Record<string, unknown>) => (await Journal.record(entry)) as string | null,
  list: async (connId: string, filter: JournalFilter | null) => (await Journal.list(connId, filter ?? null)) as JournalSummary[],
  get: async (connId: string, id: string) => (await Journal.get(connId, id)) as JournalDetail | null,
  undoable: async (connId: string) => (await Journal.undoable(connId)) as [string, number][],
  undoCheck: async (kind: DbKind, connId: string, id: string) => (await Journal.undoCheck(kind, connId, id)) as UndoCheck,
  export: (connId: string, filter: JournalFilter | null, format: "md" | "csv") =>
    Journal.export(connId, filter ?? null, format) as Promise<string>,
  clear: (connId: string | null) => Journal.clear(connId) as Promise<void>,
  settings: () => Journal.settings() as JournalSettings,
  saveSettings: (s: JournalSettings) => Journal.saveSettings(s) as JournalSettings,
};

export const erd = {
  schema: async (kind: DbKind, id: string) => (await Erd.schema(kind, id)) as ErdSchema,
  build: (tables: string[], columns: ColumnsByTable, schema: ErdSchema, opts: ErdBuildOptions) =>
    Erd.build(tables, columns, schema, opts) as ErdGraph,
  layout: (graph: ErdGraph) => Erd.layout(graph) as Rects,
  resolve: (rects: Rects, fixed: string | null) => Erd.resolve(rects, fixed) as Rects,
  matchTables: (query: string, tables: string[], columns: ColumnsByTable, fks: ForeignKey[]) =>
    Erd.matchTables(query, tables, columns, fks) as string[],
};

export const sql = {
  format: (s: string) => Sql.format(s),
  /** 按连接所用数据库的词法切分(注释、引号规则各不相同) */
  statements: (doc: string, kind: DbKind) => Sql.statements(doc, kind),
  currentStatement: (doc: string, caret: number, kind: DbKind) => Sql.currentStatement(doc, caret, kind),
  isQuery: (s: string) => Sql.isQuery(s),
  isReadOnly: (doc: string) => Sql.isReadOnly(doc),
  /** 一条 Redis 命令会不会改数据(认不出的按会写处理) */
  redisMayWrite: (cmd: string) => Sql.redisMayWrite(cmd),
  /** `strict`(prod 连接):带 WHERE 的 UPDATE / DELETE 也列出,执行前确认并预估影响范围 */
  analyze: (doc: string, strict = false) => Sql.analyze(doc, strict) as RiskFinding[],
  /** MySQL:另把改表结构的语句列出(带 schemaChange / assessOnly),执行前评估锁表与重建风险 */
  analyzeMysql: (doc: string, strict = false) => Sql.analyzeMysql(doc, strict) as RiskFinding[],
  /** 整份脚本从严审查(导入到 prod 前),后台线程上算,不冻界面 */
  reviewScript: async (doc: string, kind: DbKind) => (await Sql.reviewScript(doc, kind === "mysql")) as RiskFinding[],
  analyzeRedis: (cmd: string, strict: boolean) => Sql.analyzeRedis(cmd, strict) as RiskFinding[],
  analyzeLua: (script: string) => Sql.analyzeLua(script) as TabTypes.LuaAnalysis,
  keySlots: (keys: string[]) => Sql.keySlots(keys) as TabTypes.LuaSlotCheck,
  ident: (name: string, kind: DbKind) => Sql.ident(name, kind),
  literal: (value: string, kind: DbKind) => Sql.literal(value, kind),
  pageSql: (table: string, page: number, pageSize: number, kind: DbKind, sortCol?: string | null, desc?: boolean) =>
    Sql.pageSql(table, page, pageSize, kind, sortCol ?? null, desc ?? null),
  guessTableName: (s: string) => Sql.guessTableName(s),
  /** SQL 里的 `:name` 参数(去重,按出现顺序)。 */
  findParams: (s: string) => Sql.findParams(s) as string[],
  /** 代入参数值:数字原样、NULL 为空值,其余写成转义后的字符串。 */
  bindParams: (s: string, values: Record<string, string>, kind: DbKind) => Sql.bindParams(s, values, kind) as string,
};

export const prefsStore = {
  load: () => NativePrefs.load() as Prefs,
  save: (p: Prefs) => NativePrefs.save(p),
  setCoreLocale: (locale: string) => NativePrefs.setCoreLocale(locale),
  appVersion: () => NativePrefs.appVersion(),
};

export const ai = {
  status: () => Ai.status() as AiStatus,
  settings: () => Ai.settings() as AiSettings,
  saveSettings: (s: AiSettings) => Ai.saveSettings(s) as AiSettings,
  testConfig: (provider: ProviderConfig, model: string) => Ai.testConfig(provider, model),
  listModels: async (provider: ProviderConfig) => (await Ai.listModels(provider)) as string[],
  knowledge: () => Ai.knowledge() as KnowledgeDoc,
  /** `connId`:对话绑定的连接(历史里的结果表按它决定能否发出、怎么遮罩)。 */
  chat: (messages: { role: string; content: string; parts?: unknown[] }[], connId: string | null, onEvent: (e: ChatEvent) => void) =>
    Ai.chat(messages, connId, (e) => onEvent(e as ChatEvent)),
  /** 停止当前对话(回复以已收到的内容结束)。 */
  stopChat: () => Ai.stopChat(),
  /** 表浏览的自然语言筛选:一句话 → 且/或筛选条件。 */
  nlFilter: async (
    connId: string,
    table: string | null,
    question: string,
    columns: { name: string; dataType: string | null }[],
    samples: (string | null)[][],
  ) => (await Ai.nlFilter(connId, table, question, columns, samples)) as NlFilter,
  /** 带工具的对话:AI 可在连接 `id` 上列表、看表结构、跑只读查询。 */
  agentChat: (kind: DbKind, id: string, messages: { role: string; content: string; parts?: unknown[] }[], onEvent: (e: AgentEvent) => void) =>
    Ai.agentChat(kind, id, messages, (e) => onEvent(e as AgentEvent)),
};

// ==== MCP 服务 ====

export const mcp = {
  status: () => Mcp.status() as McpStatus,
  /** 打开 / 关闭本机 MCP 服务(同时启停),返回新状态 */
  setEnabled: async (enabled: boolean) => (await Mcp.setEnabled(enabled)) as McpStatus,
  /** 换新令牌,旧令牌立即失效 */
  resetToken: async () => (await Mcp.resetToken()) as McpStatus,
  /** 订阅等确认的写语句(应用启动时调一次);服务停止时 promise 结束 */
  onRequest: (cb: (r: McpRequest) => void) => Mcp.onRequest((r) => cb(r as McpRequest)),
  /** 回复一条写确认;原生侧 60 秒没回复按拒绝处理 */
  respond: (id: string, approved: boolean) => Mcp.respond(id, approved) as void,
};

// ==== 敏感数据遮罩 ====

export const mask = {
  /** 一份结果每列的遮罩方式(null 不遮罩);`table` 为来源表(手动覆盖按 `表.列` 匹配);
   *  `sql` 为产生结果的查询,给了就按来源列再认一遍(别名、函数里引用的敏感列)。 */
  plan: (connId: string, table: string | null, columns: string[], rows: (string | null)[][], sql: string | null = null) =>
    Mask.plan(connId, table, columns, rows, sql) as (MaskKind | null)[],
  /** 遮罩一个值(NULL 仍是 NULL)。 */
  apply: (kind: MaskKind, value: string | null) => Mask.apply(kind, value) as string | null,
  /** 按 plan 遮罩整份行(复制、导出)。 */
  maskRows: (plan: (MaskKind | null)[], rows: (string | null)[][]) => Mask.maskRows(plan, rows) as (string | null)[][],
  /** 单表查询的来源表,带 JOIN 的为 null。 */
  sourceTable: (sql: string) => Mask.sourceTable(sql) as string | null,
  settings: (connId: string) => Mask.settings(connId) as MaskSettingsView,
  setEnabled: (connId: string, enabled: boolean | null) => Mask.setEnabled(connId, enabled),
  setAutoDetect: (connId: string, on: boolean) => Mask.setAutoDetect(connId, on),
  setOverride: (connId: string, key: string, mode: MaskOverride | null) => Mask.setOverride(connId, key, mode),
  demoMode: () => Mask.demoMode() as boolean,
  setDemoMode: (on: boolean) => Mask.setDemoMode(on),
  detectColumns: (connId: string, columns: ColumnsByTable | null) => Mask.detectColumns(connId, columns) as DetectedColumn[],
};

/** 原生层给用户会话断线的错误加的前缀(见 native/src/runtime.rs 的 LOST_MARK)。 */
const LOST_MARK = "\u0001lost\u0001";

function rawErrorText(e: unknown): string {
  if (e instanceof Error) return e.message;
  return String(e);
}

/** 原生调用抛出的错误 → 给用户看的文案。 */
export function errorText(e: unknown): string {
  const s = rawErrorText(e);
  return s.startsWith(LOST_MARK) ? s.slice(LOST_MARK.length) : s;
}

/** 用户会话断线(之后要重新连接)。 */
export function isConnectionLost(e: unknown): boolean {
  return e !== null && e !== undefined && rawErrorText(e).startsWith(LOST_MARK);
}

// ==== chat ====

export const chat = {
  /** 拼 AI 对话的 system prompt(知识库在原生侧读取,语言跟随界面)。 */
  systemPrompt: (ctx: PromptContext) => Ai.systemPrompt(ctx),
  /** 用户消息里提到的已存在表名,最多 10 张。 */
  mentionedTables: (text: string, tables: string[]) => Ai.mentionedTables(text, tables),
  /** 把 assistant 回复切成文本段与 SQL 段(流式中未闭合的代码块同样识别)。 */
  segments: (content: string) => Ai.segments(content) as ReplySegment[],
  /** 常用服务商预设。 */
  presets: () => Ai.presets() as ProviderPreset[],
};

import type { PromptContext, ProviderPreset, ReplySegment } from "./types";

// ==== shell ====
// 工作区外壳:保存对话框写文件、导出格式渲染。

import { Shell } from "datum/native";

/** 文本类导出格式(由 `renderExport` 渲染)。 */
export type TextExportFormat = "csv" | "json" | "sql" | "markdown";
export type ExportFormat = TextExportFormat | "xlsx";

export const shell = {
  /** 系统保存对话框(默认下载目录)写入文本;返回写入的路径,取消为 null。 */
  saveText: (fileName: string, text: string) => Shell.saveText(fileName, text),
  /** 系统保存对话框(默认下载目录)写入字节(如 PNG);返回写入的路径,取消为 null。 */
  saveBytes: (fileName: string, bytes: Uint8Array) => Shell.saveBytes(fileName, bytes),
  /** 结果行写成 Excel 文件并弹出保存对话框;返回路径,取消时为 null。 */
  saveXlsx: (fileName: string, table: string, columns: string[], rows: (string | null)[][]) =>
    Shell.saveXlsx(fileName, table, columns, rows),
  /** 结果行 → 导出文本(CSV / JSON / Markdown / 每行一条 INSERT)。 */
  renderExport: (format: TextExportFormat, table: string, columns: string[], rows: (string | null)[][], kind: DbKind) =>
    Shell.renderExport(format, table, columns, rows, kind),
  /** 文件名友好的时间戳 `YYYYMMDD_HHmmss`。 */
  fileTimestamp: () => Shell.fileTimestamp(),
  /** 导出整表:先弹保存对话框,再由原生层逐行写文件(数据不经过界面)。取消时为 null。 */
  exportTable: async (kind: DbKind, id: string, table: string, format: ExportFormat, fileName: string) =>
    (await Shell.exportTable(kind, id, table, format, fileName)) as { path: string; rows: number } | null,
  /** 导出整库为 SQL 文件(同上,逐表逐行写入);返回路径,取消为 null。 */
  exportDatabase: (kind: DbKind, id: string, tables: string[], fileName: string) =>
    Shell.exportDatabase(kind, id, tables, fileName) as Promise<string | null>,
};

// ==== dialogs ====

import { Dialogs as NativeDialogs } from "datum/native";
import type { AiProtocolOption } from "./types";

export const dialogsNative = {
  /** 系统打开文件框,返回绝对路径;取消为 null。 */
  pickFile: (title: string, filterName: string | null, extensions: string[]) =>
    NativeDialogs.pickFile(title, filterName, extensions),
  aiProtocols: () => NativeDialogs.aiProtocols() as AiProtocolOption[],
};

// ==== tab ====

import { Grid } from "datum/native";
import type * as TabTypes from "./types";

type GridCell = string | null;

/** 结果网格与编辑器的纯计算(datum-core 的 grid / completion / sql::build)。 */
/** 已经传给原生侧的补全结构(按连接):引用没变就不再传。 */
const sentSchemas = new Map<string, { tables: string[]; columns: ColumnsByTable | null; fks: ForeignKey[] | null; rev: number }>();
let schemaRev = 0;

/** 各份列结构的表名(小写 + 是否只含字母数字下划线),按引用缓存。 */
const tableNames = new WeakMap<ColumnsByTable, { name: string; lower: string; plain: boolean }[]>();

/** 只留语句里提到过名字的表。取值 / JSON 键名位置只会用到语句引用的表,
 *  不必每敲一个字都把整库列结构传给原生侧再解析一遍。 */
export function mentionedTables(text: string, columns: ColumnsByTable): ColumnsByTable {
  let names = tableNames.get(columns);
  if (!names) {
    names = Object.keys(columns).map((name) => {
      const lower = name.toLowerCase();
      return { name, lower, plain: /^[a-z0-9_]+$/.test(lower) };
    });
    tableNames.set(columns, names);
  }
  // 名字里的引号在 SQL 里写成两个
  const lowerText = text.toLowerCase().replaceAll('""', '"').replaceAll("``", "`");
  const words = new Set(lowerText.match(/[a-z0-9_]+/g) ?? []);
  const out: ColumnsByTable = {};
  for (const { name, lower, plain } of names) {
    if (plain ? words.has(lower) : lowerText.includes(lower)) out[name] = columns[name];
  }
  return out;
}

export const grid = {
  classifyCell: (value: GridCell, dataType: string | null) =>
    Grid.classifyCell(value, dataType) as TabTypes.CellStyle,
  colAlign: (dataType: string | null) => Grid.colAlign(dataType) as TabTypes.ColAlign,
  sortOrder: (rows: GridCell[][], colIx: number, descending: boolean) => Grid.sortOrder(rows, colIx, descending),
  filterIndices: (rows: GridCell[][], columns: string[], filters: TabTypes.FilterRow[], conj: TabTypes.Conj) =>
    Grid.filterIndices(rows, columns, filters, conj),
  filtersSignature: (filters: TabTypes.FilterRow[], conj: TabTypes.Conj) => Grid.filtersSignature(filters, conj),
  toCsv: (columns: string[], rows: GridCell[][]) => Grid.toCsv(columns, rows),
  toMarkdown: (columns: string[], rows: GridCell[][]) => Grid.toMarkdown(columns, rows),
  buildInsertRow: (table: string, columns: string[], values: GridCell[], kind: DbKind) =>
    Grid.buildInsertRow(table, columns, values, kind),
  buildInsert: (table: string, columns: string[], kind: DbKind) => Grid.buildInsert(table, columns, kind),
  /** 编辑器补全。整库结构按 `key`(连接 id)缓存在原生侧:表、列、外键的引用都没变时只传版本号,
   *  不必每敲一个字都把整库结构传过去再解析一遍。 */
  completions: (
    kind: DbKind,
    text: string,
    caret: number,
    tables: string[],
    columns: ColumnsByTable | null,
    explicit: boolean,
    fks: ForeignKey[] | null = null,
    key = "",
  ): TabTypes.CompletionResult | null => {
    const prev = sentSchemas.get(key);
    const same = !!prev && prev.tables === tables && prev.columns === columns && prev.fks === fks;
    const rev = same ? prev.rev : ++schemaRev;
    if (!same) sentSchemas.set(key, { tables, columns, fks, rev });
    const ask = (full: boolean) =>
      Grid.completionsCached(kind, text, caret, key, rev, full ? tables : null, full ? columns : null, explicit, full ? fks : null) as
        | (TabTypes.CompletionResult & { needSchema?: boolean })
        | null;
    let r = ask(!same);
    if (r?.needSchema) r = ask(true);
    return r;
  },
  /** 表浏览带服务端筛选的分页 SQL(没有有效条件时与普通分页相同)。 */
  filteredPageSql: (
    table: string,
    page: number,
    pageSize: number,
    kind: DbKind,
    sortCol: string | null,
    desc: boolean | null,
    filters: TabTypes.FilterRow[],
    conj: TabTypes.Conj,
    types: Record<string, string>,
  ) => Grid.filteredPageSql(table, page, pageSize, kind, sortCol, desc, filters, conj, types) as string,
  /** 光标是否在某列的取值位置(`col = '…`、`col IN (…`)。 */
  valueContext: (text: string, caret: number, columns: ColumnsByTable | null) =>
    Grid.valueContext(text, caret, columns && mentionedTables(text, columns)) as ValueContext | null,
  /** 光标是否在 JSON 列的键名位置(`col->'…`)。 */
  jsonKeyContext: (text: string, caret: number, columns: ColumnsByTable | null) =>
    // 没有 `->` 就不可能在键名位置
    (columns && text.includes("->")
      ? Grid.jsonKeyContext(text, caret, mentionedTables(text, columns))
      : null) as TabTypes.JsonKeyContext | null,
  /** 无损解析 JSON(保留键顺序与数字原文);失败给出位置与原因。 */
  jsonParse: (text: string) => Grid.jsonParse(text) as TabTypes.JsonParse,
  /** 以 `{` / `[` 开头且能解析:没有列类型时据此判断是否 JSON 文档。 */
  isJsonDocument: (text: string) => Grid.isJsonDocument(text),
  /** 格式化(2 空格缩进)或压缩成一行;不是合法 JSON 时抛错。 */
  jsonFormat: (text: string, pretty: boolean) => Grid.jsonFormat(text, pretty),
  /** 路径处的值(复制用):标量为文本,对象 / 数组为格式化 JSON;路径不存在为 null。 */
  jsonValueAt: (text: string, path: TabTypes.JsonPath) => Grid.jsonValueAt(text, path),
  /** 字段路径的写法:PG 为 `"col"->'a'->>'b'`,MySQL / SQLite 为 `$.a.b`。 */
  jsonPathText: (kind: DbKind, column: string, path: TabTypes.JsonPath) => Grid.jsonPathText(kind, column, path),
  uppercaseKeywordBefore: (text: string, caret: number) =>
    Grid.uppercaseKeywordBefore(text, caret) as { start: number; end: number; text: string } | null,
};

/** Redis:读取一个 key 的值(表格形态)与详情。 */
export async function redisKey(id: string, key: string) {
  return (await Db.redisGetKey(id, key)) as [TabTypes.RedisKeyValue, TabTypes.KeyDetail];
}

/** 用表单当前参数(不保存)列出实例下的库(新建/编辑连接时下拉选库)。 */
export const probeDatabases = async (conn: import("./types").Connection, password: string | null) =>
  withHostTrust(async () => (await NativeDialogs.probeDatabases(conn, password)) as string[]);

/** 测试数据生成。 */
export const testData = {
  /** 分析一张表:自动方案(行数 100、随机种子)、父表为空的外键、生成器类型。 */
  analyze: async (kind: DbKind, id: string, table: string, locale: TdLocale) =>
    (await TestData.analyze(kind, id, table, locale)) as TdAnalysis,
  /** 改选生成器类型时的默认参数(按列的类型收口);类型名不认识为 null。 */
  generatorFor: (column: TdColumnMeta, kind: string) => TestData.generatorFor(column, kind) as TdGenerator | null,
  /** 实际插入时的前 10 行。 */
  preview: async (kind: DbKind, id: string, plan: TdPlan) => (await TestData.preview(kind, id, plan)) as TdPreview,
  /** 整份 INSERT 文本(最多 1000 行)。 */
  insertSql: (kind: DbKind, id: string, plan: TdPlan) => TestData.insertSql(kind, id, plan) as Promise<string>,
  /** 后台插入;用 progress 轮询。 */
  start: (kind: DbKind, id: string, plan: TdPlan) => TestData.start(kind, id, plan) as Promise<void>,
  progress: (id: string) => TestData.progress(id) as TdProgress | null,
  /** 取消:回滚当前事务。 */
  cancel: (id: string) => TestData.cancel(id),
  /** 让 AI 按建表语句建议生成器(只发结构)。 */
  aiSuggest: async (kind: DbKind, id: string, table: string) => (await TestData.aiSuggest(kind, id, table)) as TdAiSuggestion,
  randomSeed: () => TestData.randomSeed() as number,
};
