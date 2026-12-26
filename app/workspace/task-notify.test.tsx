// 长查询完成提示:用时 ≥ 10 秒才提示;窗口不在前台发系统通知(只写 tab 标题、连接名、用时),
// 在前台且不在这个 tab 上给应用内提示;自己停止的不提示。
// 两个假的 PG 连接(同 workspace-connection),原生的连接 / 表清单 / 查询用替身;
// 查询替身返回前把应用的时钟往后拨,模拟一条跑了很久的查询。

import { expect, open, test, type App } from "nsh/test";

const desktop = { platform: "macos", width: 1280, height: 800, locale: "en-US" } as const;

function fakes(queryMs: number) {
  const shown: { id: string; title: string; body?: string | null }[] = [];
  const ref: { app: App | null; error: string | null } = { app: null, error: null };
  /** 导入 SQL 后台任务的替身:默认一开始就完成;`hold` 为真时停在第 1 条,取消后报已取消 */
  const imp = { hold: false, cancelled: false };
  const modules = {
    "datum/native": {
      "Db.connect": () => null,
      "Db.listObjects": () => ["orders"],
      "Db.importSqlStart": () => null,
      "Db.importSqlProgress": () =>
        imp.hold && !imp.cancelled
          ? { doneStatements: 1, total: 2, done: false, cancelled: false, error: null, count: null }
          : { doneStatements: imp.cancelled ? 1 : 2, total: 2, done: true, cancelled: imp.cancelled, error: null, count: imp.cancelled ? null : 2 },
      "Db.importSqlCancel": () => {
        imp.cancelled = true;
        return null;
      },

      "Db.query": () => {
        const clock = ref.app?.clock;
        clock?.setSystemTime(Date.now() + queryMs);
        if (ref.error) throw ref.error;
        return { columns: ["n"], rows: [["1"]], affected: null };
      },
    },
    nsh: {
      "Notifications.permission": () => "granted",
      "Notifications.requestPermission": () => "granted",
      "Notifications.show": (o: { id: string; title: string; body?: string | null }) => {
        shown.push(o);
        return true;
      },
      "Notifications.on": () => () => {},
    },
  };
  return { shown, ref, imp, modules };
}

async function openQuery(f: ReturnType<typeof fakes>) {
  const app = await open("../App.tsx", { ...desktop, clock: {}, modules: f.modules });
  f.ref.app = app;
  await app.press("id:rail-c-a");
  await app.waitFor("id:table-list >> label:orders");
  await app.press("id:new-query-tab");
  await app.type("id:sql-editor", "SELECT count(*) FROM orders");
  return app;
}

test("长查询在后台跑完:发系统通知,不含数据", async () => {
  const f = fakes(12_000);
  const app = await openQuery(f);
  await app.setLifecycle("background");
  await app.press("id:run");
  await app.waitUntil(() => f.shown.length === 1);
  expect(f.shown[0].title).toBe("Query finished");
  // 正文:tab 标题 · 连接名 · 用时;不含查询结果
  const m = /^SQL Query \d* ?· a · (\d+\.\d) s$/.exec(f.shown[0].body ?? "");
  expect(m !== null).toBe(true);
  expect(Number(m![1])).toBeGreaterThanOrEqual(12);
  app.dispose();
});

test("短查询不提示", async () => {
  const f = fakes(2_000);
  const app = await openQuery(f);
  await app.setLifecycle("background");
  await app.press("id:run");
  await app.waitFor("text:1");
  await app.wait(300);
  expect(f.shown.length).toBe(0);
  app.dispose();
});

test("长查询出错:通知标题说明出错", async () => {
  const f = fakes(12_000);
  f.ref.error = "Query failed · relation \"nope\" does not exist";
  const app = await openQuery(f);
  await app.setLifecycle("background");
  await app.press("id:run");
  await app.waitUntil(() => f.shown.length === 1);
  expect(f.shown[0].title).toBe("Query failed");
  app.dispose();
});

test("在前台且正看着这个 tab:不提示", async () => {
  const f = fakes(12_000);
  const app = await openQuery(f);
  await app.press("id:run");
  await app.waitFor("text:1");
  expect(app.texts().some((x) => x.startsWith("Query finished"))).toBe(false);
  expect(f.shown.length).toBe(0);
  app.dispose();
});

