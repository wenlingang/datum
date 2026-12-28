import { batch, effect, signal, type Signal } from "nsh";
import { t } from "nsh/i18n";
import { db, errorText } from "../lib/native";
import { askNotifyPermission } from "../lib/notify";
import {
  supportsSql,
  type TransferMode,
  type TransferOptions,
  type TransferPlan,
  type TransferProgress,
  type TransferTablePlan,
} from "../lib/types";
import { activate, conns, loadTables } from "../store/conns";
import { notifyTaskDone } from "../store/taskDone";
import { focusTab, workspace } from "../store/workspace";

const POLL_MS = 150;
/** 选项改动后等这么久再重新规划(连续勾选 / 输入时只规划一次) */
const PLAN_DELAY_MS = 250;

export interface TransferModel {
  readonly kind: "xfer";
  readonly sourceConn: string;
  targetConn: Signal<string | null>;
  /** 勾选的源表(按源库表清单的顺序) */
  selected: Signal<string[]>;
  /** 表清单的搜索 */
  search: Signal<string>;
  mode: Signal<TransferMode>;
  includeIndexes: Signal<boolean>;
  includeForeignKeys: Signal<boolean>;
  stopOnError: Signal<boolean>;
  /** 源表 → 改写的目标表名 */
  renames: Signal<Record<string, string>>;
  /** 源表 → 列名 → 改写的目标类型 */
  overrides: Signal<Record<string, Record<string, string>>>;
  /** 右侧查看的表(源表名) */
  focus: Signal<string | null>;
  plan: Signal<TransferPlan | null>;
  /** 选项改过、新的规划还没出来:界面上的规划已过期,不能据此开始 */
  stale: Signal<boolean>;
  planning: Signal<boolean>;
  planError: Signal<string | null>;
  confirmOpen: Signal<boolean>;
  job: Signal<string | null>;
  progress: Signal<TransferProgress | null>;
  running: Signal<boolean>;
  error: Signal<string | null>;
  timer: ReturnType<typeof setInterval> | undefined;
  planTimer: ReturnType<typeof setTimeout> | undefined;
  planSeq: number;
}

export function isTransferModel(v: unknown): v is TransferModel {
  return !!v && typeof v === "object" && (v as { kind?: string }).kind === "xfer";
}

/** 可选的目标:所有关系库连接(含源库自己:同库内复制要改表名)。 */
export function targetConns() {
  return conns.list().filter((c) => supportsSql(c.kind));
}

/** 新建模型:源为本连接(可带预选的表);目标默认是另一个关系库连接。 */
export function createTransferModel(connId: string, table: string | null): TransferModel {
  const other = targetConns().find((c) => c.id !== connId);
  const m: TransferModel = {
    kind: "xfer",
    sourceConn: connId,
    targetConn: signal(other?.id ?? null),
    selected: signal(table ? [table] : []),
    search: signal(""),
    mode: signal("create"),
    includeIndexes: signal(true),
    includeForeignKeys: signal(true),
    stopOnError: signal(true),
    renames: signal({}),
    overrides: signal({}),
    focus: signal(table),
    plan: signal(null),
    stale: signal(true),
    planning: signal(false),
    planError: signal(null),
    confirmOpen: signal(false),
    job: signal(null),
    progress: signal(null),
    running: signal(false),
    error: signal(null),
    timer: undefined,
    planTimer: undefined,
    planSeq: 0,
  };
  void ensureTables(m);
  return m;
}

async function ensureTables(m: TransferModel) {
  for (const id of new Set([m.sourceConn, m.targetConn()].filter((x): x is string => !!x))) {
    if (!conns.tables(id) && !conns.isLoading(id)) await loadTables(id);
  }
  schedulePlan(m);
}

export function sourceTables(m: TransferModel): string[] {
  return conns.tables(m.sourceConn) ?? [];
}

/** 搜索过滤后的源表。 */
export function visibleTables(m: TransferModel): string[] {
  const q = m.search().trim().toLowerCase();
  const all = sourceTables(m);
  return q ? all.filter((x) => x.toLowerCase().includes(q)) : all;
}

export function options(m: TransferModel, confirmed: boolean): TransferOptions | null {
  const target = m.targetConn();
  const tables = m.selected();
  if (!target || tables.length === 0) return null;
  const renames = m.renames();
  const overrides = m.overrides();
  return {
    sourceId: m.sourceConn,
    targetId: target,
    tables: tables.map((source) => ({
      source,
      target: renames[source]?.trim() || null,
      types: overrides[source] ?? {},
    })),
    mode: m.mode(),
    includeIndexes: m.includeIndexes(),
    includeForeignKeys: m.includeForeignKeys(),
    stopOnError: m.stopOnError(),
    confirmed,
  };
}

