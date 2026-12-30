// 对话框的无头测试。必须在临时配置目录里跑,不碰用户真实配置:
//   DATUM_CONFIG_DIR=<临时目录> nsh test dialogs/dialogs.test.tsx
// 配置目录里要先放一个 SQLite 文件 test.db(测试连接、保存、导入都只用它)。
// (TSX 读不到未声明的环境变量,配置目录经原生模块取得。)

import { Db, Grid, Journal, Store } from "datum/native";
import { describe, expect, open, test } from "nsh/test";

const CONFIG = Store.configDir();
const SQLITE = `${CONFIG}/test.db`;

// 防误用:没设 DATUM_CONFIG_DIR 时 core 会用用户真实的配置目录
if (!/^\/(private\/)?(tmp|var\/folders)\//.test(CONFIG)) {
  throw new Error(`refusing to run against ${CONFIG}: set DATUM_CONFIG_DIR to a temporary directory`);
}

const start = (modules?: Record<string, Record<string, unknown>>) =>
  open("./testing/Harness.tsx", { platform: "macos", width: 1200, height: 800, ...(modules ? { modules: modules as never } : {}) });

// 测试里 fs 受沙箱限制,经原生模块读落盘文件
async function readJson(name: string): Promise<any> {
  return JSON.parse(Store.readSqlFile(`${CONFIG}/${name}`));
}

