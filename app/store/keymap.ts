// 快捷键:应用命令登记成 nsh keymap 的命名动作(namespace::Name),用户可在设置里改绑或恢复默认。
// 用户覆盖存在界面偏好(ui_prefs.json 的 keymap 字段,动作 → 按键;null 表示解绑),这里只算出生效的按键,
// 再把差异同步进 nsh 的动作表(keymap.bind(按键, 动作 | null))。
// 处理函数由 workspace/commands.ts 用 keymap.onAction 注册;编辑器聚焦期间的键位(overFocused)
// nsh 的动作表还不支持,由 lib/keys.ts 按这里的生效按键绑定,保证两边改绑一致。

import { keymap, platform, signal } from "nsh";
import type { TranslationKey } from "nsh/i18n";
import { currentPrefs, updatePrefs } from "./prefs";

export type ActionGroup = "app" | "editor";

export interface ActionDef {
  /** nsh 命名动作的名字 */
  id: string;
  /** 设置里显示的名字 */
  label: TranslationKey;
  /** 默认按键(与改造前的键位一致) */
  default: string;
  group: ActionGroup;
}

/** 可自定义的动作。app:全局(动作表 + 应用菜单);editor:SQL / Lua 编辑器聚焦时生效。 */
export const ACTIONS: readonly ActionDef[] = [
  { id: "datum::OpenSettings", label: "menu.settings", default: "mod+,", group: "app" },
  { id: "datum::NewQuery", label: "menu.new_query", default: "mod+t", group: "app" },
  { id: "datum::CloseTab", label: "menu.close_tab", default: "mod+w", group: "app" },
  { id: "datum::Refresh", label: "menu.refresh", default: "mod+r", group: "app" },
  { id: "datum::ToggleSidebar", label: "menu.toggle_sidebar", default: "mod+b", group: "app" },
  { id: "datum::ToggleAiWorkbench", label: "menu.ai_workbench", default: "mod+j", group: "app" },
  { id: "datum::ToggleDemoMode", label: "menu.demo_mode", default: "mod+shift+d", group: "app" },
  { id: "tab::History", label: "keymap.action_history", default: "mod+y", group: "app" },
  { id: "tab::Explain", label: "keymap.action_explain", default: "mod+e", group: "app" },
  { id: "tab::Filter", label: "keymap.action_filter", default: "mod+f", group: "app" },
  { id: "tab::Commit", label: "keymap.action_commit", default: "mod+s", group: "app" },
  { id: "tab::Format", label: "keymap.action_format", default: "mod+shift+f", group: "app" },
  { id: "tab::Run", label: "keymap.action_run", default: "mod+enter", group: "editor" },
  { id: "tab::RunAll", label: "keymap.action_run_all", default: "mod+shift+enter", group: "editor" },
  { id: "tab::SendToAi", label: "keymap.action_send_to_ai", default: "mod+shift+a", group: "editor" },
];

export type Overrides = Record<string, string | null>;

const overrides = (): Overrides => currentPrefs().keymap ?? {};

/** 录制新组合期间暂停全部应用快捷键(含菜单快捷键),按下的键才能到达录制框。 */
const recording = signal(false);
export const setRecording = (on: boolean) => recording.set(on);

const def = (id: string) => ACTIONS.find((a) => a.id === id);

/** 动作当前的按键(用户覆盖优先;解绑为 null)。用于显示。 */
export function shortcutOf(id: string): string | null {
  const o = overrides();
  return o[id] !== undefined ? o[id] : (def(id)?.default ?? null);
}

/** 当前真正生效的按键:录制期间一律为 null。用于绑定与应用菜单。 */
export function activeShortcut(id: string): string | null {
  return recording() ? null : shortcutOf(id);
}

/** 动作按键在当前平台的显示(⇧⌘F / Ctrl+Shift+F);没有绑定为 ""。 */
export function shortcutLabel(id: string): string {
  return labelOf(shortcutOf(id));
}

