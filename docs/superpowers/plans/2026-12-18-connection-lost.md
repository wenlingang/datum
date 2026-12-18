# 连接异常提示 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 用户会话断线时 core 能识别并告诉界面,界面如实显示连接状态、给出「重新连接」,重连后说明会话状态已丢失;睡眠唤醒后探测一次。

**Architecture:** core 新增 `ErrorKind::ConnectionLost`,只在用户会话(PG `session`、MySQL 固定会话、Redis 主连接)断线时产生;原生层把它编码进错误字符串的前缀,TS 的 `errorText` 去掉前缀、`isConnectionLost` 识别。界面在 `store/conns.ts` 维护每个连接的状态,主路径出错时上报;状态栏 / 顶栏 / 竖轨 / tab 错误区读状态显示。

**Tech Stack:** Rust(tokio-postgres 0.7、mysql_async 0.34、redis 0.27)、nsh 0.9 TSX(`wakeCount`、`nsh/test` 的 `modules` 替身与 `app.wake()`)。

**Spec:** `docs/superpowers/specs/2026-12-18-connection-lost-design.md`

## Global Constraints

- 只有用户会话断线才产生 `ConnectionLost`;辅助会话、连接池、专用连接(迁移、造数据、导出、Redis 实时 / EVAL / 集群分析)断线仍是 `Query`。
- 服务器返回的错误(语法、权限、约束、语句超时、取消)一律 `Query`;拿不准的归 `Query`。
- 断线后不自动换新会话:对该连接用户会话的操作一律返回 `ConnectionLost`,直到再次 `connect`。PG 辅助会话例外(本次调用里透明重拨重试一次)。
- `connect` 只在首次连接与用户点「重新连接」时调用;已连接时刷新表清单不调用 `connect`。
- 不做定时心跳、不自动重连、不发系统通知;唤醒探测只执行 `SELECT 1` / MySQL `ping()` / Redis `PING`,会话忙时跳过,超时 5 秒。
- Redis:应用自己发的命令超时 60 秒,超时归 `Query` 且不算断线;命令控制台(`RedisPool::exec`)不设超时。
- 用户看到的错误文案与现在一致(前缀标记绝不能显示出来)。
- 文案 en / zh-CN / zh-TW 三份;提交信息中文、不加 Claude 署名;作者邮箱 `wen.sprint@gmail.com`。
- 每个任务结束:`cargo test -p datum-core` 通过;动了 `app/` 的任务 `app/` 下 `nsh check` 通过、`nsh build` 无 `^warn`。
- 需要真实库的测试按迁移测试的做法:`DATUM_TEST_PG` / `DATUM_TEST_MYSQL` / `DATUM_TEST_REDIS`(端口),默认 `#[ignore]`;用临时容器跑,跑完停掉。

## Review Focus

1. 用户点「停止」取消的查询(PG `pg_cancel_backend`、MySQL `KILL QUERY`)→ 仍是 `Query`,连接不变 `lost`。→ Task 2、Task 3 测试 `cancel_is_not_lost`。
2. PG 辅助会话断了(诊断、表清单)而用户会话健康 → 本次调用透明重拨成功,连接不变 `lost`,用户会话里的事务还在。→ Task 2 测试 `aux_redials_and_session_txn_survives`。
3. 已是 `lost` 的连接再出一次断线错误 → 不重复弹提示。→ Task 6 测试 `断线只提示一次`。
4. 已连接时侧栏「刷新表」→ 不调 `db.connect`(PG 事务不丢)。→ Task 6 测试 `已连接时刷新不重新连接`。
5. 唤醒时会话正在跑长查询 → `ping` 返回忙、跳过,不排队等锁、不误报。→ Task 5 测试 `ping_skips_busy_session`。

---

### Task 1: 断线错误的分类与跨边界传递

**Files:**
- Modify: `crates/core/src/error.rs`(`ErrorKind`)
- Modify: `crates/core/locales/core.yml`
- Modify: `app/native/src/runtime.rs`(`err`)
- Modify: `app/lib/native.ts`(`errorText`,新增 `isConnectionLost`)
- Modify: 直接用 `String(e)` / `e.message` 显示原生错误的几处(`grep -rn "String(e)\|e\.message" app --include=*.ts --include=*.tsx`,测试文件除外),改用 `errorText`
- Test: `crates/core/src/error.rs` 内 `#[cfg(test)]`、`app/native/src/runtime.rs` 内 `#[cfg(test)]`、`app/lib/native.test.ts`(新建,进 `run-tests.sh` 的 tab-unit 组,写法同现有 `*.test.ts`)