describe("connection form", () => {
  test("validates host, port and SQLite file per field before saving", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.waitFor("text:New Connection");
    await app.clear("id:conn-host");
    await app.clear("id:conn-port");
    await app.type("id:conn-port", "abc");
    await app.press("id:conn-save");
    await app.waitFor("id:conn-host-error");
    await app.waitFor("text:Port must be a whole number from 1 to 65535");
    // 改了哪格就清掉哪格的旧提示
    await app.type("id:conn-host", "db.local");
    await app.waitFor("id:conn-host-error", { state: "gone" });
    expect(app.shows("id:conn-port-error")).toBe(true);
    // 换成 SQLite,不选文件
    await app.press("label:Type");
    await app.press("text:SQLite");
    await app.type("id:conn-name", "local-file");
    await app.press("id:conn-save");
    await app.waitFor("text:Please choose a SQLite database file");
    expect(app.shows("text:New Connection")).toBe(true);
    app.dispose();
  });

  test("closing with unsaved edits asks before discarding; untouched form closes directly", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.waitFor("id:conn-form");
    await app.press("id:conn-form-dismiss");
    await app.waitFor("id:conn-form", { state: "gone" });
    expect(app.dialogs().length).toBe(0);
    await app.press("id:dev-new-conn");
    await app.type("id:conn-name", "draft");
    // 没设 handler:按「继续编辑」(cancel),表单还在
    await app.press("id:conn-form-dismiss");
    await app.waitUntil(() => app.dialogs().length === 1, { timeout: 5000 });
    expect(app.dialogs()[0]?.title).toBe("Discard changes?");
    expect(app.shows("id:conn-form")).toBe(true);
    app.onDialog(() => "Discard");
    await app.press("id:conn-form-dismiss");
    await app.waitFor("id:conn-form", { state: "gone" });
    app.dispose();
  });

  test("staging / prod PG and MySQL default to verifying the certificate unless SSL was picked", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.waitFor("text:/sslmode=prefer/");
    await app.press("text:PROD");
    await app.waitFor("text:/sslmode=verify-full/");
    // Redis 不能协商加密:仍是「优先」(不加密)
    await app.press("label:Type");
    await app.press("text:Redis");
    await app.waitFor("text:/^redis:\\/\\//");
    await app.press("label:Type");
    await app.press("text:MySQL");
    await app.waitFor("text:/mysql:.*sslmode=verify-full/");
    // 回到本地:回到「优先」
    await app.press("text:LOCAL");
    await app.waitFor("text:/sslmode=prefer/");
    // 手动选过之后不再跟着环境变(SSL 在默认收起的「高级」里)
    await app.press("id:conn-advanced");
    await app.press("label:SSL");
    await app.press("text:Require");
    await app.press("text:STAGING");
    await app.waitFor("text:/sslmode=require/");
    app.dispose();
  });

  test("previews the connection string as fields change", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.waitFor("text:postgresql://postgres@127.0.0.1:5432/postgres?sslmode=prefer");
    await app.type("id:conn-password", "secret");
    await app.waitFor("text:postgresql://postgres:••••@127.0.0.1:5432/postgres?sslmode=prefer");
    expect(app.texts().some((t) => t.includes("secret"))).toBe(false);
    // MySQL:端口与用户换成惯用默认值
    await app.press("label:Type");
    await app.press("text:MySQL");
    // MySQL 默认不带库名,预览也不再兜底成 postgres
    await app.waitFor("text:mysql://root:••••@127.0.0.1:3306/?sslmode=prefer");
    // Redis + Require:走 rediss://,不带 sslmode
    await app.press("label:Type");
    await app.press("text:Redis");
    await app.press("id:conn-advanced");
    await app.press("label:SSL");
    await app.press("text:Require");
    await app.waitFor("text:rediss://root:••••@127.0.0.1:6379/0");
    app.dispose();
  });

  test("tests a SQLite file, saves, refreshes the list and focuses it", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.press("label:Type");
    await app.press("text:SQLite");
    await app.type("id:conn-name", "temp-sqlite");
    await app.type("id:conn-file", SQLITE);
    await app.waitFor(`text:sqlite://${SQLITE}`);
    await app.press("id:conn-test");
    await app.waitFor("text:/^Connection OK · took \\d+ ms$/", { timeout: 15_000 });
    await app.press("id:conn-save");
    await app.waitFor("id:conn-form", { state: "gone" });
    await app.waitFor("text:temp-sqlite");
    const saved = (await readJson("connections.json")) as any;
    const list: any[] = Array.isArray(saved) ? saved : (saved.connections ?? []);
    const conn = list.find((c) => c.name === "temp-sqlite");
    expect(conn?.kind).toBe("sqlite");
    expect(conn?.filePath).toBe(SQLITE);
    await app.waitFor(`text:/active: ${conn.id}/`);
    app.dispose();
  });
  test("数据库下拉:连不上时在菜单里显示原因", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.clear("id:conn-port");
    await app.type("id:conn-port", "1");
    await app.press("label:List databases on this server");
    await app.waitUntil(() => app.texts().some((x) => x.startsWith("Failed to connect to PostgreSQL")), { timeout: 15_000 });
    app.dispose();
  });

  test("SSH 隧道:字段随认证方式切换、校验、预览,保存后密钥不回传", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    expect(app.shows("id:conn-ssh")).toBe(false);
    await app.press("id:conn-advanced");
    expect(app.shows("id:conn-ssh-fields")).toBe(false);
    await app.press("id:conn-ssh");
    await app.waitFor("id:conn-ssh-fields");
    // 表单变高后字段区自己滚动,底部按钮留在窗口内
    const save = app.layout("id:conn-save")!;
    expect(save.y + save.height).toBeLessThanOrEqual(800 * 0.97);
    // 默认密码认证:有密码框,没有私钥文件框
    expect(app.shows("id:conn-ssh-secret")).toBe(true);
    expect(app.shows("id:conn-ssh-key")).toBe(false);
    await app.type("id:conn-name", "via-bastion");
    await app.press("id:conn-save");
    await app.waitFor("text:Enter the SSH host");
    await app.type("id:conn-ssh-host", "bastion.example.com");
    // 用户名可不填(按 ~/.ssh/config 或本机登录名)
    await app.waitFor("text:/⇢ ssh bastion\\.example\\.com:22$/");
    await app.type("id:conn-ssh-user", "ops");
    await app.waitFor("text:/⇢ ssh ops@bastion\\.example\\.com:22$/");
    await app.type("id:conn-ssh-jump", "me@gw:2200");
    await app.waitFor("text:/⇢ me@gw:2200  ⇢ ssh ops@bastion\\.example\\.com:22$/");
    // 私钥:出现私钥文件框;agent:密码框消失
    await app.press("label:Key");
    await app.waitFor("id:conn-ssh-key");
    await app.waitFor("text:Passphrase");
    await app.press("label:Agent");
    await app.waitFor("id:conn-ssh-secret", { state: "gone" });
    await app.press("label:Password");
    await app.type("id:conn-ssh-secret", "jump-pw");
    expect(app.texts().some((t) => t.includes("jump-pw"))).toBe(false);
    await app.press("id:conn-save");
    await app.waitFor("id:conn-form", { state: "gone" });
    const saved = (await readJson("connections.json")) as any;
    const list: any[] = Array.isArray(saved) ? saved : (saved.connections ?? []);
    const conn = list.find((c) => c.name === "via-bastion");
    expect(conn?.ssh?.host).toBe("bastion.example.com");
    expect(conn?.ssh?.port).toBe(22);
    expect(conn?.ssh?.user).toBe("ops");
    expect(conn?.ssh?.proxyJump).toBe("me@gw:2200");
    expect(conn?.ssh?.auth).toBe("password");
    // local 环境:与数据库密码同样明文存在配置里
    expect(conn?.ssh?.secret).toBe("jump-pw");
    // 返回给界面的连接不带 SSH 密钥
    const listed = Store.connections() as any[];
    expect(listed.find((c) => c.name === "via-bastion")?.ssh?.secret ?? null).toBe(null);
    app.dispose();
  });

  test("连接测试失败时完整显示报错", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.clear("id:conn-port");
    await app.type("id:conn-port", "1");
    await app.press("id:conn-test");
    await app.waitFor("id:conn-test-error", { timeout: 15_000 });
    // 报错整段出现在提示框里,不再被截断成一行
    const full = app.texts().find((x) => x.startsWith("Failed to connect to PostgreSQL"));
    expect(full).toBeTruthy();
    expect(full!.endsWith("…")).toBe(false);
    app.dispose();
  });
});

