// 工作区:标签页、各连接记住的激活 tab、侧栏/详情栏/AI 面板的开合与宽度、tab 重命名。
// 对应 GPUI 版 workspace/mod.rs 的 Workspace 状态部分。
//
// 标签页按连接隔离:中间栏只显示当前聚焦连接的 tab,每个连接各自记住激活的 tab。
// 一个 tab 的内部状态(编辑器文本、结果、分页、暂存编辑…)由 tab/ 自己的模型持有,
// 这里只存 tab 的身份与标题;`state` 字段留给 tab/ 挂它的模型对象。

import { batch, signal, type Signal } from "nsh";
import { AlertDialog } from "nsh/base";
import { t } from "nsh/i18n";
import type { DbKind } from "../lib/types";
import { activate, conns } from "./conns";
import { shortcutLabel } from "./keymap";

export type TabKind =
  /** 表浏览(纯网格,分页);Redis 的 key 也走这里 */
  | "table"
  /** SQL / Redis 查询工作区(编辑器 + 结果) */
  | "query"
  /** ER 图(整库,或 table 为聚焦表) */
  | "erd"
  /** Redis 分析:概览、整库扫描(大 key / 前缀 / TTL / 热 key)、慢日志 */
  | "redis"
  /** Redis 实时:Pub/Sub 订阅与发布、MONITOR(专用连接) */
  | "rlive"
  /** Redis Lua 脚本:编辑、KEYS / ARGV、EVAL(专用连接)、SCRIPT KILL */
  | "rlua"
  /** 关系库诊断(PG / MySQL / SQLite):会话、锁等待、长事务、慢 SQL、索引与空间 */
  | "diag"
  /** 表结构对比:本连接(源)对比另一个同类型的库(目标),生成迁移脚本 */
  | "diff"
  /** 数据对比:本连接的一张表(源)对比同类型库里的一张表(目标),生成同步脚本 */
  | "ddiff"
  /** 跨库迁移:把本连接的若干张表(结构 + 数据)复制到另一个关系库 */
  | "xfer"
  /** 索引建议:一条语句的候选索引与验证结果(PG / MySQL / SQLite) */
  | "index"
  /** 写操作记录:这个连接上执行过的写操作(可撤销、导出) */
  | "journal";

export interface WorkTab {
  /** 稳定 id(标签条 key、记忆激活 tab) */
  readonly id: string;
  readonly kind: TabKind;
  readonly connId: string;
  readonly dbKind: DbKind;
  /** 表浏览的表名(Redis 为 key 名) */
  readonly table: string | null;
  /** 标签标题(查询页可双击重命名,见 canRename) */
  readonly title: Signal<string>;
  /** tab/ 的内部模型(由 tab/ 创建与解释) */
  state: unknown;
}

/** 标签条右侧「过滤 / 导出」工具需要的当前结果信息(由 tab/ 通过 `setResultToolsProvider` 提供)。 */
export interface ResultTools {
  /** 已应用的筛选条件数(> 0 时显示「已筛选 n」胶囊) */
  filterCount: number;
  /** 筛选栏是否展开(过滤按钮的按下态) */
  filterOpen: boolean;
  /** 导出用的数据:已应用筛选后的行;没有行时返回 null(导出按钮置灰) */
  exportData: () => {
    table: string;
    columns: string[];
    rows: (string | null)[][];
    /** 有敏感列时:敏感列遮罩后的行(导出菜单「遮罩敏感列」勾选时用);没有敏感列为 null */
    maskedRows?: (() => (string | null)[][]) | null;
  } | null;
}

/** 侧栏 / AI 面板的宽度与范围(GPUI 版 h_resizable 的 size / size_range)。 */
export const PANEL = {
  sidebar: { size: 320, min: 260, max: 520 },
  ai: { size: 400, min: 280, max: 900 },
} as const;

const tabs = signal<WorkTab[]>([]);
const activeByConn = signal<Record<string, string>>({});
const sidebarOpen = signal(true);
const aiOpen = signal(false);
/** AI 对话铺满主区域(对话工作台):编辑器、标签页与右侧面板收起,侧栏保留 */
const aiFullscreen = signal(false);
const renamingId = signal<string | null>(null);
const sidebarWidth = signal<number>(PANEL.sidebar.size);
const aiWidth = signal<number>(PANEL.ai.size);
const updateAvailable = signal(false);
type ToolsProvider = (tab: WorkTab) => ResultTools | null;
const resultToolsProvider = signal<{ fn: ToolsProvider } | null>(null);
let nextTabId = 1;
/** tab/ 注册:这个 tab 有没有还没提交的暂存编辑(关闭前要确认) */
let stagedGuard: ((tab: WorkTab) => boolean) | null = null;
/** tab/ 注册:这个 tab 有没有能停止的语句在执行(关闭前要问停不停)、怎么停 */
let runningGuard: { running: (tab: WorkTab) => boolean; stop: (tab: WorkTab) => void } | null = null;

