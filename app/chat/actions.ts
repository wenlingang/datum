// AI 面板的动作:会话 key、绑定连接、发送(按需拉表结构后拼 system prompt)、
// SQL 卡片的直接执行(结果以隐藏消息回灌对话)与「编辑器运行」。对应 GPUI 版 chat/mod.rs 的逻辑部分。

import { signal } from "nsh";
import { AlertDialog } from "nsh/base";
import { t } from "nsh/i18n";
import { chat as chatNative, errorText, sql as sqlNative } from "../lib/native";
import { notifyWhenAway, onNotificationPress } from "../lib/notify";
import { type Connection, supportsSql, type TableDetail, type ToolDetail, type UndoPrep } from "../lib/types";
import {
  aiStore,
  appendMessage,
  bindConvo,
  type BoundConn,
  deleteConvo,
  newConvo,
  noteSqlError,
  type ReplyOutcome,
  selectConvo,
  sendMessage,
  setPendingRef,
  takeLastUserTurn,
} from "../store/ai";
import { hideInDemo } from "../store/privacy";
import { toast } from "../store/toast";
import { setAiOpen } from "../store/workspace";
import { clearCardsOf } from "./cards";
import { chatDeps } from "./deps";

/** 执行结果在对话里保留的行数。 */
const RESULT_ROWS = 200;
/** 按需拉取过的表结构(key = connId:table),对话期间复用;清空对话时丢弃。 */
const details = new Map<string, TableDetail>();
/** 发送前在拉表结构:此时不允许再发。 */
const preparing = signal(false);
/** 正在拉表结构、还没交给 AI 的那条消息:用户消息先上屏,下方显示「正在读取表结构…」。
 *  交给 sendMessage(由它正式追加用户消息)前清掉。 */
const pendingSend = signal<{ key: string; text: string } | null>(null);
/** 准备失败时要放回输入框的原文(输入文本 + 引用);ChatPanel 取走后清掉。 */
const restore = signal<{ typed: string; quoted: string | null } | null>(null);

/** 会话 `key` 正在准备发送的消息正文;没有为 null。 */
export function preparingText(key: string | null): string | null {
  const p = pendingSend();
  return p && p.key === key ? p.text : null;
}

/** 准备失败、待放回输入框的原文。 */
export const restoreDraft = () => restore();
export const clearRestoreDraft = () => restore.set(null);

/** 正在拉表结构或接收回复:此时不能开新对话、切历史。 */
export function generating(): boolean {
  return preparing() || aiStore.streamingKey() !== null;
}

/** 「连接名 / 库名」;SQLite 显示文件名。 */
export function connLabel(c: Connection): string {
  let db: string;
  if (c.kind === "sqlite") {
    const name = (c.filePath ?? "").split(/[\\/]/).pop();
    db = name ? hideInDemo(name) : "—";
  } else {
    db = c.database || "—";
  }
  return `${c.name} / ${db}`;
}

/** 会话 key:当前连接正在进行的那段对话。切表、开新查询 tab 都不打断它。 */
export function convoKey(): string | null {
  const c = chatDeps.headConn();
  return c ? aiStore.activeKey(c.id) : null;
}

/** 会话绑定的连接。类型、名称、库名按连接现在的配置写:绑定时存下的在改过连接后就不对了。 */
export function boundOf(key: string | null): BoundConn | null {
  const bound = aiStore.convo(key)?.bound ?? null;
  const conn = chatDeps.headConn();
  return bound && conn?.id === bound.connId ? { ...bound, kind: conn.kind, label: connLabel(conn) } : bound;
}

/** SQL 的目标连接:会话已绑定的连接,否则当前的关系库连接。 */
export function target(): BoundConn | null {
  const key = convoKey();
  if (!key) return null;
  const bound = boundOf(key);
  if (bound) return bound;
  const conn = chatDeps.headConn();
  if (!conn || !supportsSql(conn.kind)) return null;
  return { connId: conn.id, kind: conn.kind, label: connLabel(conn) };
}

export function canSend(): boolean {
  return aiStore.ready() && target() !== null && aiStore.streamingKey() === null && !preparing() && convoKey() !== null;
}

/** 消息正文:输入文本 + 引用的 SQL。 */
export function composeText(typed: string, quoted: string | null): string {
  if (quoted === null) return typed;
  return `${typed ? `${typed}\n\n` : ""}${t("chat.quoted_sql")}\n\`\`\`sql\n${quoted}\n\`\`\``;
}

