// 会写错 / 删错数据的几条路径:联合主键、同一行改主键又改别的列、弹窗开着时重排、注释里的语句。
// 夹具与 run-tests.sh 的 tab 块相同;用到的表由测试自己在编辑器里建(probe_ 开头)。

import { expect, open, test, type App } from "nsh/test";

const OPTS = { platform: "macos" as const, width: 1400, height: 900, locale: "en-US" };
const T = { timeout: 15000 };

async function start(modules?: Record<string, Record<string, unknown>>): Promise<App> {
  const app = await open("./testing/Harness.tsx", modules ? { ...OPTS, modules: modules as never } : OPTS);
  await app.waitFor("id:tab:SQL Query", T);
  return app;
}

async function replaceSql(app: App, sql: string) {
  await app.press("text:-- Top products by revenue");
  await app.keyboard.press("mod+a");
  await app.type("id:sql-editor", sql);
}

/** 用编辑器建一张表并打开它。 */
async function openNewTable(app: App, table: string, ddl: string, insert: string, waitText: string) {
  await replaceSql(app, `DROP TABLE IF EXISTS ${table}; CREATE TABLE ${table}${ddl}; INSERT INTO ${table} VALUES ${insert}`);
  await app.keyboard.press("mod+shift+enter");
  // DROP 会进风险审查
  await app.waitFor("id:risk-confirm", T);
  await app.press("id:risk-confirm");
  await app.waitFor(`id:open:${table}`, T);
  await app.press(`id:open:${table}`);
  await app.waitUntil(() => app.texts().includes(waitText), T);
}

/** 在格子里已有文本前面插入 prefix 并暂存,然后关掉弹窗。 */
async function stagePrefix(app: App, cell: string, prefix: string) {
  await app.rightClick(`id:result-grid >> text:${cell}`);
  await app.chooseMenuItem("Edit");
  await app.waitFor("id:cell-editor");
  await app.type("id:cell-editor", prefix);
  await app.press("id:cell-stage");
  await app.waitFor("text:Staged");
  await app.press("id:cell-dialog-dismiss");
  await app.waitFor("text:Edit Cell", { state: "gone" });
}

test("复合主键:只改一行,不该连带改掉第一列主键相同的其他行", async () => {
  const app = await start();
  await openNewTable(
    app,
    "probe_cpk",
    "(order_id INTEGER, line INTEGER, note TEXT, PRIMARY KEY(order_id, line))",
    "(1,1,'row-a'),(1,2,'row-b'),(2,1,'row-c')",
    "row-b",
  );
  await stagePrefix(app, "row-b", "X");
  await app.keyboard.press("mod+s");
  await app.waitFor("id:staged-bar", { state: "gone", ...T });
  await app.waitUntil(() => app.texts().includes("Xrow-b"), T);
  await app.wait(500);
  expect(app.texts()).toContain("row-a");
  app.dispose();
});

test("同一行先改主键再改别的列:第二处修改不该静默丢失", async () => {
  const app = await start();
  await openNewTable(app, "probe_pk", "(id INTEGER PRIMARY KEY, name TEXT)", "(7001,'pkrow')", "pkrow");
  await stagePrefix(app, "7001", "9");
  await stagePrefix(app, "pkrow", "New ");
  await app.keyboard.press("mod+s");
  await app.waitFor("id:staged-bar", { state: "gone", ...T });
  await app.waitUntil(() => app.texts().includes("97001"), T);
  await app.wait(500);
  expect(app.texts()).toContain("New pkrow");
  app.dispose();
});

test("弹窗开着时 ⌘S,网格重排后继续编辑:不该改到别的行", async () => {
  const app = await start();
  await openNewTable(app, "probe_sort", "(id INTEGER PRIMARY KEY, name TEXT)", "(1,'alpha'),(2,'bravo'),(3,'charlie')", "bravo");
  // 倒序:charlie, bravo, alpha
  await app.press("id:th:name");
  await app.waitUntil(() => app.texts().indexOf("charlie") < app.texts().indexOf("bravo"), T);
  await app.rightClick("id:result-grid >> text:bravo");
  await app.chooseMenuItem("Edit");
  await app.waitFor("id:cell-editor");
  await app.type("id:cell-editor", "zz ");
  await app.press("id:cell-stage");
  await app.waitFor("id:staged-bar", T);
  // 不关弹窗直接提交:重读后 zz bravo 排到第一行,原来的第二行变成 charlie
  await app.keyboard.press("mod+s");
  await app.waitFor("id:staged-bar", { state: "gone", ...T });
  await app.wait(800);
  await app.type("id:cell-editor", "again ");
  await app.keyboard.press("Escape");
  await app.waitFor("text:Edit Cell", { state: "gone" });
  await app.waitFor("id:staged-bar", T);
  expect(app.texts()).toContain("charlie");
  app.dispose();
});

test("运行全部:块注释里的 DELETE 不该执行", async () => {
  const app = await start();
  await replaceSql(app, "CREATE TABLE IF NOT EXISTS probe_cmt(id INTEGER); INSERT INTO probe_cmt VALUES (1),(2)");
  await app.keyboard.press("mod+shift+enter");
  await app.waitFor("id:open:probe_cmt", T);
  await app.wait(500);
  await app.keyboard.press("mod+a");
  await app.type("id:sql-editor", "/* not yet\nSELECT 1;\nDELETE FROM probe_cmt;\n*/\nSELECT count(*) AS left_rows FROM probe_cmt");
  await app.keyboard.press("mod+shift+enter");
  await app.wait(2000);
  await app.keyboard.press("mod+a");
  await app.type("id:sql-editor", "SELECT 'left=' || count(*) AS r FROM probe_cmt");
  await app.press("id:run");
  await app.waitUntil(() => app.texts().some((s) => /^left=\d/.test(s)), T);
  expect(app.texts().find((s) => /^left=\d/.test(s))).toBe("left=2");
  app.dispose();
});
