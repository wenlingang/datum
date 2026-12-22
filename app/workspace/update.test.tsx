// 新版本提示:状态栏标签、更新面板、跳过版本、手动检查(无头,macOS 桌面,en-US)。
// nsh/updater 用测试替身:shellInfo 报告已安装 0.2.8,checkForUpdate 返回本文件里可改的 `next`。
// 后台首次检查在启动 10 秒后,用手动时钟推进;会写 ui_prefs.json,run-tests.sh 给它独立的配置目录。

import { expect, open, test } from "nsh/test";

const desktop = { platform: "macos", width: 1200, height: 800, locale: "en-US" } as const;

interface Update {
  version: string;
  notes: string | null;
  url: string;
  canInstall: boolean;
  shell: boolean;
}

const v = (version: string, extra: Partial<Update> = {}): Update => ({
  version,
  notes: "- Frozen columns in the results grid",
  url: "https://x/dl",
  canInstall: true,
  shell: false,
  ...extra,
});

/** 每个测试自己的替身状态。 */
function stub(first: Update | null) {
  const s = {
    next: first as Update | null,
    checks: 0,
    downloads: 0,
    installs: 0,
    downloadFails: false,
    checkFails: false,
  };
  const modules = {
    "nsh/updater": {
      shellInfo: { version: "0.2.8" },
      checkForUpdate: async () => {
        s.checks++;
        if (s.checkFails) throw new Error("offline");
        return s.next;
      },
      downloadUpdate: async () => {
        s.downloads++;
        if (s.downloadFails) throw new Error("network down");
      },
      installAndRestart: async () => {
        s.installs++;
      },
    },
  };
  return { s, modules };
}

async function launch(modules: ReturnType<typeof stub>["modules"]) {
  const app = await open("../App.tsx", { ...desktop, clock: {}, modules });
  const clock = app.clock!;
  clock.pause();
  await app.waitFor("text:Ready");
  // 启动 10 秒后第一次后台检查
  await clock.runFor(10_000);
  return { app, clock };
}

const pillText = (app: { texts(): string[] }) => app.texts().find((x) => /New version|Downloading|Update failed/.test(x)) ?? "";

test("后台发现新版本:状态栏出现标签", async () => {
  const { modules } = stub(v("0.2.9"));
  const { app } = await launch(modules);
  await app.waitFor("id:update-pill");
  expect(pillText(app)).toContain("0.2.9");
  app.dispose();
});

test("点开面板:标题、说明、按钮", async () => {
  const { modules } = stub(v("0.2.9"));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.waitFor("id:update-panel");
  expect(app.shows("text:/Datum 0\\.2\\.9/")).toBe(true);
  expect(app.shows("text:/0\\.2\\.8/")).toBe(true);
  expect(app.shows("id:update-notes")).toBe(true);
  expect(app.shows("text:/Frozen columns/")).toBe(true);
  expect(app.shows("id:update-install")).toBe(true);
  expect(app.shows("id:update-skip")).toBe(true);
  app.dispose();
});

test("面板:没有更新说明", async () => {
  const { modules } = stub(v("0.2.9", { notes: null }));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.waitFor("id:update-panel");
  expect(app.shows("id:update-notes")).toBe(false);
  expect(app.shows("id:update-install")).toBe(true);
  app.dispose();
});

test("canInstall 为假时主按钮前往下载", async () => {
  const { s, modules } = stub(v("0.2.9", { canInstall: false }));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.press("id:update-install");
  await app.waitUntil(() => app.openedUrls().includes("https://x/dl"));
  expect(s.downloads).toBe(0);
  app.dispose();
});

test("完整说明打开 Release 页", async () => {
  const { modules } = stub(v("0.2.9"));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.press("id:update-full-notes");
  await app.waitUntil(() => app.openedUrls().includes("https://github.com/wenlingang/datum/releases/tag/v0.2.9"));
  app.dispose();
});

test("跳过此版本;跳过只屏蔽这一个版本", async () => {
  const { s, modules } = stub(v("0.2.9"));
  const first = await launch(modules);
  await first.app.press("id:update-pill");
  await first.app.press("id:update-skip");
  await first.app.waitUntil(() => !first.app.shows("id:update-panel"));
  expect(first.app.shows("id:update-pill")).toBe(false);
  first.app.dispose();
  // 重开(同一配置目录):后台检查仍是 0.2.9,依旧不提示
  const { app, clock } = await launch(modules);
  expect(s.checks).toBeGreaterThanOrEqual(2);
  expect(app.shows("id:update-pill")).toBe(false);
  // 之后发布 0.2.10:下一轮后台检查(4 小时)照常提示
  s.next = v("0.2.10");
  await clock.runFor(4 * 60 * 60 * 1000);
  await app.waitFor("id:update-pill");
  expect(pillText(app)).toContain("0.2.10");
  // 跳过的 0.2.9 留在配置里:后面的测试都用 0.2.11,不受影响
  app.dispose();
});

