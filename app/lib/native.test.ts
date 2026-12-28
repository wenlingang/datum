import { expect, test } from "nsh/test";
import { errorText, grid, isConnectionLost, mentionedTables } from "./native";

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

test("补全只传语句提到的表,结果与传整库一致", () => {
  const col = [{ name: "status", dataType: "text" }, { name: "doc", dataType: "jsonb" }];
  const columns = { Orders: col, order_items: col, "my table": col, 订单: col, users: col };
  const names = (sql: string) => Object.keys(mentionedTables(sql, columns)).sort();
  expect(names("SELECT * FROM orders WHERE status = '")).toEqual(["Orders"]);
  expect(names('SELECT * FROM "my table", 订单')).toEqual(["my table", "订单"].sort());
  expect(names("SELECT 1")).toEqual([]);
  const sql = "SELECT * FROM orders o WHERE o.status = 'a";
  expect(grid.valueContext(sql, sql.length, columns)?.table).toBe("Orders");
  const js = "SELECT * FROM users WHERE doc->'a";
  expect(grid.jsonKeyContext(js, js.length, columns)?.table).toBe("users");
  expect(grid.jsonKeyContext(sql, sql.length, columns)).toBe(null);
});
