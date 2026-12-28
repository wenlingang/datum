// 改连接配置、切库删库、Redis 新建 key、AI 卡片的目标库:原生的连接 / 查询用替身,不连任何真实服务。
// 夹具见 testing/run-tests.sh 的 conn-edit。

import { Store } from "datum/native";
import { expect, open, test } from "nsh/test";
import { emptyDraft, withKind } from "./connection";

const CONFIG = Store.configDir();
if (!/^\/(private\/)?(tmp|var\/folders)\//.test(CONFIG)) {
  throw new Error(`refusing to run against ${CONFIG}: set DATUM_CONFIG_DIR to a temporary directory`);
}

const desktop = { platform: "macos", width: 1280, height: 800, locale: "en-US" } as const;
const saved = () => Store.connections() as { id: string; name: string; host: string; database: string }[];

function fake(extra: Record<string, (...args: any[]) => unknown> = {}) {
  return {
    "datum/native": {
      "Db.connect": () => null,
      "Db.disconnect": () => null,
      "Db.listObjects": () => ["orders"],
      "Db.listDatabases": () => ["d", "app", "other"],
      ...extra,
    },
  };
}

test("删本地库不连带删掉经 SSH 隧道的同名库连接", async () => {
  const queries: string[] = [];
  const app = await open("../App.tsx", {
    ...desktop,
    modules: fake({
      "Db.query": (_k: string, _id: string, sql: string) => {
        queries.push(sql);
        return { columns: [], rows: [], affected: 0 };
      },
    }),
  });
  await app.press("id:rail-c-a");
  await app.waitFor("id:table-list >> label:orders");
  await app.press("id:db-switcher");
  await app.waitFor("id:db-list >> label:app");
  app.onDialog(() => "Drop Database");
  await app.rightClick("id:db-list >> label:app");
  await app.press("label:Drop Database (DROP)");
  await app.waitUntil(() => queries.some((q) => q.startsWith("DROP DATABASE")));
  await app.wait(300);
  expect(saved().some((c) => c.id === "c-tunnel")).toBe(true);
  app.dispose();
});

test("从 local Redis 切到 prod Redis 后新建 key:先确认,写到 prod", async () => {
  const created: string[] = [];
  const app = await open("../App.tsx", {
    ...desktop,
    modules: fake({
      "Db.redisCreateKey": (id: string) => {
        created.push(id);
        return null;
      },
    }),
  });
  await app.press("id:rail-r-local");
  await app.waitFor("id:table-list >> label:orders");
  await app.press("id:rail-r-prod");
  await app.waitFor("id:table-list >> label:orders");
  await app.press("label:New Key");
  await app.type("id:rkey-new-name", "k1");
  await app.press("id:rkey-new-ok");
  await app.waitFor("id:rkey-confirm");
  expect(created).toEqual([]);
  await app.press("id:rkey-confirm-ok");
  await app.waitUntil(() => created.length > 0);
  expect(created).toEqual(["r-prod"]);
  app.dispose();
});

test("只改名称不重连;换了主机才按新配置重连", async () => {
  const original = saved().find((c) => c.id === "c-a")!;
  // 上一条留下的会话会在启动时恢复,连的是别的连接:先清掉
  Store.saveSession({ version: 1, tabs: [], active: {}, activeConn: null });
  const connects: string[] = [];
  const app = await open("../App.tsx", {
    ...desktop,
    modules: fake({
      "Db.connect": (_k: string, id: string) => {
        connects.push(`${id}@${saved().find((c) => c.id === id)?.host}`);
        return null;
      },
    }),
  });
  const edit = async (field: string, value: string) => {
    await app.press("label:Connection Actions");
    await app.press("label:Edit…");
    await app.clear(`id:${field}`);
    await app.type(`id:${field}`, value);
    await app.press("id:conn-save");
    await app.waitFor("id:conn-form", { state: "gone" });
    await app.wait(300);
  };
  try {
    await app.press("id:rail-c-a");
    await app.waitFor("id:table-list >> label:orders");
    expect(connects).toEqual(["c-a@127.0.0.1"]);
    await edit("conn-name", "renamed");
    expect(connects).toEqual(["c-a@127.0.0.1"]);
    await edit("conn-host", "new-host.example");
    expect(connects).toEqual(["c-a@127.0.0.1", "c-a@new-host.example"]);
  } finally {
    app.dispose();
    Store.saveConnection(original as never, null);
  }
});

test("改了连接的库名后,AI 卡片确认框写实际执行的库", async () => {
  const original = saved().find((c) => c.id === "c-a")!;
  Store.saveAiConversations({
    version: 1,
    convos: {
      "conn:c-a": {
        title: "t",
        updatedAt: 1,
        bound: { connId: "c-a", kind: "pg", label: "a / d" },
        messages: [
          { id: 1, role: "user", content: "delete it", hidden: false },
          { id: 2, role: "assistant", content: "OK:\n\n```sql\nDELETE FROM orders WHERE id = 1;\n```\n", hidden: false },
        ],
      },
    },
    active: { "c-a": "conn:c-a" },
  });
  Store.saveConnection({ ...original, database: "newdb" } as never, null);
  const app = await open("../App.tsx", { ...desktop, modules: fake({ "Db.writeImpact": () => null }) });
  try {
    await app.press("id:rail-c-a");
    await app.waitFor("id:table-list >> label:orders");
    await app.press("id:toggle-ai");
    await app.press("id:sql-run-2:1");
    await app.waitFor("id:sql-confirm");
    expect(app.shows("text:/will run on a \\/ newdb/")).toBe(true);
  } finally {
    app.dispose();
    Store.saveConnection(original as never, null);
    Store.saveAiConversations({ version: 1, convos: {}, active: {} });
  }
});

test("改了主机后,旧参数的测试失败提示消失;改名称不影响", async () => {
  const app = await open("../App.tsx", {
    ...desktop,
    modules: fake({
      "Store.testConnection": () => {
        throw "Couldn't connect to PostgreSQL · connection refused";
      },
    }),
  });
  await app.press("label:New Connection");
  await app.waitFor("id:conn-form");
  await app.press("id:conn-test");
  await app.waitFor("id:conn-test-error");
  await app.type("id:conn-name", "x");
  expect(app.shows("id:conn-test-error")).toBe(true);
  await app.type("id:conn-host", "9");
  await app.waitFor("id:conn-test-error", { state: "gone" });
  app.dispose();
});

test("切换数据库类型保留用户填过的值,切回来原样恢复", () => {
  const typed = { ...emptyDraft(), env: "prod" as const, port: "6000", user: "app", database: "shop" };
  const lite = withKind(typed, "sqlite");
  expect(lite.env).toBe("local");
  expect(withKind(lite, "pg")).toMatchObject({ env: "prod", port: "6000", user: "app", database: "shop" });
  expect(withKind(typed, "mysql")).toMatchObject({ env: "prod", port: "6000", user: "app", database: "shop" });
  expect(withKind(withKind(typed, "redis"), "pg")).toMatchObject({ user: "app", database: "shop" });
  // 没改过的跟着换成新类型的默认值
  expect(withKind(emptyDraft(), "mysql")).toMatchObject({ port: "3306", user: "root", database: "" });
  expect(withKind(withKind(emptyDraft(), "sqlite"), "mysql")).toMatchObject({ env: "local", port: "3306", user: "root" });
});