/**
 * 发送:输入框文本(或快捷动作文本)+ 引用 SQL。schema 上下文按需拉取后再发。
 * 返回是否已受理(受理后调用方清空输入框)。
 */
export function sendText(typed: string): boolean {
  const text = typed.trim();
  const pending = aiStore.pendingRef();
  if ((!text && pending === null) || !canSend()) return false;
  const key = convoKey();
  const to = target();
  if (!key || !to) return false;
  const finalText = composeText(text, pending);
  if (!aiStore.convo(key)?.bound) bindConvo(key, to);
  setPendingRef(null);
  preparing.set(true);
  void prepareAndSend(key, to, finalText, { typed: text, quoted: pending }).finally(() => preparing.set(false));
  return true;
}

/** `original`:准备失败时放回输入框的原文。 */
async function prepareAndSend(key: string, to: BoundConn, text: string, original: { typed: string; quoted: string | null }) {
  // 先把用户消息上屏(拉表结构在大库上要好几秒)
  pendingSend.set({ key, text });
  let prompt: string;
  try {
    let tables: string[] = [];
    try {
      tables = await chatDeps.tables(to.connId);
    } catch {
      tables = [];
    }
    const current = chatDeps.currentTable();
    const wanted = chatNative.mentionedTables(text, tables);
    if (current && current.connId === to.connId && !wanted.includes(current.table)) wanted.unshift(current.table);
    for (const name of wanted) {
      const k = `${to.connId}:${name}`;
      if (details.has(k)) continue;
      try {
        details.set(k, await chatDeps.tableDetail(to.kind, to.connId, name));
      } catch {
        // 拉不到的表结构跳过,不影响对话
      }
    }
    const prefix = `${to.connId}:`;
    const own: Record<string, TableDetail> = {};
    for (const [k, d] of details) if (k.startsWith(prefix)) own[k.slice(prefix.length)] = d;
    prompt = chatDeps.systemPrompt({
      kind: to.kind,
      database: to.label,
      tables,
      details: own,
      columns: chatDeps.columns(to.connId),
    });
  } catch (e) {
    // 没发出去:撤下上屏的消息,原文放回输入框,不让用户重打
    pendingSend.set(null);
    restore.set(original);
    toast.error(t("chat.prepare_failed", { error: errorText(e) }));
    return;
  }
  pendingSend.set(null);
  // 关系库:AI 可以自己列表、看表结构、跑只读查询
  const outcome = await sendMessage(key, prompt, text, supportsSql(to.kind) ? { kind: to.kind, connId: to.connId } : undefined);
  replyFinished(key, to, outcome);
}

/** 点通知:打开 AI 面板并切到那段对话。 */
function openNotifiedConvo(id: string) {
  const key = id.slice("ai:".length);
  const connId = aiStore.convo(key)?.bound?.connId;
  setAiOpen(true);
  if (connId) {
    chatDeps.activate(connId);
    selectConvo(connId, key);
  }
}

/** 回复结束:面板收着时给应用内提示;窗口不在前台时发系统通知。
 *  只写连接名,不写回复内容:回复里常有查询出来的数据,系统通知会出现在锁屏与通知中心。用户自己停止的不提示。 */
function replyFinished(key: string, to: BoundConn, outcome: ReplyOutcome) {
  if (outcome === "stopped" || outcome === "skipped") return;
  const text = outcome === "error" ? t("chat.reply_failed") : t("chat.reply_done");
  if (!chatDeps.panelVisible()) {
    if (outcome === "error") toast.error(text);
    else toast.success(text);
  }
  onNotificationPress("ai:", openNotifiedConvo);
  void notifyWhenAway(`ai:${key}`, text, to.label);
}

/** 「重新生成」/「重试」:去掉最后一轮,原样重发那条用户消息(引用的 SQL 已在正文里)。 */
export function regenerate() {
  const key = convoKey();
  const to = target();
  if (!key || !to || !canSend()) return;
  const text = takeLastUserTurn(key);
  if (text === null) return;
  preparing.set(true);
  void prepareAndSend(key, to, text, { typed: text, quoted: null }).finally(() => preparing.set(false));
}

/** 开一段新对话:当前对话留在历史里;表结构缓存重新按需加载。 */
export function newConversation() {
  const c = chatDeps.headConn();
  if (!c || generating()) return;
  newConvo(c.id);
  details.clear();
}

/** 切到历史里的某段对话。 */
export function openConversation(key: string) {
  const c = chatDeps.headConn();
  if (!c || generating()) return;
  selectConvo(c.id, key);
  details.clear();
}

