// 自动更新:检查、下载、安装重启,以及顶栏设置按钮的红点。对应 GPUI 版 store.rs 的 UpdateStore。
//
// 打包运行时启动 10 秒后首检,之后每 4 小时静默轮询一次;开发运行(`nsh run`)里
// `checkForUpdate` 恒为 null、`shellInfo().version` 为 null,视为「不支持自动更新」。

import { openUrl, signal } from "nsh";
import { t } from "nsh/i18n";
import { type AppUpdate, checkForUpdate, downloadUpdate, installAndRestart, shellInfo } from "nsh/updater";
import { prefsStore } from "../lib/native";
import { currentPrefs, localeTag, updatePrefs } from "./prefs";
import { hasStaged, modelOf } from "../tab/model";
import { toast } from "./toast";
import { setUpdateAvailable, workspace } from "./workspace";

export type UpdateStatus =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "upToDate" }
  | { kind: "available"; update: AppUpdate }
  /** 下载进度百分比;服务器没给总大小时为 null */
  | { kind: "downloading"; pct: number | null }
  | { kind: "installing" }
  /** `version`:下载 / 安装这个版本时失败(状态栏显示「更新失败 · 重试」);检查失败时没有 */
  | { kind: "failed"; error: string; version?: string };

const FIRST_CHECK_MS = 10_000;
const POLL_INTERVAL_MS = 4 * 60 * 60 * 1000;

const statusSignal = signal<UpdateStatus>({ kind: "idle" });

/** 状态的唯一写入口:同时把「是否提示」同步给顶栏设置按钮的红点。 */
const status = Object.assign(() => statusSignal(), {
  set(s: UpdateStatus) {
    statusSignal.set(s);
    syncDot();
  },
});

/** 正在处理(下载 / 安装 / 失败)中的版本,失败后点「重试」要用。 */
let lastVersion: string | null = null;
/** 正在从失败标签重试的版本(重试检查期间标签保持显示)。 */
let retrying: string | null = null;

const panelOpen = signal(false);
/** 手动检查找到的版本:即使被跳过过,这次也照样提示。 */
const shownAnyway = signal<string | null>(null);

/** 状态栏更新面板是否打开。 */
export const updatePanel = {
  open: () => panelOpen(),
  set: (v: boolean) => panelOpen.set(v),
};

/** 跳过的版本号(存在偏好里)。 */
export function skippedVersion(): string | null {
  return currentPrefs().skippedUpdate ?? null;
}

/** 状态栏要提示的版本:可更新且没被跳过、下载中、安装中、安装流程失败;其余为 null。 */
export function promptVersion(): string | null {
  const s = status();
  switch (s.kind) {
    case "available":
      return s.update.version === skippedVersion() && s.update.version !== shownAnyway() ? null : s.update.version;
    case "checking":
      // 从失败标签点「重试」时,检查期间标签不消失
      return retrying;
    case "downloading":
    case "installing":
      return lastVersion;
    case "failed":
      return s.version ?? null;
    default:
      return null;
  }
}

function syncDot() {
  setUpdateAvailable(promptVersion() !== null);
}

/** 跳过这个版本:之后后台发现它不再提示(更高版本照常)。 */
export function skipVersion(version: string) {
  shownAnyway.set(null);
  updatePrefs({ skippedUpdate: version });
  panelOpen.set(false);
  syncDot();
}

/** 取消跳过。 */
export function unskipVersion() {
  updatePrefs({ skippedUpdate: null });
  syncDot();
}

function shellVersion(): string | null {
  try {
    return shellInfo().version ?? null;
  } catch {
    return null;
  }
}

/** 是否支持应用内自更新(打包、且 nsh.json 配了 updater 才支持)。 */
const supported = shellVersion() != null;

export const updates = {
  status: () => status(),
  supported: () => supported,
  /** 当前版本:打包时的版本,开发运行回退到原生模块的版本号。 */
  version: () => shellVersion() ?? prefsStore.appVersion(),
};

const busy = (s: UpdateStatus) => s.kind === "checking" || s.kind === "downloading" || s.kind === "installing";

/** 状态栏有提示时,顶栏设置按钮亮红点。 */
export function hasUpdate(): boolean {
  return promptVersion() !== null;
}

function message(e: unknown) {
  return e instanceof Error ? e.message : String(e);
}

const check = () => checkForUpdate({ locale: localeTag() });