**Interfaces:**
- Produces(Rust):`ErrorKind::ConnectionLost`;`AppError::connection_lost(detail: impl Into<String>) -> AppError`(message 为 `t!("core.err.connection_lost")`)
- Produces(原生):`runtime::LOST_MARK: &str = "\u{1}lost\u{1}"`;`err(e)` 对 `ConnectionLost` 返回 `LOST_MARK + e.display()`,其余不变
- Produces(TS):`errorText(e: unknown): string`(去掉开头的 `"\u0001lost\u0001"`);`isConnectionLost(e: unknown): boolean`
- 文案 `core.err.connection_lost`:en「Connection lost」/ zh-CN「连接已断开」/ zh-TW「連線已中斷」

- [ ] **Step 1: 写失败测试**:Rust `connection_lost_display` —— `AppError::connection_lost("broken pipe").display()` 含「连接已断开」(按当前语言)与 `broken pipe`;`runtime` 的 `err_marks_only_connection_lost` —— `ConnectionLost` 的结果以 `LOST_MARK` 开头,`Query` 的不带;TS `native.test.ts`:`errorText("\u0001lost\u0001连接已断开 · x") === "连接已断开 · x"`、`isConnectionLost` 对它为真、对 `"查询失败"` 与 `new Error("x")` 为假。
- [ ] **Step 2: 运行确认失败** `cargo test -p datum-core --lib connection_lost`、`cd app/native && cargo test --lib err_marks`、`app/testing/run-tests.sh tab`。
- [ ] **Step 3: 实现**上面的接口;把绕过 `errorText` 的显示点改过来。
- [ ] **Step 4: 运行确认通过**(同 Step 2),`nsh check`。
- [ ] **Step 5: 提交** `git commit -m "连接:断线错误单独分类,并带到界面"`

### Task 2: PG 用户会话断线识别、辅助会话透明重拨

**Files:**
- Modify: `crates/core/src/pg/client.rs`
- Create: `crates/core/tests/conn_lost.rs`(PG / MySQL / Redis 共用;助手函数照 `tests/transfer.rs` 的 `ctx()` / `pg_db()` 写法)

**Interfaces:**
- Consumes:Task 1 的 `AppError::connection_lost`
- Produces:`PgConn` 上取用户会话的唯一入口 `async fn session(&self) -> AppResult<MutexGuard<'_, Client>>`:`is_closed()` 时返回 `connection_lost`;用户会话上的操作出错后若 `client.is_closed()` 则把错误换成 `connection_lost(原 detail)`
- 辅助会话:`aux()` 拿到的连接上执行出错且 `is_closed()` → 重拨并重试这一次调用;仍失败按原错误(`Query`)返回
- `dial_inner`:`keepalives_interval(10s)`、`keepalives_retries(3)`(保留 `keepalives_idle(60s)`)
- `disconnect`:先从表里摘掉;等会话锁最多 5 秒,等不到就直接返回(删库流程只依赖「表里没了、之后不再用它」)

- [ ] **Step 1: 写失败测试**(`#[ignore]`,需 `DATUM_TEST_PG`):
  - `pg_session_lost_after_terminate`:另开连接 `pg_terminate_backend(<用户会话 pid>)` 后,`service::query` 返回 `ErrorKind::ConnectionLost`;再查一次仍是 `ConnectionLost`;`service::connect` 后查询成功
  - `pg_sql_errors_stay_query`:`SELECT * FROM nope` 与 `SELECT 1/0` 返回 `Query`
  - `cancel_is_not_lost`:`SELECT pg_sleep(5)` 执行中调用现有的取消接口 → `Query`,随后 `SELECT 1` 成功
  - `aux_redials_and_session_txn_survives`:用户会话 `BEGIN; CREATE TEMP TABLE t(x int)`;终止辅助会话的后端;`service::list_objects` 成功;用户会话上 `SELECT count(*) FROM t` 成功(事务与临时表还在)
- [ ] **Step 2: 运行确认失败**:起临时 `postgres:16-alpine`(trust,端口 25432),`DATUM_TEST_PG=25432 cargo test -p datum-core --test conn_lost -- --include-ignored pg_`。
- [ ] **Step 3: 实现**上面的接口(所有拿 `conn.session.lock()` 的地方都改走 `session()`)。
- [ ] **Step 4: 运行确认通过**(同 Step 2)+ `cargo test -p datum-core`。
- [ ] **Step 5: 提交** `git commit -m "连接:PG 用户会话断线识别为已断开,辅助会话断了透明重拨"`

