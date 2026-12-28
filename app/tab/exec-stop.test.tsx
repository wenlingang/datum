// 停止、筛选报错、提交失败与撤销连点。夹具同 tab.test.tsx(一个 SQLite 连接,roastery-seed.sql)。

import { expect, open, test, type App } from "nsh/test";

const OPTS = { platform: "macos" as const, width: 1400, height: 900, locale: "en-US" };
const T = { timeout: 15000 };
const ENDLESS = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c";

type Stubs = Record<string, (...args: string[]) => unknown>;

async function start(stubs?: Stubs): Promise<App> {
  const app = await open("./testing/Harness.tsx", stubs ? { ...OPTS, modules: { "datum/native": stubs } as never } : OPTS);
  await app.waitFor("id:tab:SQL Query", T);
  return app;
}

async function replaceSql(app: App, sql: string) {
  await app.press("text:-- Top products by revenue");
  await app.keyboard.press("mod+a");
  await app.type("id:sql-editor", sql);
}

/** 执行过一次后焦点不在编辑器里:先点回当前这句,再全选改成新的。 */
async function retype(app: App, current: string, sql: string) {
  await app.press(`text:${current}`);
  await app.keyboard.press("mod+a");
  await app.type("id:sql-editor", sql);
}

async function stagePrefix(app: App, cell: string, prefix: string) {
  await app.rightClick(`id:result-grid >> text:${cell}`);
  await app.chooseMenuItem("Edit");
  await app.waitFor("id:cell-editor");
  await app.type("id:cell-editor", prefix);
  await app.press("id:cell-stage");
  await app.press("id:cell-dialog-dismiss");
  await app.waitFor("text:Edit Cell", { state: "gone" });
}

test("写语句还在准备(抓撤销快照)时点停止:不再执行,显示已取消", async () => {
  const app = await start();
  await replaceSql(
    app,
    "UPDATE categories SET name = 'STOPPED?' WHERE id = 1 AND (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 10000000) SELECT count(*) FROM c) > 0",
  );
  await app.press("id:run");
  await app.waitFor("id:stop", T);
  await app.press("id:stop");
  await app.waitFor("id:stop", { state: "gone", timeout: 60000 });
  expect(app.texts().some((s) => s.startsWith("Executed successfully"))).toBe(false);
  expect(app.shows("id:query-error")).toBe(true);
  app.dispose();
});

test("两个标签页共用连接:停排队的那个不影响正在跑的,正在跑的仍能停", async () => {
  const app = await start();
  await replaceSql(app, ENDLESS);
  await app.press("id:run");
  await app.waitFor("id:stop", T);
  // 第二个标签页的查询排在后面
  await app.keyboard.press("mod+t");
  await app.type("id:sql-editor", "SELECT 'second' AS v");
  await app.press("id:run");
  await app.waitFor("id:stop", T);
  await app.press("id:stop");
  await app.waitUntil(() => app.texts().includes("Cancelled"), { timeout: 5000 });
  // 第一个还在跑,停它才停
  await app.press("id:tab:SQL Query");
  expect(app.shows("id:stop")).toBe(true);
  await app.press("id:stop");
  await app.waitUntil(() => app.texts().some((s) => s.includes("interrupted")), { timeout: 5000 });
  app.dispose();
});

test("表浏览的筛选让查询报错:筛选条和原来的数据还在,改完能再试", async () => {
  const app = await start({
    "Db.query": (_kind: string, _id: string, sql: string) => {
      if (sql.includes(" WHERE ")) throw "Query failed · invalid input syntax for type timestamp";
      return { columns: ["id", "name"], rows: [["1", "stub row"]], affected: null };
    },
  });
  await app.press("id:tab:products");
  await app.waitUntil(() => app.texts().includes("stub row"), T);
  await app.keyboard.press("mod+f");
  await app.waitFor("id:filter-value:1", T);
  await app.type("id:filter-value:1", "abc");
  await app.press("id:filter-apply");
  await app.waitFor("id:query-error", T);
  expect(app.shows("id:filter-value:1")).toBe(true);
  expect(app.texts()).toContain("stub row");
  // 收起筛选条即取消条件,恢复正常
  await app.keyboard.press("mod+f");
  await app.waitFor("id:query-error", { state: "gone", ...T });
  app.dispose();
});

// 下面两条要让调用停在半路:用另一个标签页里真实的慢语句占住连接(替身挂起的调用会挡住测试步骤)