/** 选项变了:当前规划与旧的完成结果作废,稍后重新规划。 */
export function schedulePlan(m: TransferModel) {
  if (m.planTimer) clearTimeout(m.planTimer);
  // 还没回来的那次规划按的是旧选项:作废,免得它一到就把 stale 清掉、「开始」短暂可点
  m.planSeq++;
  batch(() => {
    m.stale.set(true);
    if (!m.running()) {
      m.progress.set(null);
      m.error.set(null);
      m.job.set(null);
    }
  });
  m.planTimer = setTimeout(() => {
    m.planTimer = undefined;
    void replan(m);
  }, PLAN_DELAY_MS);
}

export async function replan(m: TransferModel) {
  const seq = ++m.planSeq;
  const opts = options(m, false);
  if (!opts) {
    batch(() => {
      m.plan.set(null);
      m.planError.set(null);
      m.planning.set(false);
      m.stale.set(false);
    });
    return;
  }
  m.planning.set(true);
  try {
    const p = await db.transferPlan(opts);
    if (seq !== m.planSeq) return;
    batch(() => {
      m.plan.set(p);
      m.planError.set(null);
      m.planning.set(false);
      m.stale.set(false);
      const f = m.focus();
      if (!f || !m.selected().includes(f)) m.focus.set(p.tables[0]?.source ?? null);
    });
  } catch (e) {
    if (seq !== m.planSeq) return;
    batch(() => {
      m.plan.set(null);
      m.planError.set(errorText(e));
      m.planning.set(false);
      m.stale.set(false);
    });
  }
}

export function toggleTable(m: TransferModel, table: string, on: boolean) {
  const cur = new Set(m.selected());
  if (on) cur.add(table);
  else cur.delete(table);
  m.selected.set(sourceTables(m).filter((x) => cur.has(x)));
  if (on) m.focus.set(table);
  schedulePlan(m);
}

/** 全选 / 全不选当前搜索出来的表。 */
export function toggleVisible(m: TransferModel, on: boolean) {
  const cur = new Set(m.selected());
  for (const x of visibleTables(m)) {
    if (on) cur.add(x);
    else cur.delete(x);
  }
  m.selected.set(sourceTables(m).filter((x) => cur.has(x)));
  schedulePlan(m);
}

export function setTarget(m: TransferModel, id: string) {
  if (m.running()) return;
  m.targetConn.set(id);
  // 先作废旧目标的规划:新目标的表清单可能要加载一会儿,这期间不能按旧规划开始
  schedulePlan(m);
  void ensureTables(m);
}

export function setMode(m: TransferModel, mode: TransferMode) {
  if (m.running()) return;
  m.mode.set(mode);
  schedulePlan(m);
}

export function setFlag(m: TransferModel, flag: Signal<boolean>, v: boolean) {
  if (m.running()) return;
  flag.set(v);
  schedulePlan(m);
}

export function setRename(m: TransferModel, table: string, name: string) {
  const next = { ...m.renames() };
  if (name.trim() && name.trim() !== table) next[table] = name;
  else delete next[table];
  m.renames.set(next);
  schedulePlan(m);
}

/** 改一列的目标类型;清空或与自动映射相同即恢复自动。 */
export function setColumnType(m: TransferModel, table: string, column: string, type: string, mapped: string) {
  const all = { ...m.overrides() };
  const cols = { ...(all[table] ?? {}) };
  if (type.trim() && type.trim() !== mapped) cols[column] = type.trim();
  else delete cols[column];
  if (Object.keys(cols).length > 0) all[table] = cols;
  else delete all[table];
  m.overrides.set(all);
  schedulePlan(m);
}

export function focusedPlan(m: TransferModel): TransferTablePlan | null {
  const f = m.focus();
  return m.plan()?.tables.find((x) => x.source === f) ?? null;
}

/** 规划好、没有阻止原因、至少一张表能做时可以开始。 */
export function canStart(m: TransferModel): boolean {
  const p = m.plan();
  return !m.running() && !m.planning() && !m.stale() && !!p && !p.blocked && p.tables.some((x) => !x.error);
}