test("导入 SQL 在后台完成:发系统通知(只写连接名与条数)", async () => {
  const f = fakes(0);
  const app = await open("../App.tsx", { ...desktop, modules: f.modules });
  await app.press("id:rail-c-a");
  await app.waitFor("id:table-list >> label:orders");
  await app.press("label:Connection Actions");
  await app.press("text:Import / Export");
  await app.press("label:Import Database (SQL)…");
  await app.waitFor("id:import");
  await app.type("id:import-sql", "INSERT INTO orders VALUES (1); INSERT INTO orders VALUES (2);");
  await app.setLifecycle("background");
  await app.press("id:import-run");
  await app.waitUntil(() => f.shown.length === 1);
  expect(f.shown[0].title).toBe("Import finished");
  expect(f.shown[0].body).toBe("a · 2 statements");
  app.dispose();
});

test("导入 SQL 进行中显示第 n / 共 m 条,可取消;取消后中性提示、不发通知", async () => {
  const f = fakes(0);
  f.imp.hold = true;
  const app = await open("../App.tsx", { ...desktop, modules: f.modules });
  await app.press("id:rail-c-a");
  await app.waitFor("id:table-list >> label:orders");
  await app.press("label:Connection Actions");
  await app.press("text:Import / Export");
  await app.press("label:Import Database (SQL)…");
  await app.waitFor("id:import");
  await app.type("id:import-sql", "INSERT INTO orders VALUES (1); INSERT INTO orders VALUES (2);");
  await app.press("id:import-run");
  await app.waitFor("text:1 of 2 statements executed");
  await app.press("id:import-cancel");
  await app.waitFor("text:Import cancelled; the transaction was rolled back (DDL already run on MySQL is committed implicitly and stays)");
  expect(app.shows("id:import-close")).toBe(true);
  expect(f.shown.length).toBe(0);
  app.dispose();
});


// ---- 真实的 SQLite 慢查询(替身挂起的调用会挡住测试步骤,停止、切 tab 要在查询进行中做)

/** 递归 CTE 数到 6000 万:本机约 5 秒,足够在中途点停止或切 tab,又能自己跑完。 */
const SLOW_SQL = "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 60000000) SELECT count(*) FROM r";

function notifyOnly() {
  const shown: { title: string; body?: string | null }[] = [];
  const modules = {
    nsh: {
      "Notifications.permission": () => "granted",
      "Notifications.requestPermission": () => "granted",
      "Notifications.show": (o: { title: string; body?: string | null }) => {
        shown.push(o);
        return true;
      },
      "Notifications.on": () => () => {},
    },
  };
  return { shown, modules };
}

async function openSlow(modules: ReturnType<typeof notifyOnly>["modules"]) {
  const app = await open("../App.tsx", { ...desktop, clock: {}, modules });
  await app.press("id:rail-c-s");
  await app.waitFor("id:table-list >> label:t");
  await app.press("id:new-query-tab");
  await app.type("id:sql-editor", SLOW_SQL);
  return app;
}

/** 应用的时钟往后拨 12 秒:这次执行算「跑了很久」。 */
const ageQuery = (app: App) => app.clock!.setSystemTime(Date.now() + 12_000);

test("跑了很久之后点「停止」:不提示;停止后再跑一条长查询照常提示", async () => {
  const n = notifyOnly();
  const app = await openSlow(n.modules);
  await app.setLifecycle("background");
  await app.press("id:run");
  await app.waitFor("id:stop", { timeout: 10_000 });
  ageQuery(app);
  await app.press("id:stop");
  await app.waitUntil(() => !app.shows("id:stop"), { timeout: 10_000 });
  await app.wait(300);
  expect(n.shown.length).toBe(0);
  // 停止的标记只作用于那一次:再跑一次,让它自己跑完,照常提示
  await app.press("id:run");
  await app.waitFor("id:stop", { timeout: 10_000 });
  ageQuery(app);
  await app.waitUntil(() => n.shown.length === 1, { timeout: 30_000 });
  expect(n.shown[0].title).toBe("Query finished");
  app.dispose();
});

test("在前台但切到了别的 tab:长查询结束给应用内提示", async () => {
  const n = notifyOnly();
  const app = await openSlow(n.modules);
  await app.press("id:run");
  await app.waitFor("id:stop", { timeout: 10_000 });
  ageQuery(app);
  await app.press("id:new-query-tab");
  await app.waitUntil(() => app.texts().some((x) => x.startsWith("Query finished")), { timeout: 30_000 });
  expect(n.shown.length).toBe(0);
  app.dispose();
});
