// 应用命令:按钮、应用菜单、快捷键派发同一个函数,行为只实现一次。
// 对应 GPUI 版 actions.rs(键位)、main.rs(应用菜单)与 workspace/mod.rs 的 on_action。

import { effect, keymap, platform } from "nsh";
import { Application, currentWindow, isAvailable, Menu, type MenuItem, type WindowRef } from "nsh/desktop";
import { t } from "nsh/i18n";
import { openSettings } from "../dialogs";
import { supportsSql } from "../lib/types";
import { conns, loadTables } from "../store/conns";
import { activeShortcut, syncKeymap } from "../store/keymap";
import { privacy, toggleDemoMode } from "../store/privacy";
import { toast } from "../store/toast";
import { checkUpdatesAndReport, updates } from "../store/update";
import { closeTab, confirmQuit, hasStagedTabs, toggleAi, toggleAiFullscreen, toggleSidebar, workspace } from "../store/workspace";
import { newQueryTab, openErd, runTabCommand } from "../tab";

let mainWindow: WindowRef | null = null;

/** 新建查询 tab(⌘T)。 */
export function newQuery() {
  newQueryTab();
}

/** ⌘W:当前连接有 tab 则关它;全局无任何 tab 才关窗口(macOS 只隐藏)。 */
export function closeActiveTab() {
  const tab = workspace.activeTab();
  if (tab) {
    closeTab(tab.id);
  } else if (workspace.tabs().length === 0) {
    hideOrCloseWindow();
  }
}

function hideOrCloseWindow() {
  if (!mainWindow) return;
  if (platform.os === "macos") mainWindow.hide();
  else mainWindow.close();
}

/** ⌘R:刷新当前 tab,并重新加载当前连接的对象列表(已加载过的才刷)。 */
export function refresh() {
  if (workspace.activeTab()) runTabCommand("refresh");
  const id = conns.activeId();
  if (id && conns.tables(id)) void loadTables(id);
}

/** 打开当前连接的关系图(Redis 没有关系图)。 */
export function openErdForActive() {
  const conn = conns.active();
  if (!conn || !supportsSql(conn.kind)) {
    toast.error(t("workspace.select_conn_first"));
    return;
  }
  openErd(conn.id);
}

export { toggleAi, toggleAiFullscreen, toggleSidebar };

/** 菜单项上显示的快捷键:跟随用户改绑;录制新组合期间不挂,免得菜单抢走按键。 */
const key = (action: string) => activeShortcut(action) ?? undefined;

/** 应用菜单(切换语言、改绑快捷键后自动重建)。按键由动作表派发,菜单快捷键与之相同时让位给它。 */
function applicationMenu(): MenuItem[] {
  return [
    {
      label: "Datum",
      submenu: [
        { label: t("menu.settings"), shortcut: key("datum::OpenSettings"), onSelect: () => openSettings() },
        // 开发运行(不支持自更新)时置灰
        { label: t("menu.check_updates"), disabled: !updates.supported(), onSelect: () => void checkUpdatesAndReport() },
        { type: "separator" },
        { label: t("menu.hide"), role: "hide" },
        { label: t("menu.quit"), role: "quit" },
      ],
    },
    {
      label: t("menu.file"),
      submenu: [
        { label: t("menu.new_query"), shortcut: key("datum::NewQuery"), onSelect: newQuery },
        { label: t("menu.close_tab"), shortcut: key("datum::CloseTab"), onSelect: closeActiveTab },
      ],
    },
    // 编辑:输入框与编辑器的剪切 / 复制 / 粘贴等由系统角色提供(GPUI 版由控件自己处理)
    {
      label: t("menu.edit"),
      submenu: [
        { role: "undo" },
        { role: "redo" },
        { type: "separator" },
        { role: "cut" },
        { role: "copy" },
        { role: "paste" },
        { role: "selectAll" },
      ],
    },
    {
      label: t("menu.view"),
      submenu: [
        { label: t("menu.toggle_sidebar"), shortcut: key("datum::ToggleSidebar"), onSelect: toggleSidebar },
        { label: t("menu.toggle_ai"), onSelect: toggleAi },
        { label: t("menu.ai_workbench"), shortcut: key("datum::ToggleAiWorkbench"), onSelect: toggleAiFullscreen },
        { label: t("menu.erd"), onSelect: openErdForActive },
        { type: "separator" },
        // 演示模式:强制遮罩敏感数据、隐藏连接细节(⌘⇧D)
        { label: t("menu.demo_mode"), shortcut: key("datum::ToggleDemoMode"), checked: privacy.demo(), onSelect: toggleDemoMode },
        { type: "separator" },
        { label: t("menu.refresh"), shortcut: key("datum::Refresh"), onSelect: refresh },
      ],
    },
  ];
}

/** 动作 → 处理函数。键位见 store/keymap.ts 的 ACTIONS(默认与 GPUI 版 actions.rs 一致)。 */
const HANDLERS: Record<string, () => void> = {
  "datum::OpenSettings": () => openSettings(),
  "datum::NewQuery": newQuery,
  "datum::CloseTab": closeActiveTab,
  "datum::Refresh": refresh,
  "datum::ToggleSidebar": toggleSidebar,
  "datum::ToggleAiWorkbench": toggleAiFullscreen,
  "datum::ToggleDemoMode": toggleDemoMode,
  "tab::History": () => runTabCommand("history"),
  "tab::Explain": () => runTabCommand("explain"),
  "tab::Filter": () => runTabCommand("filter"),
  "tab::Commit": () => runTabCommand("commit"),
  "tab::Format": () => runTabCommand("format"),
};

/**
 * 在工作区组件里调用一次:装应用菜单、登记快捷键动作、macOS 上关窗口只隐藏。
 * 动作处理函数随组件卸载而解除;按键与动作的对应由 syncKeymap 按用户偏好同步。
 * 编辑器内的 ⌘↵ / ⌘⇧A 等由 tab/ 自己在聚焦期间绑定(同样按 store/keymap.ts 的生效按键)。
 */
export function installAppCommands() {
  effect(() => {
    Menu.setApplicationMenu(applicationMenu());
  });
  effect(() => syncKeymap());
  for (const [action, run] of Object.entries(HANDLERS)) keymap.onAction(action, () => run());
  if (!isAvailable) return;
  try {
    mainWindow = currentWindow();
  } catch {
    mainWindow = null;
  }
  // 退出(菜单、⌘Q):有未提交的暂存修改先确认;窗口可能正藏着,先唤回才看得到确认框
  Application.on("quitRequest", () => {
    if (hasStagedTabs()) mainWindow?.show();
    void confirmQuit().then((ok) => (ok ? Application.quit() : Application.cancelQuitRequest()));
  });
  // macOS 惯例:点关闭只隐藏窗口,留在 Dock;点 Dock 图标唤回,工作区状态不丢
  if (mainWindow && platform.os === "macos") {
    const win = mainWindow;
    win.set({ closeOnPress: false });
    win.on("closePress", () => win.hide());
  } else if (mainWindow) {
    // Windows / Linux 关掉窗口就是退出:同样先确认
    const win = mainWindow;
    win.set({ closeOnPress: false });
    win.on("closePress", () => void confirmQuit().then((ok) => ok && win.close()));
  }
}
