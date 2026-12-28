// 关闭 tab / 退出应用 / 删除连接前的确认:语句还在执行、有未提交的暂存修改。
// 夹具同 task-notify.test.tsx(连接 c-s 是真实的 SQLite,有一张表 t)。

import { Store } from "datum/native";
import { expect, open, test, type App } from "nsh/test";

const desktop = { platform: "macos", width: 1280, height: 800, locale: "en-US" } as const;
const T = { timeout: 15_000 };
/** 约 5 秒,能自己跑完 */
const SLOW_SQL = "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 60000000) SELECT count(*) FROM r";

async function openQuery(sql: string): Promise<App> {
  // 之前的测试留下的标签页会在启动时恢复:先清掉,只剩这里新开的一个
  Store.saveSession({ version: 1, tabs: [], active: {}, activeConn: null });
  const app = await open("../App.tsx", desktop);
  await app.press("id:rail-c-s");
  await app.waitFor("id:table-list >> label:t", T);
  await app.press("id:new-query-tab");
  await app.type("id:sql-editor", sql);
  return app;
}

const lastDialog = (app: App) => app.dialogs()[app.dialogs().length - 1];

/** 建一张有主键的表,打开它并暂存一处修改。 */
async function stageEdit(app: App) {
  await app.keyboard.press("mod+shift+enter");
  await app.waitFor("id:table-list >> label:guard_t", T);
  await app.press("id:table-list >> label:guard_t");
  await app.waitUntil(() => app.texts().includes("alpha"), T);
  await app.rightClick("id:result-grid >> text:alpha");
  await app.chooseMenuItem("Edit");
  await app.waitFor("id:cell-editor");
  await app.type("id:cell-editor", "new ");
  await app.press("id:cell-stage");
  await app.press("id:cell-dialog-dismiss");
  await app.waitFor("id:staged-bar", T);
}
const TABLE_SQL = "CREATE TABLE IF NOT EXISTS guard_t (id INTEGER PRIMARY KEY, name TEXT); INSERT OR REPLACE INTO guard_t VALUES (1, 'alpha')";

test("执行中关 tab:取消则留着,停止并关闭则中断语句", async () => {
  const app = await openQuery(SLOW_SQL);
  await app.press("id:run");
  await app.waitFor("id:stop", T);
  app.onDialog(() => "Cancel");
  await app.keyboard.press("mod+w");
  expect(lastDialog(app)?.buttons).toEqual(["Cancel", "Keep Running in Background", "Stop and Close"]);
  expect(app.shows("id:stop")).toBe(true);
  app.onDialog(() => "Stop and Close");
  await app.keyboard.press("mod+w");
  await app.waitFor("id:sql-editor", { state: "gone", timeout: 5000 });
  // 连接已让出来,不用等慢查询跑完
  await app.press("id:new-query-tab");
  await app.type("id:sql-editor", "SELECT 'free' AS v");
  await app.press("id:run");
  await app.waitFor("text:free", { timeout: 3000 });
  app.dispose();
});

test("没有语句在执行:关 tab 不问", async () => {
  const app = await openQuery("SELECT 1");
  await app.keyboard.press("mod+w");
  await app.waitFor("id:sql-editor", { state: "gone", timeout: 5000 });
  expect(app.dialogs().length).toBe(0);
  app.dispose();
});

test("有未提交的修改时退出、删除连接都会提示", async () => {
  const app = await openQuery(TABLE_SQL);
  await stageEdit(app);
  app.onDialog(() => "Cancel");
  await app.quitRequest();
  expect(lastDialog(app)?.buttons).toEqual(["Cancel", "Discard and Quit"]);
  expect(app.quit()).toBe(false);
  await app.rightClick("id:rail-c-s");
  await app.press("label:Delete");
  await app.waitUntil(() => (lastDialog(app)?.title ?? "").includes("slow"), T);
  expect(JSON.stringify(lastDialog(app))).toContain("haven't been committed");
  app.onDialog(() => "Discard and Quit");
  await app.quitRequest();
  await app.waitUntil(() => app.quit(), T);
});

test("没有未提交的修改:直接退出", async () => {
  const app = await openQuery("SELECT 1");
  await app.quitRequest();
  await app.waitUntil(() => app.quit(), T);
  expect(app.dialogs().length).toBe(0);
});
