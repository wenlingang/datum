// 系统通知:长任务结束时,窗口不在前台才发(在前台时应用内的提示就够了)。
// 通知只是提醒,发不出去(没权限、平台不支持)不影响任务本身,所以这里的失败都只忽略。

import { lifecycle, Notifications } from "nsh";

/** 用户开始一项可能很久的任务时问一次权限(系统只在第一次弹框,之后照用户的选择)。 */
export async function askNotifyPermission(): Promise<void> {
  try {
    if ((await Notifications.permission()) === "default") await Notifications.requestPermission();
  } catch {
    // 没有通知能力:任务照常,结束时只有应用内提示
  }
}

/** 窗口不在前台时发一条系统通知;`id` 相同的会替换旧的,点它时 `onNotificationPress` 收到这个 id。 */
export async function notifyWhenAway(id: string, title: string, body: string): Promise<void> {
  if (lifecycle() === "active") return;
  try {
    if ((await Notifications.permission()) === "granted") await Notifications.show({ id, title, body });
  } catch {
    // 同上:发不出去就算了
  }
}

const pressHandlers = new Map<string, (id: string) => void>();
let listening = false;

/** 按 id 前缀(如 "xfer:")处理点通知;同一前缀只留最后注册的。 */
export function onNotificationPress(prefix: string, handler: (id: string) => void) {
  pressHandlers.set(prefix, handler);
  if (listening) return;
  listening = true;
  try {
    Notifications.on("press", ({ id }) => {
      for (const [p, h] of pressHandlers) if (id.startsWith(p)) h(id);
    });
  } catch {
    listening = false;
  }
}
