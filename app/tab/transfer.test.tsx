import { expect, open, type App } from "nsh/test";
import { test } from "nsh/test";

const desktop = { platform: "macos", width: 1400, height: 900, locale: "en-US" } as const;

/** 连接菜单打开迁移 tab(源 = src,默认目标 = dst)。 */
async function openFromConn(): Promise<App> {
  const app = await open("../App.tsx", desktop);
  await app.press("id:rail-c-src");
  await app.waitFor("id:table-list >> label:customers");
  await app.press("label:Connection Actions");
  await app.press("text:Compare & Migrate");
  await app.press("label:Copy Tables to Another Database…");
  await app.waitFor("id:transfer");
  await app.waitFor("id:xfer-table:customers");
  return app;
}

/** 规划完成(开始按钮可用)。 */
async function planned(app: App) {
  await app.waitUntil(() => app.enabled("id:xfer-start"), { timeout: 10_000 });
}

test("连接菜单迁移两张表到另一个库:规划出建表语句,完成后有汇总与提示", async () => {
  const app = await openFromConn();
  expect(app.texts()).toContain("dst / dst.db");
  expect(app.enabled("id:xfer-start")).toBe(false);
  await app.press("id:xfer-check:customers");
  await app.press("id:xfer-check:notes");
  await planned(app);
  expect(app.texts().some((s) => s.includes('CREATE TABLE "customers"'))).toBe(true);
  // 勾选的表会显示在右侧;点表名切换
  expect(app.shows("id:xfer-col:body")).toBe(true);
  await app.press("id:xfer-table:customers");
  await app.waitFor("id:xfer-col:email");

  await app.press("id:xfer-start");
  await app.waitFor("id:xfer-summary", { timeout: 15_000 });
  await app.waitUntil(() => app.texts().some((s) => s.startsWith("2 done, 0 failed")), { timeout: 15_000 });
  // 正看着迁移 tab:结果在汇总行里,不再弹提示
  expect(app.texts().some((s) => s.includes("Copy finished"))).toBe(false);
  expect(app.shows("id:xfer-status:customers")).toBe(true);
  app.dispose();
});

test("目标表已存在且模式为报错:标出原因、不能开始;改成追加后可以开始", async () => {
  const app = await openFromConn();
  await app.press("id:xfer-check:orders");
  await app.waitFor("id:xfer-table-error", { timeout: 10_000 });
  expect(app.enabled("id:xfer-start")).toBe(false);

  await app.press("id:xfer-mode");
  await app.press("text:Append rows");
  await planned(app);
  expect(app.shows("id:xfer-table-error")).toBe(false);
  expect(app.texts()).toContain("Append");
  // 目标表里没有的列标为不复制
  expect(app.texts()).toContain("Not in target table, skipped");
  app.dispose();
});

test("表右键迁移到 staging:改过的列类型进入脚本,开始前要确认", async () => {
  const app = await open("../App.tsx", desktop);
  await app.press("id:rail-c-src");
  await app.waitFor("id:table-list >> label:customers");
  await app.rightClick("id:table-list >> label:customers");
  await app.press("label:Copy to Another Database…");
  await app.waitFor("id:transfer");
  await app.press("id:xfer-target");
  await app.press("text:stg / stg.db");
  await planned(app);

  await app.clear("id:xfer-type:name");
  await app.type("id:xfer-type:name", "VARCHAR(80)");
  await app.submit("id:xfer-type:name");
  await app.waitUntil(() => app.texts().some((s) => s.includes('"name" VARCHAR(80) NOT NULL')), { timeout: 10_000 });
  await planned(app);

  await app.press("id:xfer-start");
  await app.waitFor("id:xfer-confirm");
  await app.press("id:xfer-confirm-ok");
  await app.waitUntil(() => app.texts().some((s) => s.startsWith("1 done, 0 failed")), { timeout: 15_000 });
  app.dispose();
});

