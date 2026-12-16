# 新版本应用内提示 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 发现新版本时在状态栏给出可点开的提示,支持跳过某个版本、手动检查更新,更新说明按界面语言显示。

**Architecture:** 状态集中在 `app/store/update.ts`(已有的 `UpdateStatus` + 新增的「跳过的版本」与「面板是否打开」),界面只读派生值:状态栏标签与弹出面板是新组件 `app/workspace/UpdatePill.tsx`,设置 › 关于与应用菜单复用同一组 store 函数。发布侧在 `release.yml` 里把 tag 说明按语言拆开喂给 `nsh update-manifest`。

**Tech Stack:** nsh 0.9 TSX(`nsh`、`nsh/base` 的 `Popover`、`TextView`,`nsh/updater`)、Rust(`app/native/src/prefs.rs`)、bash(`script/`)、GitHub Actions。

**Spec:** `docs/superpowers/specs/2026-12-16-update-prompt-design.md`

## Global Constraints

- 新版本**不发系统通知**;不做 beta 频道;不改下载、签名、安装机制。
- 跳过只屏蔽一个版本:`skippedUpdate` 与发现的 `version` 字符串相等才屏蔽。
- 手动检查**无视跳过**。
- 面板没有「稍后」按钮;点面板外关闭即稍后,标签保留。
- 文案 en / zh-CN / zh-TW 三份都补(nsh 0.9 按 locales 生成翻译 key 类型,缺一份 `nsh check` 报错)。
- 每个任务结束:`app/` 下 `nsh check` 通过,`nsh build` 输出无 `^warn` 行。
- 测试一律无头(`app/testing/run-tests.sh`),不跑 `native`、不开真实窗口。
- 提交信息中文,不加任何 Claude 署名;作者邮箱 `wen.sprint@gmail.com`。

## Review Focus

1. 更新说明为空(`notes` 为 `null` 或空串)→ 面板不显示说明区与「完整说明」之外的空块,按钮照常。→ Task 2 测试 `面板:没有更新说明`。
2. 跳过 0.2.9 后后台又发现 0.2.10 → 标签与红点重新出现。→ Task 2 测试 `跳过只屏蔽这一个版本`。
3. 下载中再点「检查更新」或菜单 → 什么都不发生,不重置进度。→ Task 3 测试 `下载中手动检查不打断`。
4. 下载失败 → 标签变红「更新失败 · 重试」,点它重新检查并恢复为可更新。→ Task 2 测试 `失败后重试`。
5. tag 说明不是「英文段 + 中文段」两段(比如只写了一段)→ 拆分脚本报错退出,发版在生成清单前失败,而不是发出半边说明。→ Task 5 测试 `单段说明报错`。

---

### Task 1: 跳过版本的持久化与 store 接口

**Files:**
- Modify: `app/lib/types.ts`(`Prefs`)
- Modify: `app/native/src/prefs.rs`(`PrefsData`)
- Modify: `app/store/update.ts`
- Modify: `app/store/prefs.ts`(导出当前语言标签)
- Test: `app/native/src/prefs.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Produces(`app/lib/types.ts`):`Prefs.skippedUpdate?: string | null`
- Produces(`app/store/prefs.ts`):`export function localeTag(): string` —— `localeOf(prefs().language) ?? systemLocaleTag()`
- Produces(`app/store/update.ts`):
  - `export function promptVersion(): string | null` —— `available` / `downloading` / `installing` / 由安装引起的 `failed` 时返回对应版本,但 `available` 且 `version === skippedUpdate` 时返回 `null`
  - `export function skippedVersion(): string | null`
  - `export function skipVersion(version: string): void` —— 写 prefs,并关闭面板
  - `export function unskipVersion(): void`
  - `export const updatePanel: { open(): boolean; set(v: boolean): void }`
  - `export async function checkUpdatesManually(): Promise<"available" | "upToDate" | "failed" | "busy">` —— 忙时返回 `"busy"` 不改状态;有新版本时 `updatePanel.set(true)`(无视跳过)
  - 现有 `checkUpdates()` 改名为内部实现,`checkSilently()` 与 `checkUpdatesManually()` 都调用 `checkForUpdate({ locale: localeTag() })`
  - `hasUpdate()` 改为 `promptVersion() !== null`(顶栏红点因此对跳过的版本不亮)
  - `UpdateStatus` 的 `failed` 增加 `version?: string`:安装流程里失败时带上版本,检查失败不带

- [ ] **Step 1: 写 Rust 失败测试** `prefs_skipped_update_round_trips_and_defaults`:旧的 `ui_prefs.json`(没有 `skippedUpdate` 字段)读出 `None`;写入 `Some("0.2.9")` 再读回相等;JSON 键名是 `skippedUpdate`。
- [ ] **Step 2: 运行确认失败** `cd app/native && cargo test --lib prefs_skipped_update` → 编译失败(字段不存在)。
- [ ] **Step 3: 在 `PrefsData` 加 `skipped_update: Option<String>`**,`#[serde(default, rename = "skippedUpdate")]`,`Default` 为 `None`;TS `Prefs` 加同名可选字段。
- [ ] **Step 4: 运行确认通过** `cargo test --lib prefs_skipped_update` → PASS。
- [ ] **Step 5: 按 Interfaces 实现 `store/update.ts` 与 `localeTag()`**;`skipVersion` / `unskipVersion` 走 `updatePrefs({ skippedUpdate })`。
- [ ] **Step 6: `cd app && nsh check`** → 无错误。
- [ ] **Step 7: 提交** `git commit -m "更新:跳过的版本存进偏好,检查更新带界面语言"`

