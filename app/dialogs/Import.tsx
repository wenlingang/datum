// 导入数据库:选择目标库,从 .sql 文件读入或直接粘贴 SQL,单事务执行
// (全成功提交,任一失败回滚并报告第几条)。对应 GPUI 版 dialogs/import.rs。
// SQLite 连接多一个「CSV / JSON」页(ImportData.tsx),把数据文件导入成表。

import { cleanup, computed, signal, Text, View, type Signal } from "nsh";
import { Editor } from "nsh/base";
import { t } from "nsh/i18n";
import { db, dialogsNative, errorText, sql, store } from "../lib/native";
import { type RiskFinding, supportsSql } from "../lib/types";
import { askNotifyPermission } from "../lib/notify";
import { conns, refreshTables } from "../store/conns";
import { notifyTaskDone } from "../store/taskDone";
import { recordWrite } from "../store/journal";
import { Btn, DbIcon, EnvBadge, Icon, color, SectionLabel } from "../ui/kit";
import { editorText } from "../ui/editor";
import { FS } from "../ui/text";
import { DialogFrame, Dropdown, Segmented } from "./controls";
import { ErrorText } from "../ui/error";
import { ImportDataView } from "./ImportData";
import type { ImportMode } from "./state";

interface Report {
  ok: boolean;
  text: string;
}

export function ImportDialog(props: { connId: string; mode: ImportMode; open: boolean; onClose: () => void }) {
  const running = signal(false);
  const mode = signal<ImportMode>(props.mode);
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
              if (!running()) mode.set(m);
            }}
          />
        </View>
      </If>
      <If when={mode() === "data"} else={<ImportView connId={props.connId} running={running} onClose={props.onClose} />}>
        <ImportDataView connId={props.connId} running={running} onClose={props.onClose} />
      </If>
    </DialogFrame>
  );
}