### Task 3: MySQL 会话断线不再悄悄换新

**Files:**
- Modify: `crates/core/src/my/client.rs`
- Modify: `crates/core/tests/conn_lost.rs`

**Interfaces:**
- Consumes:Task 1 的 `AppError::connection_lost`
- `Session` 加 `lost: AtomicBool`;`drop_if_dead` 判定已断时置 `lost` 并把这次的错误换成 `connection_lost`;`session()` 见 `lost` 直接返回 `connection_lost`,不再从池里取新连接(只有会话从未建立过时才取)
- `connect`:先移除并在后台断开旧会话与旧连接池,再放新的
- `disconnect`:同 Task 2,等会话锁最多 5 秒

- [ ] **Step 1: 写失败测试**(`#[ignore]`,需 `DATUM_TEST_MYSQL`):
  - `my_session_lost_after_kill`:另开连接 `KILL CONNECTION <会话线程号>` 后查询返回 `ConnectionLost`;再查仍是 `ConnectionLost`(以前这里会悄悄成功);`connect` 后成功
  - `my_sql_errors_stay_query`、`cancel_is_not_lost`(`SELECT SLEEP(5)` 中途 `KILL QUERY`)同 Task 2
  - `my_reconnect_drops_old_session`:`SET @x = 1` 后 `connect`,`SELECT @x` 为 NULL
- [ ] **Step 2: 运行确认失败**:临时 `mysql:8.4`(空密码,端口 23306),`DATUM_TEST_MYSQL=23306 cargo test -p datum-core --test conn_lost -- --include-ignored my_`。
- [ ] **Step 3: 实现。**
- [ ] **Step 4: 运行确认通过** + `cargo test -p datum-core`。
- [ ] **Step 5: 提交** `git commit -m "连接:MySQL 会话断线识别为已断开,重连清掉旧会话"`

### Task 4: Redis 主连接断线识别、命令超时、断开时移除

**Files:**
- Modify: `crates/core/src/rds/client.rs`、`crates/core/src/service.rs`(`disconnect` 的 Redis 分支)
- Modify: `crates/core/tests/conn_lost.rs`

**Interfaces:**
- `rds/client.rs` 内新增 `fn main_err(e: redis::RedisError) -> AppError`:`is_connection_dropped() || is_io_error()` → `connection_lost(e.to_string())`;`is_timeout()` → `Query`,文案 `core.err.redis_timeout`(「Redis 命令超过 60 秒没有响应」三份);其余同 `qerr`。主连接上的调用改用 `main_err`;`live.rs` / `lua.rs` / `analysis.rs` 的专用连接仍用 `qerr`
- 主连接的命令超时 60 秒;`exec`(命令控制台)不受这个超时限制(实现方式自选:控制台用不设超时的克隆,或只对应用命令套超时)
- `RedisPool::disconnect(&self, id: &str)`:移除 `conns` / `infos` / `live_params` 里的条目;`service::disconnect` 的 Redis 分支调用它

- [ ] **Step 1: 写失败测试**:单元测试 `main_err_classifies`(用 `redis::RedisError::from(std::io::Error::from(BrokenPipe))` → `ConnectionLost`;`(ErrorKind::ResponseError, "x")` → `Query`);`#[ignore]` 的 `redis_lost_after_client_kill`(`CLIENT KILL ID <主连接 id>` 后 `scan` 返回 `ConnectionLost`,`connect` 后恢复)与 `redis_disconnect_removes_connection`(`disconnect` 后 `scan` 返回 `not_connected` 的 `Connection`)。
- [ ] **Step 2: 运行确认失败**:临时 `redis:7-alpine`(端口 26379),`DATUM_TEST_REDIS=26379 cargo test -p datum-core --test conn_lost -- --include-ignored redis_` 与 `cargo test -p datum-core --lib main_err`。
- [ ] **Step 3: 实现。**
- [ ] **Step 4: 运行确认通过** + `cargo test -p datum-core`。
- [ ] **Step 5: 提交** `git commit -m "连接:Redis 主连接断线识别为已断开,命令超时 60 秒,断开时移除连接"`

### Task 5: 唤醒探测接口 `ping`

**Files:**
- Modify: `crates/core/src/service.rs`、`pg/client.rs`、`my/client.rs`、`rds/client.rs`
- Modify: `app/native/src/db.rs`、`app/lib/native.ts`
- Modify: `crates/core/tests/conn_lost.rs`