### Task 2: 状态栏标签与弹出面板

**Files:**
- Create: `app/workspace/UpdatePill.tsx`
- Modify: `app/workspace/StatusBar.tsx`(版本号文字左侧挂 `<UpdatePill />`)
- Modify: `app/locales/workspace.yml`
- Create: `app/workspace/update.test.tsx`
- Modify: `app/testing/run-tests.sh`(workspace 块里加 `workspace-update`,独立配置目录,同 keymap 的写法)

**Interfaces:**
- Consumes:Task 1 的 `promptVersion`、`updatePanel`、`skipVersion`、`updates.status()`、`installUpdate()`、`checkUpdatesManually()`
- Produces:`export function UpdatePill(): JSX.Element`;testID:`update-pill`、`update-panel`、`update-notes`、`update-install`、`update-skip`、`update-full-notes`
- 文案 key(`workspace.*`):`update_pill`(「新版本 %{version}」)、`update_downloading`(「下载 %{version}」)、`update_installing`(「正在安装,即将重启…」)、`update_failed_pill`(「更新失败 · 重试」)、`update_title`(「Datum %{version} 可用」)、`update_current`(「当前版本 %{version}」)、`update_install`(「立即更新」)、`update_download_page`(「前往下载」)、`update_skip`(「跳过此版本」)、`update_full_notes`(「完整说明」)

测试替身(每个测试 `open("../App.tsx", { ...desktop, clock: {}, modules: { "nsh/updater": STUB } })`,`app.clock.pause()` 后 `runFor(10_000)` 触发首次后台检查):
`shellInfo` 值 `{ version: "0.2.8" }`;`checkForUpdate` 函数,返回测试里可改的变量 `next`;`downloadUpdate` / `installAndRestart` 函数,记录调用。

- [ ] **Step 1: 写失败测试**(`workspace/update.test.tsx`):
  - `后台发现新版本:状态栏出现标签` —— `next = { version: "0.2.9", notes: "- 冻结列", url: "https://x/dl", canInstall: true, shell: false }`;`runFor(10_000)` 后 `app.shows("id:update-pill")` 为真,文字含 `0.2.9`
  - `点开面板:标题、说明、按钮` —— 按 `id:update-pill` 后 `id:update-panel` 可见,含「Datum 0.2.9」、「当前版本 0.2.8」,`id:update-notes` 含「冻结列」
  - `面板:没有更新说明` —— `notes: null` 时 `app.shows("id:update-notes")` 为假,`id:update-install` 可见
  - `canInstall 为假时主按钮前往下载` —— 按 `id:update-install` 后 `app.openedUrls()` 含 `"https://x/dl"`,`downloadUpdate` 未被调用
  - `完整说明打开 Release 页` —— 按 `id:update-full-notes` 后 `openedUrls()` 含 `"https://github.com/wenlingang/datum/releases/tag/v0.2.9"`
  - `跳过此版本` —— 按 `id:update-skip` 后面板关闭、`id:update-pill` 不可见;重开应用(同配置目录)后台检查仍返回 0.2.9 → 依旧不可见
  - `跳过只屏蔽这一个版本` —— 接上一条,`next.version = "0.2.10"`,再推进 4 小时(`runFor(4 * 3600_000)`)→ 标签出现且含 `0.2.10`
  - `点面板外关闭即稍后` —— 打开面板后按 Escape(或按编辑区),面板关闭,`id:update-pill` 仍可见
  - `失败后重试` —— `downloadUpdate` 抛错 → 标签文字含「重试」;改为成功后按标签 → 重新检查,标签回到「新版本 0.2.9」
