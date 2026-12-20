// 长任务(查询、数据对比、导入、生成测试数据)结束时的提示,规则与迁移、AI 回复一致:
// 窗口不在前台 → 系统通知(正文只写连接名、表名、用时,不写数据:通知会上锁屏与通知中心);
// 窗口在前台 → 由调用方决定要不要应用内提示(人不在这个 tab 上时才提示;对话框自己会显示结果)。

import { lifecycle } from "nsh";
import { notifyWhenAway, onNotificationPress } from "../lib/notify";
import { toast } from "./toast";

export interface TaskDone {
  /** 通知 id 的种类前缀后半段(如 "query"),与一次任务的唯一后缀拼成 id */
  kind: string;
  title: string;
  body: string;
  level: "success" | "error";
  /** 窗口在前台时是否给应用内提示 */
  toastInApp: boolean;
  /** 点通知时(应用已被带到前台)要做的事,如切回那个 tab */
  onPress?: () => void;
}

const handlers = new Map<string, () => void>();
let seq = 0;

export function notifyTaskDone(d: TaskDone) {
  if (lifecycle() === "active") {
    if (d.toastInApp) toast[d.level](`${d.title} · ${d.body}`);
    return;
  }
  const id = `task:${d.kind}:${Date.now()}:${++seq}`;
  if (d.onPress) {
    handlers.set(id, d.onPress);
    onNotificationPress("task:", (pressed) => handlers.get(pressed)?.());
  }
  void notifyWhenAway(id, d.title, d.body);
}

/** 用时的可读写法(秒,一位小数)。 */
export function seconds(ms: number): string {
  return (ms / 1000).toFixed(1);
}