describe("connection form · MCP", () => {
  test("MCP 访问:默认关闭;免确认只在本地出现,换到非本地退回逐条确认;prod 提示数据外发", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.press("id:conn-advanced");
    await app.waitFor("label:MCP Access");
    expect(app.shows("id:conn-mcp >> text:Off")).toBe(true);
    await app.press("label:MCP Access");
    await app.press("text:Writable (no confirmation)");
    await app.waitFor("id:conn-mcp >> text:Writable (no confirmation)");
    await app.press("text:STAGING");
    await app.waitFor("id:conn-mcp >> text:Writable (confirm each)");
    await app.press("label:MCP Access");
    await app.waitFor("text:Read-only");
    expect(app.shows("text:Writable (no confirmation)")).toBe(false);
    await app.press("text:Read-only");
    expect(app.shows("id:conn-mcp-prod-warning")).toBe(false);
    await app.press("text:PROD");
    await app.waitFor("id:conn-mcp-prod-warning");
    app.dispose();
  });

  test("MCP 访问随连接保存", async () => {
    const app = await start();
    await app.press("id:dev-new-conn");
    await app.press("label:Type");
    await app.press("text:SQLite");
    await app.type("id:conn-name", "mcp-sqlite");
    await app.type("id:conn-file", SQLITE);
    await app.press("id:conn-advanced");
    await app.press("label:MCP Access");
    await app.press("text:Read-only");
    await app.press("id:conn-save");
    await app.waitFor("id:conn-form", { state: "gone" });
    const saved = (await readJson("connections.json")) as any;
    const list: any[] = Array.isArray(saved) ? saved : (saved.connections ?? []);
    expect(list.find((c) => c.name === "mcp-sqlite")?.mcpAccess).toBe("readOnly");
    app.dispose();
  });
});

describe("settings · MCP", () => {
  test("显示运行状态、打码的令牌与接入命令,复制的是完整令牌", async () => {
    const copied: string[] = [];
    const status = { enabled: true, port: 47821, token: "tok-secret-9f3a", running: true, error: null };
    const app = await start({
      "datum/native": { "Mcp.status": () => status },
      nsh: { "Clipboard.writeText": (s: string) => void copied.push(s) },
    });
    await app.press("id:dev-settings");
    await app.press("id:settings-section-mcp");
    await app.waitFor("text:Running on 127.0.0.1:47821");
    await app.waitFor("text:••••••••9f3a");
    // 文本里有引号,不走选择器,直接比屏幕上的文字
    await app.waitUntil(() =>
      app.texts().includes('claude mcp add --transport http datum http://127.0.0.1:47821/mcp --header "Authorization: Bearer ••••••••9f3a"'),
    );
    await app.waitUntil(() =>
      app.texts().includes('{"mcpServers":{"datum":{"url":"http://127.0.0.1:47821/mcp","headers":{"Authorization":"Bearer ••••••••9f3a"}}}}'),
    );
    expect(app.texts().some((x) => x.includes("tok-secret"))).toBe(false);
    await app.press("id:mcp-claude-copy >> role:button");
    await app.waitUntil(() => copied.length === 1);
    expect(copied[0]).toBe(
      'claude mcp add --transport http datum http://127.0.0.1:47821/mcp --header "Authorization: Bearer tok-secret-9f3a"',
    );
    app.dispose();
  });

  test("总开关:默认关闭,打开时启动服务", async () => {
    const calls: boolean[] = [];
    let status = { enabled: false, port: 47821, token: "", running: false, error: null as string | null };
    const app = await start({
      "datum/native": {
        "Mcp.status": () => status,
        "Mcp.setEnabled": (on: boolean) => {
          calls.push(on);
          status = { ...status, enabled: on, running: on, token: on ? "tok-new-0001" : "" };
          return status;
        },
      },
    });
    await app.press("id:dev-settings");
    await app.press("id:settings-section-mcp");
    await app.waitFor("id:mcp-status");
    expect(app.shows("id:mcp-claude")).toBe(false);
    await app.press("id:mcp-enabled");
    await app.waitFor("text:Running on 127.0.0.1:47821");
    expect(calls).toEqual([true]);
    await app.waitFor("id:mcp-claude");
    app.dispose();
  });
});

