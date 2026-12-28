// 导入数据库:选择目标库,从 .sql 文件读入或直接粘贴 SQL,单事务执行
// (全成功提交,任一失败回滚并报告第几条)。对应 GPUI 版 dialogs/import.rs。
// 后台执行、轮询进度(第 n / 共 m 条),可取消(取消即整体回滚,按中性结果显示)。
// SQLite 连接多一个「CSV / JSON」页(ImportData.tsx),把数据文件导入成表。

import { cleanup, computed, effect, signal, Text, View, type Signal } from "nsh";
import { Editor, Progress } from "nsh/base";
import { t } from "nsh/i18n";
import { db, dialogsNative, errorText, sql, store } from "../lib/native";
import { supportsSql, type RiskFinding, type SqlImportProgress } from "../lib/types";
import { askNotifyPermission } from "../lib/notify";
import { conns, refreshTables } from "../store/conns";
import { notifyTaskDone } from "../store/taskDone";
import { recordWrite } from "../store/journal";
import { hideInDemo } from "../store/privacy";
import type { AlterState, ImpactState, RiskGate } from "../tab/model";
import { RiskGateDialog } from "../tab/RiskDialog";
import { Btn, DbIcon, EnvBadge, color, SectionLabel } from "../ui/kit";
import { editorText } from "../ui/editor";
import { FS } from "../ui/text";
import { confirmDiscard, DialogFrame, Dropdown, Segmented } from "./controls";
import { ErrorText } from "../ui/error";
import { ImportDataView } from "./ImportData";
import type { ImportMode } from "./state";

interface Report {
  ok: boolean;
  text: string;
  /** 用户主动取消:中性样式,不当成错误 */
  neutral?: boolean;
}

/** 轮询导入进度的间隔。 */
const POLL_MS = 200;

/** prod 导入审查框里最多列出的命中条数(高危优先);整份转储逐条列出会卡住界面。 */
const MAX_REVIEW = 30;

export function ImportDialog(props: { connId: string; mode: ImportMode; open: boolean; onClose: () => void }) {
  const running = signal(false);
  const mode = signal<ImportMode>(props.mode);
  /** 粘贴 / 改过的 SQL 还没导入:关闭、切到「CSV / JSON」页(会丢掉这一页)前先确认 */
  const unsaved = signal(false);
  const dirty = () => unsaved() && !running();
  // 导入 CSV / JSON 只对 SQLite 开放:从 SQLite 连接打开时才有切换
  const sqlite = conns.get(props.connId)?.kind === "sqlite";
  return (
    <DialogFrame
      open={props.open}
      onClose={() => {
        if (!running()) props.onClose();
      }}
      title={mode() === "data" ? t("import_data.title") : t("import.title")}
      width={mode() === "data" ? 860 : 640}
      closeOnBackdrop={false}
      dirty={dirty()}
      testID="import"
    >
      <If when={sqlite}>
        <View style={{ width: 300 }}>
          <Segmented
            testID="import-mode"
            options={[
              { value: "sql", label: t("import_data.mode_sql") },
              { value: "data", label: t("import_data.mode_data") },
            ]}
            value={mode()}
            onChange={(m) => {
              if (running() || m === mode()) return;
              if (!dirty()) mode.set(m);
              else void confirmDiscard().then((ok) => ok && mode.set(m));
            }}
          />
        </View>
      </If>
      <If when={mode() === "data"} else={<ImportView connId={props.connId} running={running} onUnsaved={(v) => unsaved.set(v)} onClose={props.onClose} />}>
        <ImportDataView connId={props.connId} running={running} onClose={props.onClose} />
      </If>
    </DialogFrame>
  );
}