**Interfaces:**
- Produces(core):`pub enum PingResult { Ok, Busy }`(serde `camelCase` → `"ok"` / `"busy"`);`service::ping(state: &AppState, kind: &DbKind, id: &str) -> AppResult<PingResult>`
  - PG / MySQL:用户会话 `try_lock`,拿不到 → `Busy`;拿到后 PG `SELECT 1`、MySQL `ping()`,外面套 5 秒超时;超时或断线 → `connection_lost`
  - Redis:主连接 `PING`,5 秒超时;SQLite:`Ok`
- Produces(原生):`Db::ping(kind: String, id: String) -> Result<String, String>`(`"ok"` / `"busy"`)
- Produces(TS):`db.ping(kind: DbKind, id: string): Promise<"ok" | "busy">`

- [ ] **Step 1: 写失败测试**(`#[ignore]`):`ping_ok_and_lost`(PG / MySQL / Redis 各:健康时 `Ok`;踢掉会话后 `ConnectionLost`);`ping_skips_busy_session`(PG 用户会话上 `SELECT pg_sleep(3)` 执行中,`ping` 在 1 秒内返回 `Busy`)。
- [ ] **Step 2: 运行确认失败**(三个临时容器,同前)。
- [ ] **Step 3: 实现。**
- [ ] **Step 4: 运行确认通过**,`app/` 下 `nsh check`。
- [ ] **Step 5: 提交** `git commit -m "连接:唤醒探测接口 ping(会话忙时跳过)"`

### Task 6: 界面的连接状态、上报、重连、唤醒检查

**Files:**
- Modify: `app/store/conns.ts`
- Modify: `app/App.tsx`(启动唤醒检查)
- Modify: `app/locales/workspace.yml`
- Create: `app/workspace/connection.test.tsx`;`app/testing/run-tests.sh` 的 workspace 块加 `workspace-connection`(独立配置目录,两个 SQLite 连接,写法同 keymap)

**Interfaces:**
- Consumes:Task 1 `isConnectionLost` / `errorText`;Task 5 `db.ping`
- Produces(`store/conns.ts`):
  - `export type ConnState = "connecting" | "connected" | "lost"`;`conns.state(id: string): ConnState | undefined`(从未连接为 `undefined`);保留 `conns.isConnected(id)`(= `state === "connected"`)
  - `export function reportError(id: string, e: unknown): void` —— `isConnectionLost(e)` 时置 `lost`;由非 `lost` 变为 `lost` 时 `toast.error(t("workspace.conn_lost_toast", { name }))`,已是 `lost` 不再提示
  - `loadTables(id)`:已 `connected` 时只 `listObjects`(不 `connect`);否则 `connecting` → `connect` → `listObjects` → `connected`;任一步出错先 `reportError`(`listObjects` 返回断线时 → `lost`),其余照旧弹 `store.conn_load_failed`
  - `export async function reconnect(id: string): Promise<boolean>` —— `connecting` → `db.connect` → 清空并重取表清单 → `connected`;成功提示 `workspace.reconnected`(PG / MySQL 用 `workspace.reconnected_state_lost`),失败回到 `lost` 并 `toast.error(t("workspace.reconnect_failed", { name, error }))`
  - `export function startWakeChecks(): void` —— `effect` 读 `wakeCount()`,大于 0 的每次变化:对 `state === "connected"` 且非 SQLite 的连接并行 `db.ping`,抛错的交给 `reportError`;只在 `App.tsx` 启动时调用一次
- 文案(`workspace.*`):`status_connecting`「正在连接…」、`status_lost`「连接已断开」、`status_not_connected`「未连接」、`reconnect`「重新连接」、`conn_lost_toast`「连接 %{name} 已断开」、`reconnected`「已重新连接 %{name}」、`reconnected_state_lost`「已重新连接 %{name}:未提交的事务、会话变量、临时表已丢失」、`reconnect_failed`「重新连接 %{name} 失败:%{error}」

测试替身:`open("../App.tsx", { ...desktop, modules: { "datum/native": { "Db.listObjects": stub, "Db.connect": stub, "Db.ping": stub } } })`,替身按测试里的变量 `dead` 决定抛 `"\u0001lost\u0001Connection lost · broken pipe"` 还是转发正常结果(正常结果写死表名即可),并记录 `connect` 调用次数。