describe("settings", () => {
  test("appearance changes are written to ui_prefs.json", async () => {
    const app = await start();
    await app.press("id:dev-settings-general");
    await app.waitFor("text:Appearance");
    await app.press("label:Theme");
    await app.press("text:Light");
    await app.waitUntil(() => app.shows("text:/theme: light/"));
    await app.press("label:Font Size");
    await app.press("text:Large (15px)");
    await app.type("id:pref-max-rows-custom", "2500");
    await app.submit("id:pref-max-rows-custom");
    await app.waitFor("text:/maxRows: 2500/");
    const prefs = await readJson("ui_prefs.json");
    expect(prefs.theme).toBe("light");
    expect(prefs.fontSize).toBe(15);
    expect(prefs.maxRows).toBe(2500);
    app.dispose();
  });

  test("adds a provider, edits it, and saves to ai_settings.json", async () => {
    const app = await start();
    await app.press("id:dev-settings");
    await app.waitFor("text:No AI providers yet");
    await app.press("text:Add Provider");
    await app.press("text:OpenAI");
    await app.waitFor("id:provider-base-url");
    await app.clear("id:provider-base-url");
    // 本机拒绝连接的地址:获取模型只会得到错误,不会请求真实服务商
    await app.type("id:provider-base-url", "http://127.0.0.1:9/v1");
    await app.type("id:model-add", "gpt-test");
    await app.submit("id:model-add");
    await app.waitFor("text:gpt-test");
    const ai = await readJson("ai_settings.json");
    const p = ai.providers.find((x: any) => x.name === "OpenAI");
    expect(p.baseUrl).toBe("http://127.0.0.1:9/v1");
    expect(p.models).toEqual([{ id: "gpt-test", enabled: true }]);
    await app.press("id:models-fetch");
    await app.waitFor("id:settings-notice", { timeout: 15_000 });
    app.dispose();
  });

  test("AI reading production data is off by default and the switch is saved", async () => {
    const app = await start();
    await app.press("id:dev-settings");
    await app.press("id:settings-section-privacy");
    await app.waitFor("text:Let AI read data from production connections");
    // 同步读落盘文件(waitUntil 的条件必须是同步的)
    const saved = () => {
      try {
        return JSON.parse(Store.readSqlFile(`${CONFIG}/ai_settings.json`)).allowProdData;
      } catch {
        return undefined;
      }
    };
    expect(saved()).toBeFalsy();
    await app.press("id:allow-prod-data");
    await app.waitUntil(() => saved() === true, { timeout: 5000 });
    await app.press("id:allow-prod-data");
    await app.waitUntil(() => saved() === false, { timeout: 5000 });
    app.dispose();
  });

  test("CSV formula guard is off by default; turning it on is saved and applied to CSV output", async () => {
    const app = await start();
    await app.press("id:dev-settings");
    await app.press("id:settings-section-privacy");
    await app.waitFor("text:Stop spreadsheet apps from running formulas in CSV");
    const saved = () => {
      try {
        return JSON.parse(Store.readSqlFile(`${CONFIG}/ui_prefs.json`)).csvFormulaGuard;
      } catch {
        return undefined;
      }
    };
    const csv = () => Grid.toCsv(["v"], [["=1+1"], ["-5"]]);
    expect(saved()).toBeFalsy();
    expect(csv()).toBe("v\r\n=1+1\r\n-5");
    await app.press("id:csv-formula-guard");
    await app.waitUntil(() => saved() === true, { timeout: 5000 });
    expect(csv()).toBe("v\r\n'=1+1\r\n-5");
    await app.press("id:csv-formula-guard");
    await app.waitUntil(() => saved() === false, { timeout: 5000 });
    expect(csv()).toBe("v\r\n=1+1\r\n-5");
    app.dispose();
  });

  test("write journal settings: on by default, row data and retention are saved", async () => {
    const app = await start();
    await app.press("id:dev-settings");
    await app.press("id:settings-section-privacy");
    await app.waitFor("text:Record every write in the Write Journal");
    type S = { enabled: boolean; storeRows: boolean; retentionDays: number };
    const settings = () => Journal.settings() as S;
    expect(settings()).toEqual({ enabled: true, storeRows: true, retentionDays: 90 });
    await app.press("id:journal-store-rows");
    await app.waitUntil(() => settings().storeRows === false, { timeout: 5000 });
    await app.press("label:90 days");
    await app.press("text:30 days");
    await app.waitUntil(() => settings().retentionDays === 30, { timeout: 5000 });
    await app.press("id:journal-enabled");
    await app.waitUntil(() => settings().enabled === false, { timeout: 5000 });
    // 恢复默认,不影响别的测试
    Journal.saveSettings({ enabled: true, storeRows: true, retentionDays: 90 });
    app.dispose();
  });

  test("keyboard shortcuts: recording saves to ui_prefs.json, restoring the default removes it", async () => {
    // 无头的 macOS 不模拟录制框要听的原始按键(onKeyDown),按 Linux 跑
    const app = await open("./testing/Harness.tsx", { platform: "linux", width: 1200, height: 800 });
    await app.press("id:dev-settings");
    await app.press("id:settings-section-keymap");
    await app.waitFor("id:keymap-key-datum-NewQuery >> text:Ctrl+T");
    const saved = () => {
      try {
        return JSON.parse(Store.readSqlFile(`${CONFIG}/ui_prefs.json`)).keymap?.["datum::NewQuery"];
      } catch {
        return undefined;
      }
    };
    await app.press("id:keymap-record-datum-NewQuery");
    await app.waitFor("id:keymap-recorder");
    await app.keyboard.press("mod+shift+n");
    await app.waitFor("id:keymap-key-datum-NewQuery >> text:Ctrl+Shift+N");
    await app.waitUntil(() => saved() === "mod+shift+n", { timeout: 5000 });
    await app.press("id:keymap-reset-datum-NewQuery");
    await app.waitFor("id:keymap-key-datum-NewQuery >> text:Ctrl+T");
    await app.waitUntil(() => saved() === undefined, { timeout: 5000 });
    app.dispose();
  });

  test("about shows the version and the development-build state", async () => {
    const app = await start();
    await app.press("id:dev-settings-about");
    await app.waitFor("text:Development build; auto-update is unavailable");
    expect(app.shows("id:app-version")).toBe(true);
    app.dispose();
  });
});