export const workspace = {
  tabs: () => tabs(),
  /** 当前聚焦连接的 tab。 */
  visibleTabs: () => {
    const active = conns.activeId();
    return active ? tabs().filter((t) => t.connId === active) : [];
  },
  /** 当前 tab:该连接记住的 tab,记忆失效时回退到该连接最后一个 tab。 */
  activeTab: (): WorkTab | undefined => {
    const visible = workspace.visibleTabs();
    const active = conns.activeId();
    if (!active) return undefined;
    const remembered = activeByConn()[active];
    return visible.find((t) => t.id === remembered) ?? visible[visible.length - 1];
  },
  /** 顶栏 / AI 用的「当前连接」:当前 tab 的连接,否则侧栏聚焦的连接。 */
  headConn: () => conns.get(workspace.activeTab()?.connId) ?? conns.active(),
  sidebarOpen: () => sidebarOpen(),
  aiOpen: () => aiOpen(),
  aiFullscreen: () => aiFullscreen(),
  /** 正在双击重命名的 tab id。 */
  renamingId: () => renamingId(),
  sidebarWidth: () => sidebarWidth(),
  aiWidth: () => aiWidth(),
  /** 有新版本可装(顶栏设置按钮上的红点)。 */
  updateAvailable: () => updateAvailable(),
  /** 当前 tab 的结果工具信息;tab/ 未提供或无结果时为 null(不显示过滤 / 导出)。 */
  resultTools: (): ResultTools | null => {
    const tab = workspace.activeTab();
    const provider = resultToolsProvider();
    return tab && provider ? provider.fn(tab) : null;
  },
};

export function newTabId() {
  return `tab-${nextTabId++}`;
}

/** 加入并激活一个 tab(同时聚焦它的连接)。 */
export function addTab(tab: WorkTab) {
  batch(() => {
    tabs.update((l) => [...l, tab]);
    activate(tab.connId);
    focusTab(tab);
  });
}

/** 各连接记住的激活 tab(id),会话保存用。 */
export const activeTabIds = () => activeByConn();

/** 恢复上次的会话:一次放回全部 tab 与各连接记住的激活 tab(不切换当前连接)。 */
export function restoreTabs(list: WorkTab[], active: Record<string, string>) {
  batch(() => {
    tabs.set(list);
    activeByConn.set(active);
  });
}

export function focusTab(tab: WorkTab) {
  activeByConn.update((m) => ({ ...m, [tab.connId]: tab.id }));
}

/** 标签栏里用方向键切过去的 tab(id):它的主体挂载时不让编辑器抢键盘焦点,焦点留在标签栏上继续切。只管下一次挂载。 */
let keyboardSwitchedTabId: string | null = null;

/** 用方向键切 tab 前调用(先于 focusTab)。 */
export function markKeyboardTabSwitch(id: string) {
  keyboardSwitchedTabId = id;
}

/** tab 主体挂载时调用一次:是否由标签栏方向键切来;调用后清除标记。 */
export function takeKeyboardTabSwitch(id: string): boolean {
  const hit = keyboardSwitchedTabId === id;
  keyboardSwitchedTabId = null;
  return hit;
}

/** 该连接下已打开的表浏览 tab。 */
export function findTableTab(connId: string, table: string): WorkTab | undefined {
  return tabs().find((t) => t.kind === "table" && t.connId === connId && t.table === table);
}

/** tab/ 注册暂存编辑的判断:关 tab 前据此确认。 */
export function setStagedGuard(fn: ((tab: WorkTab) => boolean) | null) {
  stagedGuard = fn;
}

/** tab/ 注册执行中的判断与停止:关 tab 前据此询问。 */
export function setRunningGuard(guard: typeof runningGuard) {
  runningGuard = guard;
}

const stagedIn = (list: WorkTab[]) => (stagedGuard ? list.filter((x) => stagedGuard!(x)) : []);
const runningIn = (list: WorkTab[]) => (runningGuard ? list.filter((x) => runningGuard!.running(x)) : []);
const tabNames = (list: WorkTab[]) => list.map((x) => `“${x.title()}”`).join(", ");