/** 写 staging / prod 或要删除重建时先确认;否则直接开始。 */
export function requestStart(m: TransferModel) {
  const p = m.plan();
  if (!p || !canStart(m)) return;
  if (p.needsConfirm || p.destructive) m.confirmOpen.set(true);
  else void start(m, false);
}

export async function start(m: TransferModel, confirmed: boolean) {
  const opts = options(m, confirmed);
  m.confirmOpen.set(false);
  if (!opts || m.running()) return;
  void askNotifyPermission();
  batch(() => {
    m.running.set(true);
    m.error.set(null);
    m.progress.set(null);
  });
  try {
    const job = await db.transferStart(opts);
    m.job.set(job);
    if (m.timer) clearInterval(m.timer);
    m.timer = setInterval(() => poll(m), POLL_MS);
    watchClosed(m);
  } catch (e) {
    batch(() => {
      m.running.set(false);
      m.error.set(errorText(e));
    });
  }
}

function poll(m: TransferModel) {
  const job = m.job();
  const p = job ? db.transferProgress(job) : null;
  if (!p || p.done) {
    if (m.timer) clearInterval(m.timer);
    m.timer = undefined;
  }
  batch(() => {
    m.progress.set(p);
    if (!p || p.done) m.running.set(false);
    if (p?.error) m.error.set(p.error);
  });
  if (p?.done) finished(m, p);
}

export function cancel(m: TransferModel) {
  const job = m.job();
  if (job) db.transferCancel(job);
}

/** 正在跑的迁移:它的 tab 被关掉(关闭、关其他、关左右、删连接)时取消任务,不在后台继续写目标库。 */
const runningJobs = new Set<TransferModel>();
let closeWatch = false;

const tabOpen = (m: TransferModel) => workspace.tabs().some((x) => x.state === m);

function watchClosed(m: TransferModel) {
  // 开始请求在途时 tab 已被关掉:直接取消
  if (!tabOpen(m)) return cancel(m);
  runningJobs.add(m);
  if (closeWatch) return;
  closeWatch = true;
  effect(() => {
    const open = new Set(workspace.tabs().map((x) => x.state));
    for (const r of runningJobs) {
      if (!r.running()) runningJobs.delete(r);
      else if (!open.has(r)) {
        runningJobs.delete(r);
        cancel(r);
      }
    }
  });
}

/** 各状态的表数。 */
export function counts(p: TransferProgress) {
  const n = (s: string) => p.tables.filter((x) => x.status === s).length;
  return { done: n("done"), failed: n("failed"), cancelled: n("cancelled"), skipped: n("skipped") };
}

/** 结果的一句话说明(应用内提示与系统通知共用)。用户取消的不提示,这里不处理。 */
function resultText(p: TransferProgress): { level: "success" | "error"; text: string } {
  const c = counts(p);
  if (p.error) return { level: "error", text: t("xfer.toast_error", { error: p.error }) };
  if (c.failed > 0 || p.fkErrors.length > 0) return { level: "error", text: t("xfer.toast_partial", { done: c.done, failed: c.failed + p.fkErrors.length }) };
  return { level: "success", text: t("xfer.toast_done", { done: c.done }) };
}

/** 完成:目标库表清单刷新;和其他长任务同一规则(用户取消的不提示;窗口在前台、且不在这个 tab 上时给应用内提示,
 *  窗口不在前台时发系统通知,点通知切回这个 tab)。 */
function finished(m: TransferModel, p: TransferProgress) {
  const target = m.targetConn();
  if (target) void loadTables(target);
  // 目标库变了(表已建好):按现状重新规划,再点开始时看到的动作才对;汇总保留
  m.stale.set(true);
  void replan(m);
  if (p.cancelled) return;
  const r = resultText(p);
  const src = conns.get(m.sourceConn);
  const dst = target ? conns.get(target) : undefined;
  const tab = workspace.tabs().find((x) => x.state === m);
  notifyTaskDone({
    kind: "xfer",
    title: r.text,
    body: t("xfer.notify_body", { source: src?.name ?? "", target: dst?.name ?? "" }),
    level: r.level,
    toastInApp: workspace.activeTab()?.state !== m,
    onPress: () => {
      if (!tab) return;
      activate(tab.connId);
      focusTab(tab);
    },
  });
}

/** 标签标题:带上预选的表名。 */
export function transferTitle(table: string | null): string {
  return table ? t("xfer.title_table", { table }) : t("xfer.title");
}