export function labelOf(keystroke: string | null): string {
  if (!keystroke) return "";
  try {
    return keymap.label(keystroke);
  } catch {
    return keystroke;
  }
}

export const isOverridden = (id: string) => overrides()[id] !== undefined;

/** 改绑:与默认相同就删掉覆盖。 */
export function setShortcut(id: string, keystroke: string) {
  const next = { ...overrides() };
  if (canonical(keystroke) === canonical(def(id)?.default ?? "")) delete next[id];
  else next[id] = keystroke;
  updatePrefs({ keymap: next });
}

export function resetShortcut(id: string) {
  const next = { ...overrides() };
  delete next[id];
  updatePrefs({ keymap: next });
}

export function resetAllShortcuts() {
  updatePrefs({ keymap: {} });
}

/** 占用该按键的其他动作(冲突检测)。 */
export function conflictOf(id: string, keystroke: string): ActionDef | null {
  const want = canonical(keystroke);
  return ACTIONS.find((a) => a.id !== id && canonical(shortcutOf(a.id) ?? "") === want) ?? null;
}

// ---------------------------------------------------------------- 同步进 nsh 的动作表

/** 已写进动作表的根绑定:规范化按键 → { 原写法, 动作 }。 */
let applied = new Map<string, { keys: string; id: string }>();

/**
 * 把生效按键同步进 nsh 的动作表:只动有变化的按键,旧键解绑(null)、新键绑到动作。
 * 在 effect 里调用,偏好或录制状态变化时自动重跑。
 */
export function syncKeymap() {
  const want = new Map<string, { keys: string; id: string }>();
  for (const a of ACTIONS) {
    const keys = activeShortcut(a.id);
    if (keys) want.set(canonical(keys), { keys, id: a.id });
  }
  for (const [k, cur] of applied) {
    if (want.get(k)?.id !== cur.id) tryBind(cur.keys, null);
  }
  for (const [k, next] of want) {
    if (applied.get(k)?.id !== next.id) tryBind(next.keys, next.id);
  }
  applied = want;
}

function tryBind(keys: string, action: string | null) {
  try {
    keymap.bind(keys, action);
  } catch {
    // 手改坏的偏好:跳过这一条,不影响其他键
  }
}

// ---------------------------------------------------------------- 按键组合的规范化与录制

const APPLE = platform.os === "macos" || platform.os === "ios";
const MOD_ORDER = ["mod", "ctrl", "alt", "shift", "cmd"];
const MOD_ALIAS: Record<string, string> = {
  cmdorctrl: "mod",
  command: "cmd",
  meta: "cmd",
  super: "cmd",
  win: "cmd",
  control: "ctrl",
  option: "alt",
  opt: "alt",
};
const KEY_ALIAS: Record<string, string> = {
  return: "enter",
  esc: "escape",
  del: "delete",
  "=": "plus",
  "-": "minus",
  arrowup: "up",
  arrowdown: "down",
  arrowleft: "left",
  arrowright: "right",
};

/** 按键组合的规范写法(比较用):修饰键按固定顺序,当前平台上 mod 与 ⌘ / Ctrl 视为同一个键。 */
export function canonical(keystroke: string): string {
  if (!keystroke) return "";
  const parts = keystroke.toLowerCase().split("+");
  const key = KEY_ALIAS[parts[parts.length - 1]] ?? parts[parts.length - 1];
  const mods = new Set(
    parts.slice(0, -1).map((m) => {
      const x = MOD_ALIAS[m] ?? m;
      if (APPLE && x === "cmd") return "mod";
      if (!APPLE && x === "ctrl") return "mod";
      return x;
    }),
  );
  return [...MOD_ORDER.filter((m) => mods.has(m)), key].join("+");
}