/** 某个连接上有未提交暂存修改的 tab 名字;没有为 null(删除连接的确认框用)。 */
export function stagedTabNames(connId: string): string | null {
  const list = stagedIn(tabs().filter((x) => x.connId === connId));
  return list.length > 0 ? tabNames(list) : null;
}

/** 退出应用前:任一连接有未提交的暂存修改就先确认;没有直接放行。 */
export async function confirmQuit(): Promise<boolean> {
  const staged = stagedIn(tabs());
  if (staged.length === 0) return true;
  const { action } = await AlertDialog.show({
    title: t("workspace.close_staged_title"),
    description: t("workspace.quit_staged_desc", { tabs: tabNames(staged) }),
    actions: [
      { id: "cancel", label: t("workspace.close_staged_cancel"), role: "cancel" },
      { id: "quit", label: t("workspace.quit_staged_confirm"), role: "destructive" },
    ],
    closeOnEscape: true,
  });
  return action === "quit";
}

/** 有没有需要在退出前确认的暂存修改。 */
export const hasStagedTabs = () => stagedIn(tabs()).length > 0;

/** 关闭这些 tab 前的确认:先问丢不丢暂存,再问执行中的语句停不停(停止并关闭 / 继续在后台执行 / 取消)。
 *  调用方先用 needsConfirm 判断,都没有就不弹、同步关闭。 */
async function confirmClose(list: WorkTab[]): Promise<boolean> {
  const staged = stagedIn(list);
  if (staged.length > 0 && !(await confirmDropStaged(staged))) return false;
  const running = runningIn(list);
  if (running.length === 0) return true;
  const { action } = await AlertDialog.show({
    title: t("workspace.close_running_title"),
    description: t("workspace.close_running_desc", { tabs: tabNames(running) }),
    actions: [
      { id: "cancel", label: t("workspace.close_staged_cancel"), role: "cancel" },
      { id: "background", label: t("workspace.close_running_background") },
      { id: "stop", label: t("workspace.close_running_stop"), role: "destructive" },
    ],
    closeOnEscape: true,
  });
  // 对话框开着时可能已经执行完:只停还在跑的
  if (action === "stop") for (const x of runningIn(running)) runningGuard?.stop(x);
  return action === "stop" || action === "background";
}

const needsConfirm = (list: WorkTab[]) => stagedIn(list).length > 0 || runningIn(list).length > 0;

/** 确认丢弃这些 tab 里的暂存编辑(丢弃并关闭 / 取消)。调用方先用 stagedIn 判断有没有,没有就不弹、同步关闭。 */
async function confirmDropStaged(staged: WorkTab[]): Promise<boolean> {
  const { action } = await AlertDialog.show({
    title: t("workspace.close_staged_title"),
    description: t("workspace.close_staged_desc", {
      tabs: tabNames(staged),
      key: shortcutLabel("tab::Commit"),
    }),
    actions: [
      { id: "cancel", label: t("workspace.close_staged_cancel"), role: "cancel" },
      { id: "discard", label: t("workspace.close_staged_confirm"), role: "destructive" },
    ],
    closeOnEscape: true,
  });
  return action === "discard";
}

/** 关闭 tab;有暂存编辑、或语句还在执行时先确认。若它是该连接的激活 tab,激活同连接里原位置的邻居(右边优先,其次左边)。 */
export function closeTab(id: string) {
  const closing = tabs().find((t) => t.id === id);
  if (!closing) return;
  if (needsConfirm([closing])) {
    void confirmClose([closing]).then((ok) => {
      if (ok) dropTab(id);
    });
    return;
  }
  dropTab(id);
}

/** 不确认直接关闭:旧 tab 指向的对象已不存在(改表名 / Redis 改名后关旧开新),暂存编辑提交必定失败,问了也没意义。 */
export function dropTab(id: string) {
  const all = tabs();
  const closing = all.find((t) => t.id === id);
  if (!closing) return;
  const siblings = all.filter((t) => t.connId === closing.connId).map((t) => t.id);
  const ix = siblings.indexOf(id);
  const rest = siblings.filter((s) => s !== id);
  const neighbor = rest[ix] ?? (ix > 0 ? rest[ix - 1] : undefined);
  batch(() => {
    tabs.set(all.filter((t) => t.id !== id));
    if (activeByConn()[closing.connId] === id) {
      activeByConn.update((m) => {
        const next = { ...m };
        if (neighbor) next[closing.connId] = neighbor;
        else delete next[closing.connId];
        return next;
      });
    }
    if (renamingId() === id) renamingId.set(null);
  });
}