/** 这段对话正在准备或接收回复:不能删。 */
const busyConvo = (key: string) => aiStore.streamingKey() === key || pendingSend()?.key === key;

/** 删除一段对话:先确认(写明对话标题),只清掉它自己的卡片状态,其他对话的「已执行」「撤销」不受影响。 */
export async function removeConversation(key: string) {
  const c = chatDeps.headConn();
  if (!c || busyConvo(key)) return;
  const title = aiStore.convo(key)?.title || t("chat.untitled");
  const { action } = await AlertDialog.show({
    title: t("chat.delete_convo_title", { title }),
    description: t("chat.delete_convo_desc"),
    actions: [
      { id: "cancel", label: t("ops.cancel"), role: "cancel" },
      { id: "delete", label: t("chat.delete_convo"), role: "destructive" },
    ],
    closeOnEscape: true,
  });
  // 确认期间开始了回复:不删
  if (action !== "delete" || busyConvo(key)) return;
  const ids = (aiStore.convo(key)?.messages ?? []).map((m) => m.id);
  deleteConvo(c.id, key);
  clearCardsOf(ids);
}


/** 引用编辑器当前选区。 */
export function quoteSelection() {
  const text = chatDeps.activeSelectionText().trim();
  if (!text) {
    toast.error(t("workspace.quote_select_first"));
    return;
  }
  sendToAiPanel(text);
}

/** 把一段 SQL 作为引用并打开 AI 面板。 */
export function sendToAiPanel(text: string) {
  setPendingRef(text);
  setAiOpen(true);
}

function truncateSql(s: string): string {
  const chars = Array.from(s);
  return chars.length > 200 ? `${chars.slice(0, 200).join("")}…` : s;
}

/**
 * SQL 卡片的执行入口:在会话绑定的连接上预切分逐条执行,任一条失败即中止;
 * 结果以隐藏消息回灌对话。整段只读时走只读会话。返回 (是否成功, 摘要)。
 */
export async function executeSql(sql: string): Promise<{ ok: boolean; summary: string; undo: UndoPrep | null }> {
  const key = convoKey();
  const bound = boundOf(key);
  if (!key || !bound) return { ok: false, summary: t("chat.not_bound"), undo: null };
  const stmts = sqlNative.statements(sql, bound.kind);
  const readOnly = sqlNative.isReadOnly(sql);
  // 写语句:先抓会被改动的原始行,生成撤销用的反向语句
  const undo: UndoPrep | null = readOnly
    ? null
    : await chatDeps
        .undoPrepare(bound.kind, bound.connId, sql)
        .catch((e): UndoPrep => ({ statements: [], rows: 0, reason: errorText(e) }));
  const multi = stmts.length > 1;
  const parts: string[] = [];
  let ok = true;
  let affected = 0;
  let failure: string | null = null;
  const started = Date.now();
  /** 最后一条带结果集的查询:在对话里直接显示成表 */
  let table: ToolDetail | undefined;
  for (let i = 0; i < stmts.length; i++) {
    const stmt = stmts[i];
    const label = multi ? t("chat.stmt_n", { n: i + 1 }) : "";
    try {
      const r = readOnly
        ? await chatDeps.queryReadOnly(bound.kind, bound.connId, stmt)
        : await chatDeps.query(bound.kind, bound.connId, stmt);
      if (r.columns.length > 0) table = { sql: stmt, columns: r.columns, rows: r.rows.slice(0, RESULT_ROWS) };
      affected += r.affected ?? 0;
      const brief = sqlNative.isQuery(stmt)
        ? t("chat.returned_rows", { count: r.rows.length })
        : `${t("chat.succeeded")}${r.affected ? t("chat.affected_rows", { count: r.affected }) : ""}`;
      parts.push(label ? t("chat.labeled", { label, brief }) : brief);
    } catch (e) {
      parts.push(t("chat.failed", { label: label || t("chat.execution"), error: errorText(e) }));
      failure = errorText(e);
      noteSqlError(failure, stmt);
      ok = false;
      break;
    }
  }
  // 写操作留痕(只读的不记;写操作记录的内容不会交给 AI)
  if (!readOnly) {
    chatDeps.recordWrite({
      connId: bound.connId,
      source: "ai",
      sql,
      ok,
      affected: ok ? affected : null,
      error: failure,
      elapsedMs: Date.now() - started,
      undo: ok ? undo : null,
    });
  }
  const summary = parts.join(" · ");
  appendMessage(
    key,
    "user",
    `${t("chat.executed_tag")} ${truncateSql(sql)}\n${t("chat.result_label")}${ok ? "✓" : "✗"} ${summary}`,
    true,
    table ? { table } : undefined,
  );
  const lower = sql.toLowerCase();
  if (ok && (lower.includes("create") || lower.includes("drop") || lower.includes("alter"))) {
    chatDeps.refreshTables(bound.connId);
  }
  return { ok, summary, undo: ok ? undo : null };
}