- [ ] **Step 2: 运行确认失败** `app/testing/run-tests.sh workspace` → `workspace-update` 失败(`update-pill` 不存在)。
- [ ] **Step 3: 实现 `UpdatePill`**:`Popover` 锚在标签上;说明用 `TextView markdown`,`max-h` 约 5 行并加底部渐隐;失败态按标签调用 `checkUpdatesManually()`;补三份文案。
- [ ] **Step 4: 运行确认通过** `app/testing/run-tests.sh workspace` → 全部通过。
- [ ] **Step 5: `nsh check` 与 `nsh build`(无 `^warn`)。**
- [ ] **Step 6: 提交** `git commit -m "状态栏新版本提示与更新面板"`

### Task 3: 设置 › 关于的跳过状态、应用菜单「检查更新…」、手动检查的结果提示

**Files:**
- Modify: `app/dialogs/Settings.tsx`(`AboutSection`)
- Modify: `app/workspace/commands.ts`(`applicationMenu` 的 Datum 子菜单)
- Modify: `app/locales/settings.yml`、`app/locales/workspace.yml`(菜单文案若在 `menu.*` 则放对应文件)
- Modify: `app/workspace/update.test.tsx`

**Interfaces:**
- Consumes:Task 1 的 `skippedVersion`、`unskipVersion`、`checkUpdatesManually`、`updates.supported()`;`store/toast` 的 `toast.success / error`
- Produces:设置 testID `update-skipped`、`update-unskip`;菜单项 `{ label: t("menu.check_updates"), enabled: updates.supported(), onSelect: checkFromMenu }`,位于「设置」之后、分隔线之前
- `checkFromMenu` 与设置里的「检查更新」按钮共用:结果 `"upToDate"` → `toast.success(t("settings.up_to_date_version", { version }))`;`"failed"` → `toast.error(t("settings.update_failed", { error }))`(现有 toast 不支持按钮,重试即再点一次检查);`"available"` → 面板已由 store 打开;`"busy"` → 无动作
- 文案:`menu.check_updates`(「检查更新…」)、`settings.skipped_badge`(「已跳过」)、`settings.unskip`(「取消跳过」)、`settings.up_to_date_version`(「已是最新版本 %{version}」)

- [ ] **Step 1: 写失败测试**:
  - `设置里能取消跳过` —— 跳过 0.2.9 后打开设置 › 关于,`id:update-skipped` 可见;按 `id:update-unskip` → 状态栏 `id:update-pill` 重新出现
  - `手动检查无视跳过` —— 跳过 0.2.9 后在设置里按 `id:check-update` → `id:update-panel` 打开且含 0.2.9
  - `已是最新给出提示` —— `next = null`,按 `id:check-update` → 出现含「已是最新版本 0.2.8」的提示
  - `下载中手动检查不打断` —— `downloadUpdate` 返回一个测试控制的未决 promise;下载中按 `id:check-update`,`checkForUpdate` 调用次数不变,标签仍是下载态
- [ ] **Step 2: 运行确认失败** `app/testing/run-tests.sh workspace`。
- [ ] **Step 3: 实现** `AboutSection` 的已跳过行与按钮、菜单项、`checkFromMenu`;补三份文案。
- [ ] **Step 4: 运行确认通过** `app/testing/run-tests.sh workspace` 与 `app/testing/run-tests.sh dialogs`(设置对话框原有测试不回归)。
- [ ] **Step 5: `nsh check`、`nsh build`。**
- [ ] **Step 6: 提交** `git commit -m "设置里可取消跳过版本,菜单加检查更新"`

### Task 4: 安装前确认

界面层不跟踪服务端事务(`tab/model.ts` 只有暂存编辑 `hasStaged(m)` 与执行中 `m.running()`),所以按这两种情况判断。设计文档里「未提交的事务」随本任务改成「暂存的编辑或正在执行的查询」。

**Files:**
- Modify: `app/store/update.ts`(`installUpdate` 之前的判断)
- Create 或 Modify:确认框放在 `app/workspace/UpdatePill.tsx` 内,用 `dialogs/controls.tsx` 的 `ConfirmFrame`
- Modify: `app/locales/workspace.yml`
- Modify: `app/workspace/update.test.tsx`
- Modify: `docs/superpowers/specs/2026-12-16-update-prompt-design.md`(第 2 节那一行)