- [ ] **Step 1: 写失败测试**(`workspace/connection.test.tsx`):
  - `已连接时刷新不重新连接` —— 点开连接(`connect` 1 次)后按侧栏「刷新表」(`label:Connection Actions` → 刷新),`connect` 仍是 1 次
  - `表清单断线:标为已断开并提示一次` —— `dead = true` 后刷新两次:出现「Connection c-a lost」类提示文字恰好一次(按连接名),`id:status-conn` 内含「Connection lost」
  - `重新连接` —— 接上一条,`dead = false`,按 `id:status-reconnect` → `connect` 次数加 1,状态栏回到「Connected」,出现「Reconnected」提示
  - `唤醒后探测` —— 连接正常时 `dead = true`,`app.wake()` → 状态栏显示「Connection lost」;`Db.ping` 被调用一次
- [ ] **Step 2: 运行确认失败** `app/testing/run-tests.sh workspace`。
- [ ] **Step 3: 实现**(状态栏的显示放在 Task 7,这里先让 `status-conn` 读 `conns.state` 出文字即可,Task 7 再补样式与其他位置)。
- [ ] **Step 4: 运行确认通过** `app/testing/run-tests.sh workspace`,`nsh check`。
- [ ] **Step 5: 提交** `git commit -m "连接:界面记录每个连接的真实状态,断线提示、重新连接、唤醒后探测"`

### Task 7: 显示与主路径上报

**Files:**
- Modify: `app/workspace/StatusBar.tsx`、`app/workspace/TopBar.tsx`、`app/workspace/Sidebar.tsx`(`Rail`)
- Modify: `app/tab/model.ts`(执行、表浏览、编辑提交、Redis 命令的错误路径调用 `reportError(m.connId, e)`)
- Modify: `app/tab/Results.tsx`、`app/tab/TabView.tsx`(错误区「重新连接」按钮)
- Modify: `app/workspace/connection.test.tsx`

**Interfaces:**
- Consumes:Task 6 的 `conns.state`、`reportError`、`reconnect`
- 状态栏(当前连接):`connected` 绿点「Connected」(现状)、`connecting` 转圈「正在连接…」、`lost` 红点「连接已断开」+ `Btn small` 「重新连接」(testID `status-reconnect`)、`undefined` 灰点「未连接」
- 顶栏圆点:`connected` success、`lost` negative、其余 fg-faint
- 竖轨:`lost` 的连接图标右上角红点(testID `rail-lost:<connId>`),环境色圆点不变
- tab 错误区:`m.err()` 非空且该连接 `lost` 时,`ErrorText` 旁加「重新连接」(testID `query-reconnect`)

- [ ] **Step 1: 写失败测试**(追加到 `connection.test.tsx`):
  - `查询断线:tab 错误区与竖轨` —— 替身让 `Db.query` 在 `dead` 时抛断线错误;在查询 tab 执行 `SELECT 1` → `id:query-error` 文字不含 `\u0001`,`id:query-reconnect` 可见,`id:rail-lost:c-a` 可见;按 `id:query-reconnect` 后两者都消失
  - `SQL 写错不算断线` —— 替身抛普通字符串 `"查询失败 · syntax error"` → `id:query-reconnect` 不可见、状态栏仍「Connected」
  - `未连接时状态栏不显示已连接` —— 启动后未点开任何连接、只选中 → `id:status-conn` 含「Not connected」
- [ ] **Step 2: 运行确认失败。**
- [ ] **Step 3: 实现。**
- [ ] **Step 4: 运行确认通过** `app/testing/run-tests.sh workspace` 与 `app/testing/run-tests.sh tab`(原有 tab 测试不回归)。
- [ ] **Step 5: `nsh check`、`nsh build`(无 `^warn`)。**
- [ ] **Step 6: 提交** `git commit -m "连接:状态栏、顶栏、竖轨与 tab 错误区显示断线,可一键重新连接"`

### Task 8: 全量回归

- [ ] **Step 1:** 仓库根 `cargo test --workspace --locked` → 0 失败。
- [ ] **Step 2:** 起三个临时容器,`DATUM_TEST_PG=… DATUM_TEST_MYSQL=… DATUM_TEST_REDIS=… cargo test -p datum-core --test conn_lost --test transfer -- --include-ignored` → 全过;停掉容器。
- [ ] **Step 3:** `app/testing/run-tests.sh` → 退出码 0;`nsh check`、`nsh build` 无 `^warn`。
- [ ] **Step 4:** 记下无头测不了、要在真实应用里看的:真实睡眠唤醒、SSH 隧道断开后的表现、半开连接约 90 秒内报错。