test("点面板外关闭即稍后", async () => {
  const { modules } = stub(v("0.2.11"));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.waitFor("id:update-panel");
  await app.keyboard.press("Escape");
  await app.waitUntil(() => !app.shows("id:update-panel"));
  expect(app.shows("id:update-pill")).toBe(true);
  app.dispose();
});

test("失败后重试", async () => {
  const { s, modules } = stub(v("0.2.11"));
  s.downloadFails = true;
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.press("id:update-install");
  await app.waitUntil(() => pillText(app).includes("Retry"));
  s.downloadFails = false;
  const before = s.checks;
  await app.press("id:update-pill");
  await app.waitUntil(() => s.checks > before);
  await app.waitUntil(() => pillText(app).includes("New version"));
  app.dispose();
});

test("重试时检查又失败:标签留着、可再次重试,并提示原因", async () => {
  const { s, modules } = stub(v("0.2.11"));
  s.downloadFails = true;
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.press("id:update-install");
  await app.waitUntil(() => pillText(app).includes("Retry"));
  s.checkFails = true;
  const before = s.checks;
  await app.press("id:update-pill");
  await app.waitUntil(() => s.checks > before);
  await app.waitUntil(() => app.texts().some((x) => x.includes("offline")));
  expect(pillText(app)).toContain("Retry");
  // 网络恢复后再点重试照常
  s.checkFails = false;
  s.downloadFails = false;
  await app.press("id:update-pill");
  await app.waitUntil(() => pillText(app).includes("New version"));
  app.dispose();
});

// ---------------------------------------------------------------- 设置 › 关于、手动检查
// 注意:同一配置目录里前面的测试已跳过 0.2.9。

async function openAbout(app: Awaited<ReturnType<typeof launch>>["app"]) {
  await app.keyboard.press("mod+,");
  await app.press("id:settings-section-about");
}

test("设置里能取消跳过", async () => {
  const { modules } = stub(v("0.2.9"));
  const { app } = await launch(modules);
  expect(app.shows("id:update-pill")).toBe(false);
  await openAbout(app);
  await app.waitFor("id:update-skipped");
  await app.press("id:update-unskip");
  await app.waitFor("id:update-pill");
  expect(pillText(app)).toContain("0.2.9");
  app.dispose();
});

test("手动检查无视跳过", async () => {
  const { modules } = stub(v("0.2.12"));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.press("id:update-skip");
  await app.waitUntil(() => !app.shows("id:update-pill"));
  await openAbout(app);
  await app.press("id:check-update");
  await app.waitFor("id:update-panel");
  expect(app.shows("text:/Datum 0\\.2\\.12/")).toBe(true);
  app.dispose();
});

test("已是最新给出提示", async () => {
  const { modules } = stub(null);
  const { app } = await launch(modules);
  await openAbout(app);
  await app.press("id:check-update");
  await app.waitFor("text:/latest version.*0\\.2\\.8/");
  app.dispose();
});

// ---------------------------------------------------------------- 安装前确认

test("没有待处理工作直接更新", async () => {
  const { s, modules } = stub(v("0.2.14"));
  const { app } = await launch(modules);
  await app.press("id:update-pill");
  await app.press("id:update-install");
  await app.waitUntil(() => s.downloads === 1);
  expect(app.shows("id:update-confirm")).toBe(false);
  app.dispose();
});

test("有暂存编辑时先确认", async () => {
  const { s, modules } = stub(v("0.2.14"));
  const { app } = await launch(modules);
  await app.press("id:rail-c-roastery");
  await app.waitFor("label:products");
  await app.press("label:products");
  await app.waitUntil(() => app.texts().includes("Boquete"), { timeout: 15000 });
  await app.rightClick("text:Boquete");
  await app.chooseMenuItem("Edit");
  await app.waitFor("id:cell-editor");
  await app.type("id:cell-editor", "Edited ");
  await app.press("id:cell-stage");
  await app.waitFor("text:Staged");
  await app.press("id:cell-dialog-dismiss");
  await app.waitFor("text:Edit Cell", { state: "gone" });
  await app.press("id:update-pill");
  await app.press("id:update-install");
  await app.waitFor("id:update-confirm");
  expect(s.downloads).toBe(0);
  await app.press("id:update-confirm-ok");
  await app.waitUntil(() => s.downloads === 1);
  app.dispose();
});
