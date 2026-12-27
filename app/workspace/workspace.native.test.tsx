// 工作区外壳在真实窗口里的交互(无头运行时不派发 onKeyDown,Esc 这类按键要在这里测)。
// 运行:app/testing/run-tests.sh native(需要能开窗口的桌面)

import { expect, open, test } from "nsh/test";

const desktop = { platform: "macos", width: 1200, height: 800, locale: "en-US" } as const;

test("改名:按 Esc 退出输入并保存当前名字", async () => {
  const app = await open("./fixtures/Seeded.tsx", desktop);
  await app.waitFor("id:tab-strip >> label:SQL Query");
  await app.rightClick("id:tab-strip >> label:SQL Query");
  await app.press("label:Rename");
  await app.waitFor("id:tab-rename");
  await app.clear("id:tab-rename");
  await app.type("id:tab-rename", "Top coffees");
  await app.keyboard.press("escape");
  await app.waitUntil(() => !app.shows("id:tab-rename"));
  expect(app.shows("id:tab-strip >> label:Top coffees")).toBe(true);
  app.dispose();
});

test("tab 栏:焦点在 tab 上时左右方向键 / Home / End 切换 tab(审查清单 32)", async () => {
  const app = await open("./fixtures/Seeded.tsx", desktop);
  await app.waitFor("id:tab-strip >> label:products");
  const selected = (name: string) => app.accessibility(`id:tab-strip >> role:tab[${name}]`)?.selected === true;
  // 点一下让「SQL Query」拿到键盘焦点(可点的 View 可聚焦)
  await app.press("id:tab-strip >> role:tab[SQL Query]");
  await app.waitUntil(() => selected("SQL Query"));
  await app.keyboard.press("right");
  await app.waitUntil(() => selected("products"));
  // 焦点跟着走:再按左键回到第一个
  await app.keyboard.press("left");
  await app.waitUntil(() => selected("SQL Query"));
  await app.keyboard.press("end");
  await app.waitUntil(() => selected("products"));
  await app.keyboard.press("home");
  await app.waitUntil(() => selected("SQL Query"));
  // 循环:第一个再按左键到最后一个
  await app.keyboard.press("left");
  await app.waitUntil(() => selected("products"));
  app.dispose();
});