function ImportView(props: { connId: string; running: Signal<boolean>; onClose: () => void }) {
  // 只接受关系库
  const initial = conns.get(props.connId);
  const connId = signal<string | null>(initial && supportsSql(initial.kind) ? initial.id : null);
  const text = signal("");
  const fileName = signal<string | null>(null);
  const report = signal<Report | null>(null);
  /** 目标是 prod 且脚本会写数据:第一次点「开始导入」先列出要确认的内容,再点一次才执行 */
  const prodGate = signal<{ writes: number; danger: RiskFinding[] } | null>(null);
  // 编辑器不受控:用户输入只回报到 text;选文件载入的内容经 setValue 推回(见 ui/editor)
  const sqlText = editorText(
    () => text(),
    (v) => {
      text.set(v);
      settle(v);
      report.set(null);
      prodGate.set(null);
    },
  );
  let alive = true;
  cleanup(() => (alive = false));

  const running = () => props.running();
  const choices = () => conns.list().filter((c) => supportsSql(c.kind));
  const current = () => choices().find((c) => c.id === connId());
  const split = (src: string) => {
    try {
      return sql.statements(src);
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
      text.set(content);
      settle(content, true);
      prodGate.set(null);
      fileName.set(path.split(/[\\/]/).pop() ?? path);
      report.set(null);
    } catch (e) {
      report.set({ ok: false, text: errorText(e) });
    }
  }

  async function run() {
    const conn = current();
    // 用最新的文本(停顿还没到 300ms 时缓存可能是旧的)
    const stmts = settled() === text() ? statements() : split(text());
    if (!conn || stmts.length === 0 || running()) return;
    // 写操作留痕:整段脚本记一条(超长的由写日志截断并标记);只读脚本不记
    const write = !sql.isReadOnly(stmts.join(";\n"));
    // prod:和编辑器一样从严审查,先在对话框里列出写语句条数和破坏性语句,用户再点一次才执行
    if (conn.env === "prod" && write && prodGate() === null) {
      const joined = stmts.join(";\n");
      const findings = conn.kind === "mysql" ? sql.analyzeMysql(joined, true) : sql.analyze(joined, true);
      prodGate.set({
        writes: stmts.filter((s) => !sql.isReadOnly(s)).length,
        danger: findings.filter((f) => f.level === "danger"),
      });
      report.set(null);
      return;
    }
    prodGate.set(null);
    props.running.set(true);
    report.set(null);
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
    try {
      // 只在从未连接时建立连接:再 connect 会换掉用户会话(编辑器里没提交的事务就没了);已断开的要用户自己重新连接
      if (conns.state(conn.id) === undefined) await db.connect(conn.kind, conn.id);
      const n = await db.importSql(conn.kind, conn.id, stmts);
      if (write) recordWrite({ connId: conn.id, source: "import", sql: stmts.join(";\n"), ok: true, elapsedMs: Date.now() - started });
      done(true, n);
      if (!alive) return;
      report.set({ ok: true, text: t("import.done", { count: n }) });
      // 结构可能已变:刷新侧栏表列表
      void refreshTables(conn.id);
    } catch (e) {
      if (write) recordWrite({ connId: conn.id, source: "import", sql: stmts.join(";\n"), ok: false, error: errorText(e), elapsedMs: Date.now() - started });
      done(false, stmts.length);
      if (alive) report.set({ ok: false, text: t("import.failed", { error: errorText(e) }) });
    } finally {
      props.running.set(false);
    }
  }

  const label = (s: string) => <SectionLabel>{s}</SectionLabel>;

  return (
    <View class="gap-3.5">
      <View class="gap-1.5">
        <View class="flex-row items-center gap-1.5">
          {label(t("import.target"))}
          <If when={current()}>{(c) => <EnvBadge env={c().env} />}</If>
        </View>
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
            prodGate.set(null);
          }}
        />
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
      <If when={report()}>
        {(r) => (
          <View class="rounded-(--radius-lg) px-3 py-2.5" style={{ backgroundColor: color(r().ok ? "selection" : "deleted") }}>
            <If
              when={r().ok}
              else={<ErrorText testID="import-report" text={r().text} />}
            >
              <Text testID="import-report" class={`${FS.sm} text-foreground`}>
                {r().text}
              </Text>
            </If>
          </View>
        )}
      </If>
      <If when={prodGate()}>
        {(g) => (
          <View testID="import-prod-gate" class="gap-1.5 rounded-(--radius-lg) border border-destructive px-3 py-2.5">
            <View class="flex-row items-center gap-1.5">
              <Icon name="triangle-alert" size={14} color="destructive" />
              <Text class={`${FS.sm} flex-1 font-bold text-foreground`}>
                {t("import.prod_confirm", { conn: current()?.name ?? "", count: g().writes })}
              </Text>
            </View>
            <If when={g().danger.length > 0}>
              <Text class={`${FS.xs} text-foreground`}>{t("import.prod_danger", { count: g().danger.length })}</Text>
              <Each of={g().danger.slice(0, 5)}>
                {(f) => (
                  <Text class={`${FS.xs} line-clamp-1 font-mono text-muted-foreground`}>
                    {`${f().kind} · ${f().sql.replace(/\s+/g, " ")}`}
                  </Text>
                )}
              </Each>
              <If when={g().danger.length > 5}>
                <Text class={`${FS.xs} text-muted-foreground`}>{t("import.prod_danger_more", { count: g().danger.length - 5 })}</Text>
              </If>
            </If>
          </View>
        )}
      </If>
      <View class="flex-row justify-end gap-2.5">
        <Btn testID="import-close" variant="outline" label={t("import.close")} disabled={running()} onPress={props.onClose} />
        <Btn
          testID="import-run"
          variant={prodGate() ? "danger" : "primary"}
          loading={running()}
          label={running() ? t("import.importing") : prodGate() ? t("import.prod_start") : t("import.start")}
          disabled={!current() || (settled() === text() ? count() === 0 : !text().trim())}
          onPress={() => void run()}
        />
      </View>
    </View>
  );
}
