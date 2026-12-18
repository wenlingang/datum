import { expect, test } from "nsh/test";
import { errorText, isConnectionLost } from "./native";

test("断线错误:去掉标记后的文案不变,能被识别", () => {
  const lost = "\u0001lost\u0001连接已断开 · broken pipe";
  expect(errorText(lost)).toBe("连接已断开 · broken pipe");
  expect(errorText(new Error(lost))).toBe("连接已断开 · broken pipe");
  expect(isConnectionLost(lost)).toBe(true);
  expect(isConnectionLost(new Error(lost))).toBe(true);
});

test("其他错误:原样显示,不算断线", () => {
  expect(errorText("查询失败 · syntax error")).toBe("查询失败 · syntax error");
  expect(isConnectionLost("查询失败 · syntax error")).toBe(false);
  expect(isConnectionLost(new Error("x"))).toBe(false);
  expect(isConnectionLost(null)).toBe(false);
});