function ImportView(props: { connId: string; running: Signal<boolean>; onUnsaved: (unsaved: boolean) => void; onClose: () => void }) {
  // 只接受关系库
  const initial = conns.get(props.connId);
  const connId = signal<string | null>(initial && supportsSql(initial.kind) ? initial.id : null);
  const text = signal("");
  const fileName = signal<string | null>(null);
  const report = signal<Report | null>(null);
  /** 已经不怕丢的文本:从文件读入的原文、成功导入的那份 */
  const kept = signal("");
  effect(() => props.onUnsaved(text().trim() !== "" && text() !== kept()));
  cleanup(() => props.onUnsaved(false));
  /** prod 目标:执行前的风险审查(与编辑器同一套 analyze(sql, strict)) */
  const gate = signal<RiskGate | null>(null);
  // 编辑器不受控:用户输入只回报到 text;选文件载入的内容经 setValue 推回(见 ui/editor)
  const sqlText = editorText(
    () => text(),
    (v) => {
      text.set(v);
      settle(v);
      report.set(null);
    },
  );
  /** 进行中的导入进度(轮询 importSqlProgress) */
  const progress = signal<SqlImportProgress | null>(null);
  /** 已点取消、等待下一条语句前生效 */
  const cancelling = signal(false);
  /** 进行中导入的目标连接 id(取消用) */
  let runningId: string | null = null;
  let timer: ReturnType<typeof setInterval> | undefined;
  let alive = true;
  // 卸载时不停轮询:进行中的导入继续轮询到结束,写操作记录与系统通知不因界面卸载而丢失
  cleanup(() => (alive = false));

  const running = () => props.running();
  /** 正在后台审查脚本(目标是 prod) */
  const reviewing = signal(false);
  const choices = () => conns.list().filter((c) => supportsSql(c.kind));
  const current = () => choices().find((c) => c.id === connId());
  const split = (src: string) => {
    try {
      return sql.statements(src, current()?.kind ?? "pg");
    } catch {
      return [];
    }
  };
  // 切分整份文本(最大 20 MB)很重:文本停下 300ms 后才切一次并缓存,
  // 而不是每次界面刷新、每敲一个字都重切。选文件载入时立即切。
  const settled = signal("");
  let settleTimer: ReturnType<typeof setTimeout> | undefined;
  const settle = (v: string, now = false) => {
    if (settleTimer !== undefined) clearTimeout(settleTimer);
    settleTimer = undefined;
    if (now) settled.set(v);
    else settleTimer = setTimeout(() => settled.set(v), 300);
  };
  cleanup(() => settleTimer !== undefined && clearTimeout(settleTimer));
  const statements = computed(() => split(settled()));
  const count = () => statements().length;

  async function pickFile() {
    // 文件内容会整个替换掉编辑器里的:有没导入的输入先问
    if (text().trim() !== "" && text() !== kept() && !(await confirmDiscard())) return;
    let path: string | null;
    try {
      path = await dialogsNative.pickFile(t("import.choose_file"), "SQL", ["sql"]);
    } catch (e) {
      report.set({ ok: false, text: errorText(e) });
      return;
    }
    if (!path || !alive) return;
    try {
      const content = store.readSqlFile(path);
      kept.set(content);
      text.set(content);
      settle(content, true);
      fileName.set(path.split(/[\\/]/).pop() ?? path);
      report.set(null);
    } catch (e) {
      report.set({ ok: false, text: errorText(e) });
    }
  }

  /** 开始导入:目标是 prod 连接时先过风险审查(与编辑器同一套),确认后才执行。 */
  async function run() {
    const conn = current();
    const src = text();
    // 用最新的文本(停顿还没到 300ms 时缓存可能是旧的)
    const stmts = settled() === src ? statements() : split(src);
    if (!conn || stmts.length === 0 || running() || reviewing()) return;
    // prod 从严:带 WHERE 的 UPDATE / DELETE 与其他写语句也列出
    let all: RiskFinding[] = [];
    if (conn.env === "prod") {
      reviewing.set(true);
      try {
        all = await sql.reviewScript(src, conn.kind);
      } catch (e) {
        // 审查不了就不执行
        if (alive) report.set({ ok: false, text: errorText(e) });
        return;
      } finally {
        reviewing.set(false);
      }
      // 审查期间改了文本、换了目标或关了弹窗:结果对不上,不执行
      if (!alive || running() || text() !== src || current()?.id !== conn.id || current()?.env !== conn.env) return;
    }
    if (all.length === 0) {
      void execute(conn.id, stmts);
      return;
    }
    const findings = [...all.filter((f) => f.level === "danger"), ...all.filter((f) => f.level !== "danger")].slice(0, MAX_REVIEW);
    const hidden = all.length - findings.length;
    const database = conn.kind === "sqlite" ? hideInDemo(conn.filePath ?? "") : conn.database;
    gate.set({
      findings,
      targetLabel: conn.name,
      database: database ? database : null,
      relational: true,
      // 脚本里前面的语句会改变后面语句的影响范围,不做预估
      impacts: signal<ImpactState[]>(findings.map(() => ({ state: "none" as const }))),
      alters: signal<AlterState[]>(findings.map(() => ({ state: "none" as const }))),
      noImpact: true,
      note: hidden > 0 ? t("import.prod_note_more", { count: stmts.length, hidden }) : t("import.prod_note", { count: stmts.length }),
      onConfirm: () => void execute(conn.id, stmts),
    });
  }

  async function execute(id: string, stmts: string[]) {
    const conn = choices().find((c) => c.id === id);
    if (!conn || running()) return;
    const src = text();
    props.running.set(true);
    report.set(null);
    // 写操作留痕:整段脚本记一条(超长的由写日志截断并标记);只读脚本不记
    const sqlText = stmts.join(";\n");
    const write = !sql.isReadOnly(sqlText);
    const started = Date.now();
    void askNotifyPermission();
    // 结束提示:对话框自己显示结果,只在窗口不在前台时发系统通知(只写连接名与条数)
    const done = (ok: boolean, count: number) =>
      notifyTaskDone({
        kind: "import",
        title: t(ok ? "import.notify_done" : "import.notify_failed"),
        body: t("import.notify_body", { conn: conn.name, n: count }),
        level: ok ? "success" : "error",
        toastInApp: false,
      });
    const fail = (error: string) => {
      if (write) recordWrite({ connId: conn.id, source: "import", sql: sqlText, ok: false, error, elapsedMs: Date.now() - started });
      done(false, stmts.length);
      if (alive) report.set({ ok: false, text: t("import.failed", { error }) });
    };
    const finish = (p: SqlImportProgress) => {
      if (timer) clearInterval(timer);
      timer = undefined;
      runningId = null;
      props.running.set(false);
      cancelling.set(false);
      progress.set(null);
      if (p.cancelled) {
        // 用户主动取消:整个事务已回滚;留痕但不发通知,结果按中性样式显示
        if (write) recordWrite({ connId: conn.id, source: "import", sql: sqlText, ok: false, error: t("import.cancelled"), elapsedMs: Date.now() - started });
        if (alive) report.set({ ok: false, neutral: true, text: t("import.cancelled") });
        return;
      }
      if (p.error !== null) {
        fail(p.error);
        return;
      }
      const n = p.count ?? stmts.length;
      if (write) recordWrite({ connId: conn.id, source: "import", sql: sqlText, ok: true, elapsedMs: Date.now() - started });
      done(true, n);
      if (!alive) return;
      kept.set(src);
      report.set({ ok: true, text: t("import.done", { count: n }) });
      // 结构可能已变:刷新侧栏表列表
      void refreshTables(conn.id);
    };
    try {
      // 只在从未连接时建立连接:再 connect 会换掉用户会话(编辑器里没提交的事务就没了);已断开的要用户自己重新连接
      if (conns.state(conn.id) === undefined) await db.connect(conn.kind, conn.id);
      await db.importSqlStart(conn.kind, conn.id, stmts);
    } catch (e) {
      fail(errorText(e));
      props.running.set(false);
      return;
    }
    runningId = conn.id;
    progress.set({ doneStatements: 0, total: stmts.length, done: false, cancelled: false, error: null, count: null });
    const poll = () => {
      const p = db.importSqlProgress(conn.id);
      if (!p) return;
      if (p.done) finish(p);
      else if (alive) progress.set(p);
    };
    timer = setInterval(poll, POLL_MS);
    poll();
  }

  function cancel() {
    if (!runningId || cancelling()) return;
    cancelling.set(true);
    db.importSqlCancel(runningId);
  }

  const label = (s: string) => <SectionLabel>{s}</SectionLabel>;

  return (
    <View class="gap-3.5">
      <View class="gap-1.5">
        {label(t("import.target"))}
        <View class="flex-row items-center gap-2">
          <Dropdown
            testID="import-target"
            items={choices().map((c) => ({ value: c.id, title: c.name, leading: () => <DbIcon kind={c.kind} size={14} /> }))}
            value={connId()}
            label={current()?.name ?? ""}
            placeholder={t("import.choose_db")}
            accessibilityLabel={t("import.target")}
            disabled={running()}
            leading={current() ? <DbIcon kind={current()!.kind} size={16} /> : undefined}
            onChange={(id) => {
              connId.set(id);
              report.set(null);
            }}
            class="min-w-0 flex-1"
          />
          <If when={current()}>{(c) => <EnvBadge env={c().env} />}</If>
        </View>
      </View>
      <View class="gap-1.5">
        <View class="flex-row items-center justify-between">
          {label(t("import.sql_content"))}
          <Btn
            testID="import-file"
            small
            variant="outline"
            icon="file-up"
            label={t("import.choose_file")}
            disabled={running()}
            onPress={() => void pickFile()}
          />
        </View>
        <View class="overflow-hidden rounded-(--radius-lg) border border-border bg-editor" style={{ height: 220 }}>
          <Editor
            testID="import-sql"
            class="flex-1"
            ref={sqlText.ref}
            defaultValue={sqlText.defaultValue}
            onChange={sqlText.onChange}
            readOnly={running()}
            language="sql"
            placeholder={t("import.placeholder")}
            scrollBeyondLastLine={false}
            softWrap
          />
        </View>
        <Text testID="import-summary" class={`${FS.xs} text-fg-faint`}>
          {(fileName() ? t("import.loaded", { file: fileName()! }) : "") +
            (count() > 0 ? t("import.statements_n", { count: count() }) : t("import.no_statements"))}
        </Text>
      </View>
      <If when={running() ? progress() : null}>
        {(p) => (
          <Progress
            testID="import-progress"
            value={p().total > 0 ? Math.min(100, Math.round((p().doneStatements / p().total) * 100)) : 0}
            accessibilityLabel={t("import.title")}
            class="gap-1.5"
            trackClass="h-1.5 overflow-hidden rounded-full bg-raised"
            indicatorClass="h-full rounded-full bg-primary"
          >
            <Text class={`${FS.xs} text-muted-foreground`}>
              {t("import.progress", { n: p().doneStatements.toLocaleString(), total: p().total.toLocaleString() })}
            </Text>
          </Progress>
        )}
      </If>
      <If when={report()}>
        {(r) => (
          <View
            class="rounded-(--radius-lg) px-3 py-2.5"
            style={{ backgroundColor: color(r().neutral ? "raised" : r().ok ? "selection" : "deleted") }}
          >
            <If when={r().ok || r().neutral} else={<ErrorText testID="import-report" text={r().text} />}>
              <Text
                testID="import-report"
                class={`${FS.sm}`}
                classList={{ "text-foreground": !r().neutral, "text-muted-foreground": !!r().neutral }}
              >
                {r().text}
              </Text>
            </If>
          </View>
        )}
      </If>
      <View class="flex-row justify-end gap-2.5">
        <If
          when={running()}
          else={<Btn testID="import-close" variant="outline" label={t("import.close")} onPress={props.onClose} />}
        >
          <Btn
            testID="import-cancel"
            variant="outline"
            label={t("import.cancel")}
            disabled={cancelling() || !progress()}
            onPress={cancel}
          />
        </If>
        <Btn
          testID="import-run"
          variant="primary"
          loading={running() || reviewing()}
          label={running() ? t("import.importing") : t("import.start")}
          disabled={!current() || (settled() === text() ? count() === 0 : !text().trim())}
          onPress={() => void run()}
        />
      </View>
      <RiskGateDialog
        gate={gate()}
        onCancel={() => gate.set(null)}
        onConfirm={() => {
          const g = gate();
          gate.set(null);
          g?.onConfirm();
        }}
      />
    </View>
  );
}