/** 平台保留(nsh 拒绝绑定)与输入框编辑用的组合:不允许设为快捷键。 */
const BLOCKED = new Set(
  [
    "mod+a",
    "mod+c",
    "mod+v",
    "mod+x",
    "mod+z",
    "mod+shift+z",
    "mod+q",
    ...(APPLE ? ["mod+h", "alt+mod+h", "mod+m", "ctrl+mod+f"] : ["alt+f4", "f11"]),
  ].map(canonical),
);

export type RecordResult = { ok: true; keystroke: string } | { ok: false; reason: "modifier" | "reserved" };

/** 录制框收到的按键:单独的修饰键返回 null(继续等);否则给出规范写法或拒绝原因。 */
export function keystrokeOf(e: { key: string; code: string; modifiers: { control: boolean; alt: boolean; shift: boolean; platform: boolean } }): RecordResult | null {
  const key = keyName(e.key, e.code);
  if (!key) return null;
  const m = e.modifiers;
  const mods = new Set<string>();
  if (APPLE ? m.platform : m.control) mods.add("mod");
  if (APPLE ? m.control : false) mods.add("ctrl");
  if (m.alt) mods.add("alt");
  if (m.shift) mods.add("shift");
  if (!APPLE && m.platform) mods.add("cmd");
  const keystroke = [...MOD_ORDER.filter((x) => mods.has(x)), key].join("+");
  const fn = /^f([1-9]|1\d|2[0-4])$/.test(key);
  if (!fn && !(mods.has("mod") || mods.has("ctrl") || mods.has("alt") || mods.has("cmd"))) return { ok: false, reason: "modifier" };
  if (BLOCKED.has(canonical(keystroke))) return { ok: false, reason: "reserved" };
  return { ok: true, keystroke };
}

const NAMED: Record<string, string> = {
  Enter: "enter",
  Escape: "escape",
  Tab: "tab",
  Backspace: "backspace",
  Delete: "delete",
  Insert: "insert",
  ArrowUp: "up",
  ArrowDown: "down",
  ArrowLeft: "left",
  ArrowRight: "right",
  Home: "home",
  End: "end",
  PageUp: "pageup",
  PageDown: "pagedown",
  " ": "space",
};
const CODES: Record<string, string> = {
  Minus: "minus",
  Equal: "plus",
  BracketLeft: "[",
  BracketRight: "]",
  Backslash: "\\",
  Semicolon: ";",
  Quote: "'",
  Comma: ",",
  Period: ".",
  Slash: "/",
  Backquote: "`",
  Space: "space",
};
/** 没有物理键码时(合成输入),美式键盘上按 Shift 打出的字符 → 原键。 */
const SHIFTED: Record<string, string> = {
  "!": "1",
  "@": "2",
  "#": "3",
  $: "4",
  "%": "5",
  "^": "6",
  "&": "7",
  "*": "8",
  "(": "9",
  ")": "0",
  _: "minus",
  "-": "minus",
  "+": "plus",
  "=": "plus",
  "{": "[",
  "}": "]",
  "|": "\\",
  ":": ";",
  '"': "'",
  "<": ",",
  ">": ".",
  "?": "/",
  "~": "`",
};

/** 键名:优先物理键码(不受布局和 Option 组合字符影响),没有时按逻辑键推断。 */
function keyName(key: string, code: string): string | null {
  if (/^F([1-9]|1\d|2[0-4])$/.test(key)) return key.toLowerCase();
  if (NAMED[key]) return NAMED[key];
  if (/^Key[A-Z]$/.test(code)) return code.slice(3).toLowerCase();
  if (/^Digit\d$/.test(code)) return code.slice(5);
  if (CODES[code]) return CODES[code];
  if (key.length !== 1) return null;
  const k = key.toLowerCase();
  if (/^[a-z0-9]$/.test(k)) return k;
  if (SHIFTED[key]) return SHIFTED[key];
  if ("[]\\;',./`".includes(key)) return key;
  return null;
}