/** 新开一个查询 tab 跑停不下来的语句,占住连接。 */
async function hold(app: App) {
  await app.keyboard.press("mod+t");
  await app.type("id:sql-editor", ENDLESS);
  await app.press("id:run");
  await app.waitFor("id:stop", T);
}

test("提交期间排序后提交失败:有提示,暂存还在", async () => {
  const app = await start({
    "Db.commitEdits": () => {
      throw "Edit failed · boom";
    },
  });
  await app.press("id:tab:products");
  await app.waitUntil(() => app.texts().includes("Coffee 7"), T);
  await stagePrefix(app, "Coffee 7", "X ");
  await hold(app);
  await app.press("id:tab:products");
  await app.keyboard.press("mod+s");
  await app.press("id:th:name");
  await app.press("id:tab:SQL Query 2");
  await app.press("id:stop");
  await app.waitUntil(() => app.texts().some((s) => s.startsWith("Commit failed") && s.includes("boom")), T);
  await app.press("id:tab:products");
  expect(app.shows("id:staged-bar")).toBe(true);
  app.dispose();
});

test("撤销确认按钮连点两次:只执行一次", async () => {
  const app = await start();
  // 先建表,再在同一个编辑器里删一行:撤销是 INSERT,执行两遍第二遍会报主键冲突
  await replaceSql(app, "CREATE TABLE undo_twice (id INTEGER PRIMARY KEY); INSERT INTO undo_twice VALUES (1)");
  await app.keyboard.press("mod+shift+enter");
  await app.waitFor("id:open:undo_twice", T);
  await app.keyboard.press("mod+a");
  await app.type("id:sql-editor", "DELETE FROM undo_twice WHERE id = 1");
  await app.press("id:run");
  await app.waitFor("id:undo", T);
  await hold(app);
  await app.press("id:tab:SQL Query");
  await app.press("id:undo");
  await app.waitFor("id:undo-dialog");
  await app.press("id:undo-confirm");
  await app.press("id:undo-confirm").catch(() => {});
  await app.press("id:undo-cancel");
  await app.press("id:tab:SQL Query 2");
  await app.press("id:stop");
  await app.waitFor("text:Undone: 1 rows restored", T);
  await app.wait(500);
  expect(app.texts().some((s) => s.startsWith("Undo failed"))).toBe(false);
  app.dispose();
});

test("多条语句一条都没发出就停止:不回滚别处开着的事务", async () => {
  const app = await start();
  // 第一个标签页开着事务
  await replaceSql(app, "CREATE TABLE keep_txn (id INTEGER PRIMARY KEY)");
  await app.press("id:run");
  await app.waitFor("id:open:keep_txn", T);
  let current = "CREATE TABLE keep_txn (id INTEGER PRIMARY KEY)";
  for (const sql of ["BEGIN", "INSERT INTO keep_txn VALUES (1)"]) {
    await retype(app, current, sql);
    current = sql;
    await app.press("id:run");
    await app.waitUntil(() => app.texts().some((s) => s.startsWith("Executed successfully")), T);
    await app.wait(300);
  }
  await hold(app);
  // 第三个标签页的脚本排在慢语句后面,点停止立即结束
  await app.keyboard.press("mod+t");
  await app.type("id:sql-editor", "BEGIN; SELECT 1; COMMIT");
  await app.keyboard.press("mod+shift+enter");
  await app.waitFor("id:stop", T);
  await app.press("id:stop");
  await app.waitFor("id:stop", { state: "gone", timeout: 3000 });
  await app.press("id:tab:SQL Query 2");
  await app.press("id:stop");
  await app.waitFor("id:stop", { state: "gone", ...T });
  // 事务还在:能提交,数据没丢
  await app.press("id:tab:SQL Query");
  await retype(app, current, "COMMIT");
  await app.press("id:run");
  await app.wait(500);
  expect(app.texts().some((s) => s.startsWith("Executed successfully"))).toBe(true);
  expect(app.shows("id:query-error")).toBe(false);
  app.dispose();
});

test("脚本先提交了执行前的事务,再出错:只回滚它自己新开的那个", async () => {
  const app = await start();
  await replaceSql(app, "BEGIN");
  await app.press("id:run");
  await app.waitUntil(() => app.texts().some((s) => s.startsWith("Executed successfully")), T);
  await retype(app, "BEGIN", "COMMIT; BEGIN; SELECT * FROM no_such_table");
  await app.keyboard.press("mod+shift+enter");
  await app.waitUntil(() => app.texts().some((s) => s.includes("rolled back")), T);
  app.dispose();
});
