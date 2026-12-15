// 结果网格拖选单元格区域后复制(headless)。用 run-tests.sh 的 tab-mask 夹具:roastery 库外加 customers 表
// (id / name / email / phone / password / tier),dev-sqlite 打开了遮罩,email / phone / password 是遮罩列。
// 复制出的是制表符分隔的展示值:遮罩列是遮罩后的值,原值不能出现在剪贴板里。
// 鼠标拖选由 DataTable 盖在格子上方的命中层处理,而 headless 的 drag 只把触摸发给所选视图及其祖先,
// 到不了命中层;拖选与 Shift 扩选得到的是同一种区域、走同一条复制路径,这里用 Shift 点击 / Shift 加方向键扩选。

import { expect, open, test, type App } from "nsh/test";

const OPTS = { platform: "macos" as const, width: 1200, height: 800, locale: "en-US" };
const RAW = ["alice@example.com", "bob@example.org", "carol@example.net", "13812345678", "13987654321", "15011112222", "hunter2", "pa55word", "s3cret!"];

async function openCustomers(): Promise<App> {
  const app = await open("./testing/Harness.tsx", OPTS);
  await app.waitFor("id:open:customers", { timeout: 15000 });
  await app.press("id:open:customers");
  await app.waitUntil(() => app.texts().includes("Alice"), { timeout: 15000 });
  return app;
}

/** 按复制快捷键,等剪贴板变成 `expected`;剪贴板里不能有任何原值。 */
async function copyExpect(app: App, expected: string) {
  await app.keyboard.press("mod+c");
  await app.waitUntil(() => app.clipboard() === expected, { timeout: 3000 }).catch(() => {
    throw new Error(`剪贴板是 ${JSON.stringify(app.clipboard())},期望 ${JSON.stringify(expected)}`);
  });
  for (const raw of RAW) expect(app.clipboard()).not.toContain(raw);
}

/** 点 `from`,按住 Shift 点 `to`。 */
async function shiftPress(app: App, from: string, to: string) {
  await app.press(from);
  await app.keyboard.down("shift");
  await app.press(to);
  await app.keyboard.up("shift");
}

test("Shift 点击扩选区域复制:制表符分隔,遮罩列是遮罩值;很快扩选不打开格子弹窗", async () => {
  const app = await openCustomers();
  await shiftPress(app, "text:Alice", "id:masked:1:phone");
  await copyExpect(app, "Alice\ta***@example.com\t138****5678\nBob\tb***@example.org\t139****4321");
  expect(app.texts()).not.toContain("View Cell");
  app.dispose();
});

test("Shift 加方向键扩选后复制", async () => {
  const app = await openCustomers();
  await app.press("text:Bob");
  for (let i = 0; i < 4; i++) await app.keyboard.press("shift+right");
  await app.keyboard.press("shift+down");
  await copyExpect(app, "Bob\tb***@example.org\t139****4321\t••••••\tbasic\nCarol\tc***@example.net\t150****2222\t••••••\tbasic");
  // 从右下往左上扩选:复制仍从选区左上角开始
  await app.wait(600);
  await shiftPress(app, "id:masked:2:password", "id:masked:0:email");
  await copyExpect(app, "a***@example.com\t138****5678\t••••••\nb***@example.org\t139****4321\t••••••\nc***@example.net\t150****2222\t••••••");
  app.dispose();
});

test("显示原值的格子复制原值,其余仍是遮罩值", async () => {
  const app = await openCustomers();
  await app.rightClick("text:b***@example.org");
  await app.chooseMenuItem("Reveal Value");
  await app.waitUntil(() => app.texts().includes("bob@example.org"), { timeout: 3000 });
  await shiftPress(app, "id:masked:0:email", "id:masked:2:email");
  await app.keyboard.press("mod+c");
  await app.waitUntil(() => app.clipboard() === "a***@example.com\nbob@example.org\nc***@example.net", { timeout: 3000 });
  app.dispose();
});