/** 关闭同连接下的其他 tab(其中有暂存编辑、或语句还在执行时先确认)。 */
export async function closeOtherTabs(id: string) {
  const keep = tabs().find((t) => t.id === id);
  if (!keep) return;
  const others = tabs().filter((t) => t.id !== id && t.connId === keep.connId);
  if (needsConfirm(others) && !(await confirmClose(others))) return;
  batch(() => {
    tabs.update((l) => l.filter((t) => t.id === id || t.connId !== keep.connId));
    focusTab(keep);
  });
}

/** 同一连接里,`id` 左边(`side` 为 "left")或右边的 tab。 */
export function tabsBeside(id: string, side: "left" | "right"): WorkTab[] {
  const self = tabs().find((t) => t.id === id);
  if (!self) return [];
  const same = tabs().filter((t) => t.connId === self.connId);
  const i = same.findIndex((t) => t.id === id);
  return side === "left" ? same.slice(0, i) : same.slice(i + 1);
}

/** 关闭左侧 / 右侧全部:只关同一连接里那一边的 tab;当前 tab 被关掉时切到 `id`。 */
export async function closeTabsBeside(id: string, side: "left" | "right") {
  const keep = tabs().find((t) => t.id === id);
  if (!keep) return;
  const beside = tabsBeside(id, side);
  if (!beside.length) return;
  if (needsConfirm(beside) && !(await confirmClose(beside))) return;
  const drop = new Set(beside.map((t) => t.id));
  const active = workspace.activeTab();
  batch(() => {
    tabs.update((l) => l.filter((t) => !drop.has(t.id)));
    if (!active || drop.has(active.id)) focusTab(keep);
  });
}

/** 关闭某连接的全部 tab(连接被删除时)。 */
export function closeConnTabs(connId: string) {
  batch(() => {
    tabs.update((l) => l.filter((t) => t.connId !== connId));
    activeByConn.update((m) => {
      const next = { ...m };
      delete next[connId];
      return next;
    });
  });
}

/** 只有查询页(SQL / Redis 查询)能改名;表、ER 图、诊断等的标题就是它们看的对象,不改。 */
export const canRename = (tab: WorkTab) => tab.kind === "query";

/** 开始重命名(双击或右键「重命名」);不能改名的 tab 忽略。 */
export function startRename(id: string) {
  const tab = tabs().find((x) => x.id === id);
  if (tab && canRename(tab)) renamingId.set(id);
}

/** 结束重命名:标题非空才生效。 */
export function finishRename(id: string, title: string) {
  const t = title.trim();
  const tab = tabs().find((x) => x.id === id);
  batch(() => {
    if (tab && t) tab.title.set(t);
    if (renamingId() === id) renamingId.set(null);
  });
}

export function cancelRename() {
  renamingId.set(null);
}

export const toggleSidebar = () => sidebarOpen.update((v) => !v);
/** 开关 AI 面板;全屏时关面板即退出全屏。 */
export const toggleAi = () => {
  if (aiFullscreen()) {
    batch(() => {
      aiFullscreen.set(false);
      aiOpen.set(false);
    });
  } else aiOpen.update((v) => !v);
};
export const setAiOpen = (open: boolean) => aiOpen.set(open);
/** 切换对话工作台(全屏对话);进入时顺带打开面板,退出后面板仍在右侧。 */
export const toggleAiFullscreen = () =>
  batch(() => {
    const next = !aiFullscreen();
    aiFullscreen.set(next);
    if (next) aiOpen.set(true);
  });
export const setAiFullscreen = (on: boolean) => aiFullscreen.set(on);

/** 拖动分隔条后记住宽度(面板收起再展开时保持)。 */
export function setPanelWidth(panel: "sidebar" | "ai", width: number) {
  ({ sidebar: sidebarWidth, ai: aiWidth })[panel].set(width);
}

/** 设置页检查更新后调用:顶栏设置按钮显示红点。 */
export const setUpdateAvailable = (v: boolean) => updateAvailable.set(v);

/** tab/ 注册:由 tab 模型算出标签条右侧过滤 / 导出工具的信息(读取处应是响应式的)。 */
export function setResultToolsProvider(fn: ToolsProvider | null) {
  resultToolsProvider.set(fn ? { fn } : null);
}