describe("import", () => {
  test("imports statements into the SQLite connection in one transaction", async () => {
    const app = await start();
    await app.waitFor("text:temp-sqlite");
    await app.press("id:dev-import");
    await app.waitFor("text:Import Database");
    await app.type("id:import-sql", "create table imp_test(id integer primary key);\ninsert into imp_test(id) values (1);");
    await app.waitFor("text:2 statements");
    await app.press("id:import-run");
    await app.waitFor("text:/^Import complete: 2 statements/", { timeout: 15_000 });
    app.dispose();
  });

  test("typing and running right away imports the latest text (statement split is debounced)", async () => {
    const app = await start();
    await app.waitFor("text:temp-sqlite");
    await app.press("id:dev-import");
    await app.waitFor("text:Import Database");
    await app.type("id:import-sql", "create table imp_fast(id integer primary key);\ninsert into imp_fast(id) values (1);");
    // 不等条数刷新就点运行
    await app.press("id:import-run");
    await app.waitFor("text:/^Import complete: 2 statements/", { timeout: 15_000 });
    app.dispose();
  });

  test("粘贴的 SQL 没导入就关闭:先确认;导入成功后直接关", async () => {
    const app = await start();
    await app.waitFor("text:temp-sqlite");
    await app.press("id:dev-import");
    await app.waitFor("text:Import Database");
    await app.type("id:import-sql", "create table if not exists imp_esc(id integer);");
    // 没设 handler:按「继续编辑」
    await app.press("id:import-dismiss");
    await app.waitUntil(() => app.dialogs().length === 1, { timeout: 5000 });
    expect(app.dialogs()[0]?.title).toBe("Discard changes?");
    expect(app.shows("id:import-sql")).toBe(true);
    await app.press("id:import-run");
    await app.waitFor("text:/^Import complete: 1 statements/", { timeout: 15_000 });
    await app.press("id:import-dismiss");
    await app.waitFor("id:import-sql", { state: "gone" });
    expect(app.dialogs().length).toBe(1);
    app.dispose();
  });

  test("CSV 导入成新表:预览推断列、改表名、单事务插入;重名表报错", async () => {
    const csv = `${CONFIG}/people list.csv`;
    Store.writeTextFile(csv, "﻿id;name;score;zip\n1;Ann;3.5;007\n2;Bob;4;010\n");
    const app = await start();
    await app.waitFor("text:temp-sqlite");
    await app.press("id:dev-import-data");
    await app.waitFor("id:import-data-path");
    await app.type("id:import-data-path", csv);
    // 分号由自动探测得出;四列,按 2 行推断
    await app.waitFor("text:/^CSV · Semicolon \\( ; \\) \\(detected\\) · 4 columns · types inferred from 2 rows/");
    await app.press("id:import-col-include-3");
    await app.clear("id:import-data-table");
    await app.type("id:import-data-table", "people_imp");
    await app.press("id:import-data-run");
    await app.waitFor("text:Import complete: 2 rows into people_imp", { timeout: 15_000 });
    const conn = (Store.connections() as any[]).find((c) => c.name === "temp-sqlite");
    const r = (await Db.query("sqlite", conn.id, "select typeof(id), name, score from people_imp order by id", null)) as any;
    expect(r.columns).toEqual(["typeof(id)", "name", "score"]);
    expect(r.rows).toEqual([
      ["integer", "Ann", "3.5"],
      ["integer", "Bob", "4"],
    ]);
    // 再导一次同名新表:建表失败,整体回滚
    await app.press("id:import-data-run");
    await app.waitFor("text:/^Import failed: Failed to create the table/", { timeout: 15_000 });
    app.dispose();
  });

  test("CSV 导入在后台完成:发系统通知(只写连接名、行数与表名)", async () => {
    const shown: { title: string; body?: string | null }[] = [];
    const csv = `${CONFIG}/notify.csv`;
    Store.writeTextFile(csv, "id,name\n1,Ann\n2,Bob\n3,Cy\n");
    const app = await start({
      nsh: {
        "Notifications.permission": () => "granted",
        "Notifications.requestPermission": () => "granted",
        "Notifications.show": (o: { title: string; body?: string | null }) => {
          shown.push(o);
          return true;
        },
        "Notifications.on": () => () => {},
      },
    });
    await app.waitFor("text:temp-sqlite");
    await app.press("id:dev-import-data");
    await app.type("id:import-data-path", csv);
    await app.waitFor("text:/^CSV · Comma/");
    await app.clear("id:import-data-table");
    await app.type("id:import-data-table", "notify_imp");
    await app.setLifecycle("background");
    await app.press("id:import-data-run");
    await app.waitUntil(() => shown.length === 1, { timeout: 15_000 });
    expect(shown[0].title).toBe("Import finished");
    expect(shown[0].body).toBe("temp-sqlite · 3 rows → notify_imp");
    app.dispose();
  });

  test("JSON Lines 追加到已有表:按列名对齐,表里没有的列跳过", async () => {
    const jsonl = `${CONFIG}/more.jsonl`;
    Store.writeTextFile(jsonl, '{"ID":3,"Name":"Cy","extra":{"a":1}}\n{"ID":4,"Name":"Di"}\n');
    const app = await start();
    await app.waitFor("text:temp-sqlite");
    await app.press("id:dev-import-data");
    await app.type("id:import-data-path", jsonl);
    await app.waitFor("text:/^JSON Lines · 3 columns/");
    await app.press("label:Existing Table");
    await app.press("label:Table");
    await app.press("text:people_imp");
    await app.waitFor("text:Not in the table; skipped");
    await app.press("id:import-data-run");
    await app.waitFor("text:/^Import complete: 2 rows into people_imp Skipped columns not in the table: extra$/", {
      timeout: 15_000,
    });
    const conn = (Store.connections() as any[]).find((c) => c.name === "temp-sqlite");
    const r = (await Db.query("sqlite", conn.id, "select id, name, score from people_imp where id > 2 order by id", null)) as any;
    expect(r.rows).toEqual([
      ["3", "Cy", null],
      ["4", "Di", null],
    ]);
    app.dispose();
  });
});
