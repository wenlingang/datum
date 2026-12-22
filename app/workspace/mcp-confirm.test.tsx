// MCP 写确认弹窗:AI 客户端发来的写语句排队弹出,执行 / 拒绝回给原生侧;窗口在后台时发系统通知。
import { expect, open, test } from "nsh/test";

const desktop = { platform: "macos", width: 1280, height: 800, locale: "en-US" } as const;

type Req = Record<string, unknown>;

function fakes() {
  const sink: { push: ((r: Req) => void) | null } = { push: null };
  const replies: [string, boolean][] = [];
  const shown: { title: string; body?: string | null }[] = [];
  const modules = {
    "datum/native": {
      // 长期订阅:回调留给测试推请求,promise 不结束
      "Mcp.onRequest": (cb: (r: Req) => void) => {
        sink.push = cb;
        return new Promise(() => {});
      },
      "Mcp.respond": (id: string, approved: boolean) => {
        replies.push([id, approved]);
      },
    },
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
  return { sink, replies, shown, modules };
}

const req = (id: string, extra: Partial<Req> = {}): Req => ({
  id,
  client: "Claude Code",
  connName: "shop",
  env: "prod",
  kind: "pg",
  sql: "DELETE FROM orders WHERE id = 1",
  risks: [{ level: "warning", kind: "DELETE" }],
  affected: 1,
  ...extra,
});

test("排队弹出:执行 / 拒绝回给原生侧,处理完一条再弹下一条", async () => {
  const f = fakes();
  const app = await open("../App.tsx", { ...desktop, modules: f.modules });
  await app.waitUntil(() => f.sink.push !== null);
  f.sink.push!(req("r1"));
  f.sink.push!(req("r2", { sql: "DROP TABLE orders", risks: [{ level: "danger", kind: "DROP" }], affected: null }));
  await app.waitFor("id:mcp-confirm");
  await app.waitFor("text:Claude Code wants to run this on shop");
  await app.waitFor("text:PROD");
  await app.waitFor("id:mcp-confirm-affected >> text:About 1 rows affected");
  await app.waitFor("id:mcp-confirm-queue >> text:1 more waiting");
  await app.press("id:mcp-execute");
  await app.waitUntil(() => f.replies.length === 1);
  expect(f.replies[0]).toEqual(["r1", true]);
  // 第二条:高危、估不出影响行数
  await app.waitFor("text:DROP");
  expect(app.shows("id:mcp-confirm-affected")).toBe(false);
  expect(app.shows("id:mcp-confirm-queue")).toBe(false);
  await app.press("id:mcp-reject");
  await app.waitUntil(() => f.replies.length === 2);
  expect(f.replies[1]).toEqual(["r2", false]);
  await app.waitFor("id:mcp-confirm", { state: "gone" });
  app.dispose();
});

test("窗口在后台:发系统通知,只写客户端与连接名", async () => {
  const f = fakes();
  const app = await open("../App.tsx", { ...desktop, modules: f.modules });
  await app.waitUntil(() => f.sink.push !== null);
  await app.setLifecycle("background");
  f.sink.push!(req("r3"));
  await app.waitUntil(() => f.shown.length === 1);
  expect(f.shown[0].title).toBe("AI is waiting for your confirmation");
  expect(f.shown[0].body).toBe("Claude Code · shop");
  app.dispose();
});
