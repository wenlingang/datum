// 自定义快捷键(无头,按 Linux 桌面跑:无头的 macOS 不模拟录制框要听的原始按键 onKeyDown):在设置里改绑后新键触发命令、旧键失效;落盘到 ui_prefs.json,
// 重新打开应用后仍生效;恢复默认后回到原键位;冲突与保留键给出提示且不保存。
// 用独立的临时配置目录(见 testing/run-tests.sh 的 workspace-keymap),绝不要指向真实配置。

import { Store } from "datum/native";
import { expect, open, test } from "nsh/test";

const desktop = { platform: "linux", width: 1200, height: 800, locale: "en-US" } as const;
const CONFIG = Store.configDir();

if (!/^\/(private\/)?(tmp|var\/folders)\//.test(CONFIG)) {
  throw new Error(`refusing to run against ${CONFIG}: set DATUM_CONFIG_DIR to a temporary directory`);
}

/** ui_prefs.json 里的快捷键覆盖(同步读,可用在 waitUntil 里)。 */
function savedKeymap(): Record<string, string | null> | undefined {
  try {
    return JSON.parse(Store.readSqlFile(`${CONFIG}/ui_prefs.json`)).keymap;
  } catch {
    return undefined;
  }
}

type App = Awaited<ReturnType<typeof open>>;

/** 设置里该动作显示的按键是否为 label。 */
const keyShown = (app: App, action: string, label: string) => app.shows(`id:keymap-key-${action} >> text:${label}`);

async function openKeymapSettings(app: App) {
  await app.keyboard.press("mod+,");
  await app.waitFor("id:settings-section-keymap");
  await app.press("id:settings-section-keymap");
  await app.waitFor("id:keymap-record-datum-ToggleSidebar");
}

test("改绑侧栏开关:新键触发、旧键失效,菜单与设置里的显示跟着变", async () => {
  const app = await open("./fixtures/Seeded.tsx", desktop);
  await app.waitFor("id:table-search");
  await openKeymapSettings(app);
  expect(keyShown(app, "datum-ToggleSidebar", "Ctrl+B")).toBe(true);
  await app.press("id:keymap-record-datum-ToggleSidebar");
  await app.waitFor("id:keymap-recorder");
  await app.keyboard.press("mod+shift+b");
  await app.waitUntil(() => keyShown(app, "datum-ToggleSidebar", "Ctrl+Shift+B"));
  await app.waitUntil(() => savedKeymap()?.["datum::ToggleSidebar"] === "mod+shift+b");
  await app.press("id:settings-dismiss");
  await app.waitFor("id:settings", { state: "gone" });
  // 旧键不再收起侧栏
  await app.keyboard.press("mod+b");
  await app.wait(300);
  expect(app.shows("id:table-search")).toBe(true);
  // 新键收起 / 展开
  await app.keyboard.press("mod+shift+b");
  await app.waitUntil(() => !app.shows("id:table-search"));
  await app.keyboard.press("mod+shift+b");
  await app.waitFor("id:table-search");
  app.dispose();
});

test("重新打开应用后改绑仍生效;恢复默认回到原键位", async () => {
  const app = await open("./fixtures/Seeded.tsx", desktop);
  await app.waitFor("id:table-search");
  await app.keyboard.press("mod+b");
  await app.wait(300);
  expect(app.shows("id:table-search")).toBe(true);
  await app.keyboard.press("mod+shift+b");
  await app.waitUntil(() => !app.shows("id:table-search"));
  await app.keyboard.press("mod+shift+b");
  await app.waitFor("id:table-search");

  await openKeymapSettings(app);
  await app.press("id:keymap-reset-datum-ToggleSidebar");
  await app.waitUntil(() => keyShown(app, "datum-ToggleSidebar", "Ctrl+B"));
  await app.waitUntil(() => savedKeymap() !== undefined && savedKeymap()!["datum::ToggleSidebar"] === undefined);
  await app.press("id:settings-dismiss");
  await app.waitFor("id:settings", { state: "gone" });
  await app.keyboard.press("mod+shift+b");
  await app.wait(300);
  expect(app.shows("id:table-search")).toBe(true);
  await app.keyboard.press("mod+b");
  await app.waitUntil(() => !app.shows("id:table-search"));
  app.dispose();
});

test("冲突与保留键:提示且不保存;录制时按 Esc 取消", async () => {
  const app = await open("./fixtures/Seeded.tsx", desktop);
  await app.waitFor("id:conn-path");
  await openKeymapSettings(app);
  // Ctrl+T 已是「新建查询」
  await app.press("id:keymap-record-datum-ToggleSidebar");
  await app.waitFor("id:keymap-recorder");
  await app.keyboard.press("mod+t");
  await app.waitFor("text:Ctrl+T is already used by “New SQL Query”. Change that shortcut first.");
  expect(keyShown(app, "datum-ToggleSidebar", "Ctrl+B")).toBe(true);
  // 录制期间应用快捷键暂停:Ctrl+T 没有新开 tab
  expect(app.count("role:tab")).toBe(2);
  // 保留键(复制)
  await app.press("id:keymap-record-datum-ToggleSidebar");
  await app.keyboard.press("mod+c");
  await app.waitFor("text:This combination is reserved by the system or text editing.");
  // 没有修饰键
  await app.press("id:keymap-record-datum-ToggleSidebar");
  await app.keyboard.press("k");
  await app.waitFor("text:A shortcut needs a modifier such as ⌘, Ctrl or Alt (function keys excepted).");
  // Esc 取消录制
  await app.press("id:keymap-record-datum-ToggleSidebar");
  await app.waitFor("id:keymap-recorder");
  await app.keyboard.press("escape");
  await app.waitFor("id:keymap-recorder", { state: "gone" });
  expect(savedKeymap()?.["datum::ToggleSidebar"]).toBe(undefined);
  app.dispose();
});

test("编辑器内的动作也能改绑;全部恢复默认清空覆盖", async () => {
  const app = await open("./fixtures/Seeded.tsx", desktop);
  await app.waitFor("id:conn-path");
  await openKeymapSettings(app);
  await app.press("id:keymap-record-tab-Explain");
  await app.waitFor("id:keymap-recorder");
  await app.keyboard.press("mod+alt+e");
  await app.waitUntil(() => keyShown(app, "tab-Explain", "Ctrl+Alt+E"));
  await app.waitUntil(() => savedKeymap()?.["tab::Explain"] === "mod+alt+e");
  await app.press("id:keymap-reset-all");
  await app.waitUntil(() => keyShown(app, "tab-Explain", "Ctrl+E"));
  await app.waitUntil(() => JSON.stringify(savedKeymap()) === "{}");
  app.dispose();
});
