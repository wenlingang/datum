// MCP 写确认队列:AI 客户端(Claude Code / Cursor)经本机 MCP 服务发来的写语句,排队等用户在 datum 里确认。
// 应用启动时订阅一次;一次只弹队首,处理完再弹下一条。原生侧 60 秒没回复按拒绝处理,这里同步把它移出队列。
// 窗口不在前台时发系统通知(只写客户端与连接名,不写 SQL:通知会上锁屏与通知中心)。

import { signal } from "nsh";
import { t } from "nsh/i18n";
import { notifyWhenAway } from "../lib/notify";
import { mcp } from "../lib/native";
import type { McpRequest } from "../lib/types";

/** 与原生侧自动拒绝的时限一致 */
const TIMEOUT_MS = 60_000;

const queue = signal<McpRequest[]>([]);
const timers = new Map<string, ReturnType<typeof setTimeout>>();
let started = false;

export const mcpQueue = {
  /** 正在等确认的第一条 */
  head: () => queue()[0] ?? null,
  /** 排在后面的条数 */
  waiting: () => Math.max(0, queue().length - 1),
};

function drop(id: string) {
  const timer = timers.get(id);
  if (timer) clearTimeout(timer);
  timers.delete(id);
  queue.update((q) => q.filter((r) => r.id !== id));
}

function enqueue(r: McpRequest) {
  if (r.cancelled) {
    drop(r.id);
    return;
  }
  queue.update((q) => [...q, r]);
  // 原生侧到时已按拒绝处理:这里只移出队列,不再回复
  timers.set(r.id, setTimeout(() => drop(r.id), TIMEOUT_MS));
  void notifyWhenAway(`mcp:${r.id}`, t("mcp.notify_title"), t("mcp.notify_body", { client: r.client, conn: r.connName }));
}

/** 订阅 MCP 写确认请求(启动时调一次:原生侧同时按设置启动服务,之后开关服务不用重新订阅)。 */
export function startMcpRequests() {
  if (started) return;
  started = true;
  try {
    void Promise.resolve(mcp.onRequest(enqueue)).catch(() => {}).finally(() => {
      started = false;
    });
  } catch {
    started = false;
  }
}

/** 回复队首(或指定)请求:执行 / 拒绝。 */
export function respondMcp(id: string, approved: boolean) {
  drop(id);
  try {
    mcp.respond(id, approved);
  } catch {
    // 原生侧已超时或服务已停:请求本来就作废了
  }
}