**Interfaces:**
- Produces:`export function pendingWork(): { staged: number; running: number }` —— 遍历 `workspace.tabs()`,`modelOf(tab)` 存在时累加 `hasStaged(m) ? 1 : 0` 与 `m.running() ? 1 : 0`
- 面板「立即更新」:`pendingWork()` 全为 0 直接 `installUpdate()`;否则打开 `ConfirmFrame`(testID `update-confirm`,确认按钮 `update-confirm-ok`),文案 `workspace.update_confirm_body`(「有 %{staged} 个标签页存在未保存的编辑、%{running} 个查询正在执行,更新会重启应用并丢弃它们。」)

- [ ] **Step 1: 写失败测试** `有暂存编辑时先确认` —— 用 `fixtures/Seeded.tsx` 打开带表的标签、改一个单元格(参照 `tab/tab.test.tsx` 里暂存编辑的写法),再按 `id:update-install` → `id:update-confirm` 可见且 `downloadUpdate` 未调用;按 `id:update-confirm-ok` 后 `downloadUpdate` 被调用。另一条 `没有待处理工作直接更新`:按 `id:update-install` 立即调用 `downloadUpdate`。
- [ ] **Step 2: 运行确认失败** `app/testing/run-tests.sh workspace`。
- [ ] **Step 3: 实现 `pendingWork()` 与确认框**;改设计文档那一行;补三份文案。
- [ ] **Step 4: 运行确认通过** `app/testing/run-tests.sh workspace`。
- [ ] **Step 5: `nsh check`、`nsh build`。**
- [ ] **Step 6: 提交** `git commit -m "更新前有未保存的编辑或执行中的查询时先确认"`

### Task 5: 发布说明按语言拆分

**Files:**
- Create: `script/split-notes.sh`
- Create: `script/split-notes.test.sh`(含 v0.2.7 的 tag 说明作为夹具,用 heredoc)
- Modify: `.github/workflows/release.yml`(生成清单那一步)
- Modify: `.github/workflows/ci.yml`(test job 里跑 `script/split-notes.test.sh`)

**Interfaces:**
- `script/split-notes.sh <说明文件> <输出目录>`:按整行等于 `Datum <版本>` 的标题切段,恰好两段时写 `<输出目录>/en.md`(第一段)与 `<输出目录>/zh.md`(第二段),都去掉标题行与首尾空行;段数不是 2 时向 stderr 输出原因并以 1 退出
- `release.yml`:`script/split-notes.sh "$RUNNER_TEMP/notes.md" "$RUNNER_TEMP/notes"` 后,`nsh update-manifest ... --notes "$RUNNER_TEMP/notes/en.md" --notes zh="$RUNNER_TEMP/notes/zh.md"`(用基础语言 `zh`:nsh 对 `zh-TW` 只回退到 `zh`,写成 `zh-CN` 繁体会拿到英文);`gh release create` 仍用完整的 `notes.md`

- [ ] **Step 1: 写失败测试**(`script/split-notes.test.sh`,`set -euo pipefail`):
  - `两段说明拆成 en 与 zh` —— 喂 v0.2.7 的 tag 说明,`en.md` 首行以 `- Results grid: drag to select` 开头、不含 `Datum 0.2.7`;`zh.md` 首行以 `- 结果表格` 开头
  - `单段说明报错` —— 只有英文段时退出码为 1,stderr 非空,不生成文件
- [ ] **Step 2: 运行确认失败** `bash script/split-notes.test.sh` → 失败(脚本不存在)。
- [ ] **Step 3: 实现 `script/split-notes.sh`**(bash 3.2 可用,macOS runner 的默认 bash;不用关联数组)。
- [ ] **Step 4: 运行确认通过** `bash script/split-notes.test.sh` → 两条都过。
- [ ] **Step 5: 改 `release.yml` 与 `ci.yml`**;`python3 -c 'import yaml,glob;[yaml.safe_load(open(f)) for f in glob.glob(".github/**/*.yml",recursive=True)]'` 通过。
- [ ] **Step 6: 提交** `git commit -m "发布:更新说明按语言拆分写进更新清单"`

### Task 6: 全量回归

- [ ] **Step 1:** 仓库根 `cargo test --workspace --locked` → 0 失败。
- [ ] **Step 2:** `app/testing/run-tests.sh` → 退出码 0。
- [ ] **Step 3:** `app/` 下 `nsh check`、`nsh build`(无 `^warn`)。
- [ ] **Step 4:** 记下无法无头验证的项,发 0.2.9 时实际验证:真实下载与重启、macOS 菜单项位置、繁体界面显示中文说明。