/** 用户手动检查(无视跳过):有新版本时打开状态栏的更新面板。正在检查 / 下载 / 安装时什么都不做。 */
export async function checkUpdatesManually(
  retryVersion?: string,
  openPanel = true,
): Promise<"available" | "upToDate" | "failed" | "busy"> {
  if (busy(status())) return "busy";
  status.set({ kind: "checking" });
  try {
    const found = await check();
    if (!found) {
      status.set({ kind: "upToDate" });
      return "upToDate";
    }
    shownAnyway.set(found.version);
    status.set({ kind: "available", update: found });
    if (openPanel) panelOpen.set(true);
    return "available";
  } catch (e) {
    // 从失败标签重试时带上原版本:标签不消失、仍可再重试
    status.set({ kind: "failed", error: message(e) || t("store.update_info_failed"), version: retryVersion });
    return "failed";
  }
}

/** 菜单「检查更新…」与设置里的「检查更新」按钮:检查(无视跳过),已是最新 / 失败时给出提示;有新版本时面板已打开。 */
export async function checkUpdatesAndReport() {
  const r = await checkUpdatesManually();
  if (r === "upToDate") toast.success(t("settings.up_to_date_version", { version: updates.version() ?? "" }));
  else if (r === "failed") {
    const s = status();
    toast.error(t("settings.update_failed", { error: s.kind === "failed" ? s.error : "" }));
  }
}

/** 设置页里的「检查更新」:结果已显示在页面里,不再弹 Toast,也不打开压在设置弹窗下面的状态栏面板。 */
export async function checkUpdatesInline() {
  await checkUpdatesManually(undefined, false);
}

/** 状态栏失败标签的「重试」:重新检查;再次失败时标签留着(仍可重试)并提示原因。 */
export async function retryUpdate() {
  const s = status();
  if (s.kind !== "failed") return;
  retrying = s.version ?? null;
  const r = await checkUpdatesManually(s.version).finally(() => {
    retrying = null;
  });
  if (r !== "failed") return;
  const f = status();
  toast.error(t("settings.update_failed", { error: f.kind === "failed" ? f.error : "" }));
}

/** 后台静默检查:失败与无更新都不改变状态。 */
async function checkSilently() {
  if (busy(status())) return;
  try {
    const found = await check();
    // 请求在途期间用户可能已开始手动检查/下载,落状态前复查
    if (found && !busy(status())) status.set({ kind: "available", update: found });
  } catch {
    // 静默
  }
}

/** 下载并安装可用更新,完成后重启;不能就地安装(系统目录等)时打开下载页。 */
export async function installUpdate() {
  const s = status();
  if (s.kind !== "available") return;
  if (!s.update.canInstall) {
    await openUrl(s.update.url).catch(() => {});
    return;
  }
  lastVersion = s.update.version;
  panelOpen.set(false);
  status.set({ kind: "downloading", pct: null });
  try {
    await downloadUpdate(({ received, total }) => {
      status.set({ kind: "downloading", pct: total ? Math.min(100, Math.round((received / total) * 100)) : null });
    });
    status.set({ kind: "installing" });
    // 成功时进程直接重启,这里只会在失败时返回
    await installAndRestart();
  } catch (e) {
    status.set({ kind: "failed", error: message(e), version: lastVersion ?? undefined });
  }
}

let polling: { first: ReturnType<typeof setTimeout>; every?: ReturnType<typeof setInterval> } | null = null;

/** 启动后台轮询(打包运行才生效;重复调用无副作用)。返回停止函数。 */
export function startUpdatePolling(): () => void {
  if (!supported || polling) return stopUpdatePolling;
  const first = setTimeout(() => {
    void checkSilently();
    if (polling) polling.every = setInterval(() => void checkSilently(), POLL_INTERVAL_MS);
  }, FIRST_CHECK_MS);
  polling = { first };
  return stopUpdatePolling;
}

export function stopUpdatePolling() {
  if (!polling) return;
  clearTimeout(polling.first);
  if (polling.every) clearInterval(polling.every);
  polling = null;
}

// 与 GPUI 版一致:store 建立即开始轮询
startUpdatePolling();

/** 打开的标签里:有暂存编辑的个数、正在执行查询的个数。更新会重启应用,这些都会丢。 */
export function pendingWork(): { staged: number; running: number } {
  let staged = 0;
  let running = 0;
  for (const tab of workspace.tabs()) {
    const m = modelOf(tab);
    if (!m) continue;
    if (hasStaged(m)) staged++;
    if (m.running()) running++;
  }
  return { staged, running };
}

const confirmOpen = signal(false);

/** 「立即更新」前的确认框(由 UpdatePill 渲染)。 */
export const installConfirm = {
  open: () => confirmOpen(),
  set: (v: boolean) => confirmOpen.set(v),
};

/** 面板与设置里的「立即更新」:有未保存的编辑或执行中的查询时先确认,否则直接更新。 */
export function requestInstall() {
  const w = pendingWork();
  if (w.staged + w.running > 0) {
    panelOpen.set(false);
    confirmOpen.set(true);
  } else void installUpdate();
}