test("换目标连接后,新的规划出来之前不能开始(旧规划作废)", async () => {
  const app = await open("../App.tsx", { ...desktop, clock: {} });
  await app.press("id:rail-c-src");
  await app.waitFor("id:table-list >> label:customers");
  await app.press("label:Connection Actions");
  await app.press("text:Compare & Migrate");
  await app.press("label:Copy Tables to Another Database…");
  await app.waitFor("id:xfer-table:notes");
  await app.press("id:xfer-check:notes");
  await app.press("id:xfer-mode");
  await app.press("text:Drop and recreate");
  await planned(app);
  // 时钟停住:规划的定时器不走,界面停在「换了目标、还没重新规划」
  app.clock!.pause();
  await app.press("id:xfer-target");
  await app.press("text:stg / stg.db");
  expect(app.enabled("id:xfer-start")).toBe(false);
  app.dispose();
});

/** 系统通知的测试替身:记下发出的通知与「点通知」监听的注册次数。
 *  (监听函数传不进替身,无头测不了点通知本身,切回 tab 要在真实应用里看) */
function notifyStub() {
  const shown: { id: string; title: string; body?: string | null }[] = [];
  let listens = 0;
  const modules = {
    nsh: {
      "Notifications.permission": () => "granted",
      "Notifications.requestPermission": () => "granted",
      "Notifications.show": (o: { id: string; title: string; body?: string | null }) => {
        shown.push(o);
        return true;
      },
      "Notifications.on": (ev: string) => {
        if (ev === "press") listens++;
        return () => {};
      },
    },
  };
  return { shown, modules, listens: () => listens };
}

/** 选 notes、换个目标表名(前面的测试已在 dst 建过 notes),等规划好。 */
async function prepareNotes(app: App, target: string) {
  await app.press("id:xfer-check:notes");
  // 前面的测试已在 dst 建过 notes:先报「已存在」,改名后才能开始
  await app.waitFor("id:xfer-table-error", { timeout: 10_000 });
  await app.clear("id:xfer-rename");
  await app.type("id:xfer-rename", target);
  await app.submit("id:xfer-rename");
  await app.waitUntil(() => app.texts().some((s) => s.includes(`CREATE TABLE "${target}"`)), { timeout: 10_000 });
  await planned(app);
}

test("窗口在后台时迁移完成:发系统通知,并监听点通知", async () => {
  const n = notifyStub();
  const app = await open("../App.tsx", { ...desktop, modules: n.modules });
  await app.press("id:rail-c-src");
  await app.waitFor("id:table-list >> label:customers");
  await app.press("label:Connection Actions");
  await app.press("text:Compare & Migrate");
  await app.press("label:Copy Tables to Another Database…");
  await app.waitFor("id:xfer-table:notes");
  await prepareNotes(app, "notes_bg");

  await app.setLifecycle("background");
  await app.press("id:xfer-start");
  await app.waitUntil(() => n.shown.length === 1, { timeout: 15_000 });
  expect(n.shown[0].title).toBe("Copy finished: 1 tables");
  expect(n.shown[0].body).toBe("src → dst");
  expect(n.shown[0].id.startsWith("task:xfer:")).toBe(true);
  expect(n.listens()).toBe(1);
  app.dispose();
});

test("窗口在前台、正看着迁移 tab 时完成:不弹提示,也不发系统通知(和其他长任务一致)", async () => {
  const n = notifyStub();
  const app = await open("../App.tsx", { ...desktop, modules: n.modules });
  await app.press("id:rail-c-src");
  await app.waitFor("id:table-list >> label:customers");
  await app.press("label:Connection Actions");
  await app.press("text:Compare & Migrate");
  await app.press("label:Copy Tables to Another Database…");
  await app.waitFor("id:xfer-table:notes");
  await prepareNotes(app, "notes_fg");
  await app.press("id:xfer-start");
  await app.waitUntil(() => app.texts().some((s) => s.startsWith("1 done, 0 failed")), { timeout: 15_000 });
  expect(app.texts().some((s) => s.includes("Copy finished"))).toBe(false);
  expect(n.shown.length).toBe(0);
  app.dispose();
});