/** 撤销某张卡片执行过的写操作:在一个事务里执行反向语句,并告知 AI。 */
export async function undoCard(cardKeyValue: string, undo: UndoPrep): Promise<boolean> {
  const key = convoKey();
  const bound = boundOf(key);
  if (!key || !bound) return false;
  const sql = undo.statements.join(";\n");
  const undoes = chatDeps.journalIdsOf(undo);
  const started = Date.now();
  try {
    await chatDeps.importSql(bound.kind, bound.connId, undo.statements);
    chatDeps.recordWrite({ connId: bound.connId, source: "undo", sql, ok: true, affected: undo.rows, elapsedMs: Date.now() - started, undoes });
    appendMessage(key, "user", `${t("chat.undone_tag")} ${t("chat.undone_rows", { rows: undo.rows })}`, true);
    return true;
  } catch (e) {
    chatDeps.recordWrite({ connId: bound.connId, source: "undo", sql, ok: false, error: errorText(e), elapsedMs: Date.now() - started, undoes });
    toast.error(t("undo.failed", { error: errorText(e) }));
    return false;
  }
}

/** 「编辑器运行」:只在会话绑定的连接上执行。`confirmed` 为卡片已做过破坏性确认。 */
export function runInEditor(sql: string, confirmed: boolean) {
  const key = convoKey();
  const bound = boundOf(key);
  if (!bound) {
    toast.error(t("chat.not_bound"));
    return;
  }
  chatDeps.insertAndRun(sql, bound.connId, confirmed);
}

/** 「让 AI 修复」:上一条执行失败后,请 AI 修正。 */
export function askFix() {
  sendText(t("chat.fix_prompt"));
}

/** 交给 AI 的执行计划最多带多少字符(过长截断,避免撑爆上下文)。 */
const PLAN_MAX_CHARS = 8000;

/**
 * 把一段 SQL 作为引用、连同一段提问发给 AI(编辑器里的「让 AI 修复 / 解读」)。
 * 发不出去(未配置 AI、上一条还在回复等)时保留引用并打开面板,让用户自己发。
 */
function askAiAbout(sql: string, prompt: string) {
  setPendingRef(sql);
  setAiOpen(true);
  if (!sendText(prompt)) toast.info(t("chat.ask_not_sent"));
}

/** 诊断里看到的语句(会话当前 SQL、慢 SQL):请 AI 说明它在做什么、为什么可能慢 / 阻塞,给出优化建议。 */
export function askAiReviewSql(sql: string, context: string) {
  askAiAbout(sql, `${t("chat.review_sql_prompt")}\n\n${context}`);
}

/** 编辑器执行报错:请 AI 说明原因并给出修正后的 SQL。 */
export function askAiFixError(sql: string, error: string) {
  noteSqlError(error, sql);
  askAiAbout(sql, `${t("chat.fix_error_prompt")}\n\n${t("chat.error_label")}\n\`\`\`\n${error}\n\`\`\``);
}

/** 执行计划(EXPLAIN 的结果表)转成文本:单列计划(PG / SQLite)逐行拼接,多列(MySQL)按表格。 */
export function planText(columns: string[], rows: (string | null)[][]): string {
  const cell = (v: string | null) => v ?? "NULL";
  let text =
    columns.length === 1
      ? rows.map((r) => cell(r[0])).join("\n")
      : [columns.join(" | "), ...rows.map((r) => r.map(cell).join(" | "))].join("\n");
  if (text.length > PLAN_MAX_CHARS) text = `${text.slice(0, PLAN_MAX_CHARS)}\n…`;
  return text;
}

/** Explain 的结果:请 AI 解读瓶颈并给出索引等改进建议。 */
export function askAiExplainPlan(sql: string, plan: string) {
  askAiAbout(sql, `${t("chat.explain_plan_prompt")}\n\n${t("chat.plan_label")}\n\`\`\`\n${plan}\n\`\`\``);
}
