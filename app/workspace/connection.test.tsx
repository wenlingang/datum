// 连接异常提示:连接的真实状态、断线只提示一次、重新连接、唤醒后探测。
// 两个假的 PG 连接(见 testing/run-tests.sh 的 workspace-connection),原生的连接 / 表清单 / 探测用替身:
// `dead` 为真时抛断线错误(原生层加的前缀标记 + 文案),否则返回固定的表名。

import { expect, open, test } from "nsh/test";

const desktop = { platform: "macos", width: 1280, height: 800, locale: "en-US" } as const;
const LOST = "\u0001lost\u0001Connection lost · broken pipe";

function fakeNative() {
  const s = { dead: false, connects: 0, pings: 0, queryError: null as string | null, connectError: null as string | null, noTables: false };
  const modules = {
    "datum/native": {
      "Db.connect": () => {
        if (s.dead) throw LOST;
        if (s.connectError) throw s.connectError;
        s.connects++;
        return null;
      },
      "Db.listObjects": () => {
        if (s.dead) throw LOST;
        return s.noTables ? [] : ["orders", "users"];
      },
      "Db.query": () => {
        throw s.dead ? LOST : (s.queryError ?? "unexpected query");
      },
      "Db.ping": () => {
        s.pings++;
        if (s.dead) throw LOST;
        return "ok";
      },
    },
  };
  return { s, modules };
}

async function openA(modules: ReturnType<typeof fakeNative>["modules"], waitTables = true) {
  const app = await open("../App.tsx", { ...desktop, modules });
  await app.press("id:rail-c-a");
  if (waitTables) await app.waitFor("id:table-list >> label:orders");
  else await app.waitFor("id:status-conn >> text:Connected");
  return app;
}

async function refresh(app: Awaited<ReturnType<typeof open>>) {
  await app.press("label:Connection Actions");
  await app.press("label:Refresh Tables");
}

const toastCount = (app: Awaited<ReturnType<typeof open>>) => app.texts().filter((x) => x === "Lost connection to a").length;

test("已连接时刷新不重新连接", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  // 断言增量:启动时可能先恢复上次的当前连接(会话文件),那次 connect 不归这里管
  const base = f.s.connects;
  expect(base).toBeGreaterThanOrEqual(1);
  await refresh(app);
  await app.waitFor("id:table-list >> label:orders");
  expect(f.s.connects).toBe(base);
  app.dispose();
});

test("表清单断线:标为已断开并只提示一次;重新连接后恢复", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  const base = f.s.connects;
  f.s.dead = true;
  await refresh(app);
  await app.waitUntil(() => toastCount(app) === 1);
  await refresh(app);
  await app.wait(300);
  expect(toastCount(app)).toBe(1);
  await app.waitFor("id:status-conn >> text:Connection lost");

  f.s.dead = false;
  await app.press("id:status-reconnect");
  await app.waitFor("id:status-conn >> text:Connected");
  expect(f.s.connects).toBe(base + 1);
  expect(app.texts().some((x) => x.startsWith("Reconnected to a"))).toBe(true);
  app.dispose();
});

test("唤醒后探测已连接的库", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  f.s.dead = true;
  await app.wake();
  await app.waitFor("id:status-conn >> text:Connection lost", { timeout: 8000 });
  expect(f.s.pings).toBe(1);
  app.dispose();
});

async function runQuery(app: Awaited<ReturnType<typeof open>>) {
  await app.press("id:new-query-tab");
  await app.type("id:sql-editor", "SELECT 1");
  await app.press("id:run");
  await app.waitFor("id:query-error");
}

test("查询断线:tab 错误区给出重新连接,竖轨标红;重连后消失", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  f.s.dead = true;
  await runQuery(app);
  expect(app.texts()).toContain("Connection lost · broken pipe");
  expect(app.texts().some((x) => x.includes("\u0001"))).toBe(false);
  expect(app.shows("id:query-reconnect")).toBe(true);
  expect(app.shows("id:rail-lost:c-a")).toBe(true);
  f.s.dead = false;
  await app.press("id:query-reconnect");
  await app.waitUntil(() => !app.shows("id:query-reconnect") && !app.shows("id:rail-lost:c-a"));
  expect(app.shows("id:status-conn >> text:Connected")).toBe(true);
  app.dispose();
});

test("SQL 写错不算断线", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  f.s.queryError = "Query failed · syntax error at or near \"SELEC\"";
  await runQuery(app);
  expect(app.shows("id:query-reconnect")).toBe(false);
  expect(app.shows("id:rail-lost:c-a")).toBe(false);
  expect(app.shows("id:status-conn >> text:Connected")).toBe(true);
  app.dispose();
});

test("连不上时状态栏不显示已连接", async () => {
  const f = fakeNative();
  f.s.connectError = "Couldn't connect to PostgreSQL · connection refused";
  const app = await open("../App.tsx", { ...desktop, modules: f.modules });
  await app.press("id:rail-c-a");
  await app.waitFor("id:status-conn >> text:Not connected");
  expect(app.shows("id:status-conn >> text:Connected")).toBe(false);
  app.dispose();
});

test("导入 SQL 不重新连接(编辑器里的事务不会被换掉)", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  const base = f.s.connects;
  await app.press("label:Connection Actions");
  await app.press("text:Import / Export");
  await app.press("label:Import Database (SQL)…");
  await app.waitFor("id:import");
  await app.type("id:import-sql", "SELECT 1;");
  await app.press("id:import-run");
  await app.waitFor("id:import-report");
  expect(f.s.connects).toBe(base);
  app.dispose();
});

test("导出整库(表清单为空时)不重新连接", async () => {
  const f = fakeNative();
  f.s.noTables = true;
  const app = await openA(f.modules, false);
  const base = f.s.connects;
  await app.press("label:Connection Actions");
  await app.press("text:Import / Export");
  await app.press("label:Export Database…");
  await app.waitUntil(() => app.texts().includes("No tables to export"));
  expect(f.s.connects).toBe(base);
  app.dispose();
});

test("唤醒只探测一次:之后打开别的连接、状态变化都不再探测", async () => {
  const f = fakeNative();
  const app = await openA(f.modules);
  await app.wake();
  await app.waitUntil(() => f.s.pings === 1, { timeout: 8000 });
  await app.press("id:rail-c-b");
  await app.waitFor("id:table-list >> label:orders");
  await app.wait(5000);
  expect(f.s.pings).toBe(1);
  app.dispose();
});
