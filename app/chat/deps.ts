// AI 面板依赖的外部能力(连接、表结构、执行、标签页、设置、剪贴板)集中在这里。
// 页面与动作只经这里调用;测试入口替换其中的函数,做到不碰真实连接与数据库。

import { Clipboard } from "nsh";
import { openSettings } from "../dialogs/index";
import { chat as chatNative, db, type ExportFormat, grid } from "../lib/native";
import type { ColumnsByTable, Connection, DbKind, Env, QueryResult, TableDetail } from "../lib/types";
import { activate, conns, loadTables, refreshTables } from "../store/conns";
import { journalIdsOf, recordWrite } from "../store/journal";
import { maxRows } from "../store/prefs";
import { setAiFullscreen, workspace } from "../store/workspace";
import { activeSelectionText, insertAndRun, newQueryTab } from "../tab/index";
import { copyText, saveRows } from "../workspace/ops";

export const chatDeps = {
  /** 切到某个连接(点通知回到那段对话时用)。 */
  activate: (connId: string): void => activate(connId),
  /** AI 面板此刻看得见(侧边打开或全屏工作台)。 */
  panelVisible: (): boolean => workspace.aiOpen() || workspace.aiFullscreen(),
  /** 连接的环境(prod 上执行前从严审查、确认框标出环境);连接已删时为 undefined。 */
  envOf: (connId: string): Env | undefined => conns.get(connId)?.env,
  /** 当前连接(当前 tab 的连接,否则侧栏聚焦的连接)。 */
  headConn: (): Connection | undefined => workspace.headConn(),
  /** 当前 tab 正在浏览的表(零成本的上下文来源)。 */
  currentTable: (): { connId: string; table: string } | null => {
    const tab = workspace.activeTab();
    return tab && tab.kind === "table" && tab.table ? { connId: tab.connId, table: tab.table } : null;
  },
  /** 连接的表清单(有缓存用缓存,否则加载)。 */
  tables: async (connId: string): Promise<string[]> => {
    const cached = conns.tables(connId);
    return cached && cached.length > 0 ? cached : loadTables(connId);
  },
  /** 全库列速览(可能尚未加载)。 */
  columns: (connId: string): ColumnsByTable | null => conns.columns(connId) ?? null,
  tableDetail: (kind: DbKind, connId: string, table: string): Promise<TableDetail> =>
    db.tableDetail(kind, connId, table),
  query: (kind: DbKind, connId: string, sql: string): Promise<QueryResult> => db.query(kind, connId, sql, maxRows()),
  /** 只读会话里执行(整段只读的 SQL 走这里,作为最后一道保险)。 */
  queryReadOnly: (kind: DbKind, connId: string, sql: string): Promise<QueryResult> =>
    db.queryReadOnly(kind, connId, sql, maxRows()),
  /** 表结构变更后刷新对象列表。 */
  refreshTables: (connId: string): void => {
    void refreshTables(connId);
  },
  /** 执行写语句前的撤销准备。 */
  undoPrepare: db.undoPrepare,
  /** 在一个事务里执行若干语句(撤销用)。 */
  importSql: (kind: DbKind, connId: string, statements: string[]): Promise<unknown> => db.importSql(kind, connId, statements),
  /** 写操作留痕(写操作记录;内容从不交给 AI)。 */
  recordWrite,
  journalIdsOf,
  /** 写语句的影响范围预估(执行确认框用);改写不了的语句为 null。 */
  writeImpact: db.writeImpact,
  /** 「在编辑器中打开」:退出对话工作台,在该连接上新开查询 tab 并填入 SQL(不执行)。 */
  openQuery: (sql: string, connId: string): void => {
    setAiFullscreen(false);
    activate(connId);
    newQueryTab(sql);
  },
  systemPrompt: chatNative.systemPrompt,
  insertAndRun,
  activeSelectionText,
  openSettings: () => openSettings("ai"),
  copy: (text: string): void => {
    void Clipboard.writeText(text);
  },
  /** 结果表复制为 CSV(带提示)。 */
  copyCsv: (columns: string[], rows: (string | null)[][]): void => {
    void copyText(grid.toCsv(columns, rows));
  },
  /** 结果表导出成文件(弹出保存对话框),文件名以 `result` 开头。 */
  exportRows: (format: ExportFormat, columns: string[], rows: (string | null)[][]): void => {
    void saveRows(format, "result", columns, rows, workspace.headConn()?.kind ?? "pg");
  },
};
