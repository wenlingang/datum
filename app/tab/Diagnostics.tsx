// 关系库诊断 tab(PG / MySQL / SQLite):顶部分区切换,下面是当前分区的卡片或表格。
// 分区由 core 声明(diag.rs),这里只按声明画:列名按键翻译,`_bytes` / `_pct` / `_ms` 后缀统一排版,
// 行操作(取消 / 终止会话、KILL、VACUUM)与整库操作(SQLite VACUUM / ANALYZE)都先弹确认框。

import { cleanup, Clipboard, effect, Scroll, signal, Text, untracked, View } from "nsh";
import { Tab, Tabs } from "nsh/base";
import { t } from "nsh/i18n";
import { askAiReviewSql } from "../chat/index";
import { db, errorText, sql as sqlNative } from "../lib/native";
import { tDyn } from "../lib/i18n";
import type { DbKind, DiagAction, DiagResult, DiagSection } from "../lib/types";
import { conns, loadTables, reportError } from "../store/conns";
import { toast } from "../store/toast";
import { Btn, EnvBadge, Hint, Icon, EmptyState, Loading, tip, ToggleBtn } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import { formatBytes } from "./RedisInsight";
import { ErrorText } from "../ui/error";
import { DropMenu, MItem } from "../ui/menu";
import { explainOn, openQueryOn, suggestIndexesOn } from "./index";
import { namedPlaceholders } from "./placeholders";
import { ConfirmFrame } from "../dialogs/controls";

/** 自动刷新间隔。 */
const AUTO_MS = 5000;

/** 长文本列(SQL、定义、检查结果):更宽、最多三行。 */
const WIDE = new Set(["query", "blocked_query", "blocking_query", "definition", "message"]);
/** 只给操作用、不显示的列(MySQL 慢 SQL 的样例语句、字符集体检的修复语句)。 */
const HIDDEN = new Set(["sample", "fix"]);
/** 中等宽度的文本列。 */
const MEDIUM = new Set(["app", "client", "host", "wait", "table", "index", "name", "state", "blocking_state"]);
/** 较宽的标识列(字符集体检的对象、两侧排序规则「a ↔ b」)。 */
const LONG = new Set(["object", "current"]);
/** 略宽于默认的列(问题类型、建议的排序规则)。 */
const LABEL = new Set(["issue", "suggested"]);
/** 说明文字:和 WIDE 一样宽,但用正文字体。 */
const PROSE = new Set(["note"]);
/** 值是文案键的列:显示时翻译(core 只给代码,便于排序与着色)。 */
const CODED = new Set(["severity", "issue"]);

function isNumeric(col: string): boolean {
  return /(_bytes|_pct|_ms|_rows|_seconds|^seconds|^calls|^rows|^scans|^pages|^rows_\w+)$/.test(col) || col.endsWith("_pid") || col === "pid" || col === "id" || col.endsWith("_id");
}

/** 列标题:有译文用译文,没有就显示原键。 */
function colLabel(col: string): string {
  const key = `diag.col.${col}`;
  const s = tDyn(key);
  return s === key || s.endsWith(key) ? col : s;
}

/** 单元格显示值:字节换算、百分号、毫秒。 */
export function cellText(col: string, v: string | null): string {
  if (v === null || v === "") return "—";
  if (CODED.has(col)) return tDyn(`diag.${col}.${v}`);
  const n = Number(v);
  if (col.endsWith("_bytes") && Number.isFinite(n)) return formatBytes(n);
  if (col.endsWith("_pct")) return `${v}%`;
  if (col.endsWith("_ms") && Number.isFinite(n)) return `${n.toLocaleString()} ms`;
  if (col.endsWith("seconds") && Number.isFinite(n)) return `${n.toLocaleString()} s`;
  return v;
}

function colWidth(col: string): string {
  if (WIDE.has(col) || PROSE.has(col)) return "w-[380px]";
  if (LONG.has(col)) return "w-[270px]";
  if (LABEL.has(col)) return "w-[180px]";
  if (MEDIUM.has(col)) return "w-[150px]";
  return "w-[100px]";
}

/** 需要提醒的值(空闲事务、死行占比高):标成警示色。 */
function warn(col: string, v: string | null): boolean {
  if (v === null) return false;
  if (col === "state" || col === "blocking_state") return v.startsWith("idle in transaction");
  if (col === "dead_pct") return Number(v) >= 20;
  if (col === "message") return v !== "ok";
  if (col === "severity") return v === "high";
  return false;
}

// 取消查询 = 停止(方块);终止会话 / 连接 = 圆圈叉
const ACTION_ICON: Record<DiagAction, "square" | "circle-x" | "eraser" | "scan-search"> = {
  cancel: "square",
  terminate: "circle-x",
  kill_query: "square",
  kill: "circle-x",
  vacuum_table: "eraser",
  optimize_table: "eraser",
  vacuum: "eraser",
  analyze: "scan-search",
};

/** 待确认的操作。 */
interface Pending {
  action: DiagAction;
  args: string[];
  /** 相关语句(会话当前 SQL),在确认框里给个上下文 */
  context: string | null;
}

function Cards(props: { r: DiagResult }) {
  const row = () => props.r.rows[0] ?? [];
  return (
    <View testID="diag-cards" class="flex-row flex-wrap gap-2">
      <Each of={props.r.columns}>
        {(c, i) => (
          <View class="min-w-[150px] flex-1 gap-1 rounded-(--radius) border border-border bg-panel px-3 py-2">
            <Text class={`${FS.xs} text-muted-foreground`}>{colLabel(c())}</Text>
            <Text class={`${FS.base} font-bold text-foreground`}>{cellText(c(), row()[i()] ?? null)}</Text>
          </View>
        )}
      </Each>
    </View>
  );
}

/** 一行里的 SQL 能做的事:在编辑器打开、交给 AI 解读;慢 SQL 还能直接 Explain;
 *  未使用的索引生成 DROP INDEX、字符集体检生成修复语句(都放进编辑器,执行时照常过危险语句审查与改表风险评估)。 */
function SqlMenu(props: {
  connId: string;
  kind: DbKind;
  section: string;
  sql: string | null;
  /** 带真实值的样例语句(MySQL 8.0 的慢 SQL):有就用它,不用填参数 */
  sample?: string | null;
  index: string[] | null;
  /** 字符集体检的修复语句(放进编辑器时去掉末尾换行:光标落在文末,「运行」取到的是最后一条语句而不是空白) */
  fix?: string | null;
}) {
  const prepared = () => {
    if (props.sample?.trim()) return props.sample;
    const raw = props.sql ?? "";
    // 慢 SQL 是归一化过的语句:占位符换成命名参数,执行前弹框填值
    const r = props.section === "slow" ? namedPlaceholders(raw, props.kind) : { sql: raw, count: 0 };
    if (r.count > 0) toast.info(t("diag.placeholders_note"));
    return r.sql;
  };
  const dropIndex = () => {
    const [schema, table, index] = props.index ?? [];
    const stmt =
      props.kind === "mysql"
        ? `ALTER TABLE ${sqlNative.ident(table, "mysql")} DROP INDEX ${sqlNative.ident(index, "mysql")};`
        : `DROP INDEX CONCURRENTLY ${sqlNative.ident(schema, "pg")}.${sqlNative.ident(index, "pg")};`;
    openQueryOn(props.connId, `-- ${t("diag.drop_index_note")}\n${stmt}`);
  };
  return (
    <DropMenu trigger={<Btn testID="diag-sql-menu" small variant="ghost" icon="code-xml" label={t("diag.sql_menu")} />}>
      <If when={props.sql}>
        <MItem label={t("diag.open_in_editor")} onSelect={() => openQueryOn(props.connId, prepared())} />
        <If when={props.section === "slow"}>
          <MItem label={t("diag.explain")} onSelect={() => explainOn(props.connId, prepared())} />
          <MItem label={t("advisor.suggest")} onSelect={() => suggestIndexesOn(props.connId, prepared())} />
        </If>
        <MItem
          label={t("diag.ask_ai")}
          onSelect={() => askAiReviewSql(props.sql ?? "", tDyn(`diag.section.${props.section}`))}
        />
      </If>
      <If when={props.index}>
        <MItem label={t("diag.drop_index")} onSelect={dropIndex} />
      </If>
      <If when={props.fix}>
        {(fix) => <MItem label={t("diag.draft_fix")} onSelect={() => openQueryOn(props.connId, fix().trimEnd())} />}
      </If>
    </DropMenu>
  );
}

function Table(props: { r: DiagResult; section: DiagSection; connId: string; kind: DbKind; onAction: (p: Pending) => void }) {
  const idx = (col: string) => props.r.columns.indexOf(col);
  const shown = () => props.r.columns.filter((c) => !HIDDEN.has(c));
  const contextCol = () => ["blocking_query", "query"].map(idx).find((i) => i >= 0) ?? -1;
  /** 行里的 SQL 列(会话、锁等待、长事务、慢 SQL) */
  const sqlCol = () => ["query", "blocked_query"].map(idx).find((i) => i >= 0) ?? -1;
  const isUnusedIdx = () => props.section.key === "unused_indexes" && idx("index") >= 0 && idx("table") >= 0;
  const fixCol = () => idx("fix");
  const hasMenu = () => sqlCol() >= 0 || isUnusedIdx() || fixCol() >= 0;
  /** 这一行有没有菜单项(字符集体检里有的行没有自动修复) */
  const rowHasMenu = (row: (string | null)[]) => sqlCol() >= 0 || isUnusedIdx() || !!(fixCol() >= 0 && row[fixCol()]);
  const hasActions = () => props.section.rowActions.length > 0 || hasMenu();
  const actionsWidth = () => (props.section.rowActions.length > 0 && hasMenu() ? "w-[230px]" : "w-[150px]");
  return (
    <If when={props.r.rows.length > 0} else={<EmptyState compact title={t("diag.empty")} />}>
      <Scroll horizontal class="min-h-0">
        <View testID="diag-table" class="rounded-(--radius) border border-border">
          <View class="flex-row gap-3 border-b border-border bg-panel px-3 py-1.5">
            <If when={hasActions()}>
              <View class={actionsWidth()} />
            </If>
            <Each of={shown()}>
              {(c) => (
                <Text
                  class={`${FS.xs} ${colWidth(c())} font-bold text-fg-faint line-clamp-2`}
                  classList={{ "text-right": isNumeric(c()) }}
                >
                  {colLabel(c())}
                </Text>
              )}
            </Each>
          </View>
          <Each of={props.r.rows}>
            {(row) => (
              <View class="flex-row items-start gap-3 border-b border-hairline px-3 py-1 hover:bg-list-hover">
                <If when={hasActions()}>
                  <View class={`${actionsWidth()} flex-row gap-3`}>
                    <Each of={props.section.rowActions}>
                      {(a) => (
                        <Btn
                          testID={`diag-${a()}`}
                          small
                          variant={a() === "terminate" || a() === "kill" ? "danger-ghost" : "outline"}
                          icon={ACTION_ICON[a()]}
                          label={t(`diag.action.${a()}`)}
                          onPress={() =>
                            props.onAction({
                              action: a(),
                              args: props.section.targetColumns.map((c) => row()[idx(c)] ?? ""),
                              context: contextCol() >= 0 ? (row()[contextCol()] ?? null) : null,
                            })
                          }
                        />
                      )}
                    </Each>
                    <If when={rowHasMenu(row())}>
                      <SqlMenu
                        connId={props.connId}
                        kind={props.kind}
                        section={props.section.key}
                        sql={sqlCol() >= 0 ? (row()[sqlCol()] ?? null) : null}
                        sample={idx("sample") >= 0 ? (row()[idx("sample")] ?? null) : null}
                        index={
                          isUnusedIdx()
                            ? [row()[idx("schema")] ?? "", row()[idx("table")] ?? "", row()[idx("index")] ?? ""]
                            : null
                        }
                        fix={fixCol() >= 0 ? (row()[fixCol()] ?? null) : null}
                      />
                    </If>
                  </View>
                </If>
                <Each of={shown()}>
                  {(c) => {
                    // SQL / 长文本格子点一下复制:悬停给出提示,键盘可 Tab 聚焦后回车 / 空格复制
                    const copyable = () => (WIDE.has(c()) || PROSE.has(c())) && !!row()[idx(c())];
                    return (
                      <Text
                        class={`${FS.xs} ${colWidth(c())} ${WIDE.has(c()) ? `${MONO} line-clamp-3` : PROSE.has(c()) ? "line-clamp-3" : "line-clamp-1"} text-foreground`}
                        classList={{
                          "text-right": isNumeric(c()),
                          [MONO]: isNumeric(c()),
                          "text-warning": warn(c(), row()[idx(c())] ?? null),
                        }}
                        onPress={copyable() ? () => void copy(row()[idx(c())] ?? "") : undefined}
                        focusable={copyable() ? true : undefined}
                        role={copyable() ? "button" : undefined}
                        accessibilityHint={copyable() ? t("diag.click_to_copy") : undefined}
                        tooltip={copyable() ? tip(t("diag.click_to_copy")) : undefined}
                      >
                        {cellText(c(), row()[idx(c())] ?? null)}
                      </Text>
                    );
                  }}
                </Each>
              </View>
            )}
          </Each>
        </View>
      </Scroll>
    </If>
  );
}

async function copy(text: string) {
  await Clipboard.writeText(text);
  toast.success(t("diag.copied"));
}

function ConfirmDialog(props: { pending: Pending | null; busy: boolean; prod: boolean; onClose: () => void; onConfirm: () => void }) {
  const p = () => props.pending;
  const target = () => (p()?.args ?? []).join(".");
  return (
    <ConfirmFrame
      testID="diag-confirm"
      open={p() !== null}
      onClose={props.onClose}
      title={p() ? t(`diag.confirm.${p()!.action}.title`, { target: target() }) : ""}
      icon="triangle-alert"
      iconColor="warning"
      cancelLabel={t("diag.cancel")}
      cancelTestID="diag-confirm-cancel"
      confirmLabel={p() ? t(`diag.action.${p()!.action}`) : ""}
      confirmTestID="diag-confirm-ok"
      confirmVariant="danger"
      confirmDisabled={props.busy}
      onConfirm={props.onConfirm}
    >
      <Text class={`${FS.sm} text-popover-foreground`}>
        {p() ? tDyn(`diag.confirm.${p()!.action}.body`, { target: target() }) : ""}
      </Text>
      <If when={p()?.context}>
        {(ctx) => (
          <View class="max-h-[160px] rounded-(--radius) border border-border bg-editor px-3 py-2">
            <Text class={`${FS.xs} ${MONO} text-foreground line-clamp-6`}>{ctx()}</Text>
          </View>
        )}
      </If>
      <If when={props.prod}>
        <Text class={`${FS.xs} text-negative`}>{t("diag.confirm_prod")}</Text>
      </If>
    </ConfirmFrame>
  );
}

export function Diagnostics(props: { connId: string }) {
  const id = props.connId;
  const conn = () => conns.get(id);
  const kind = conn()?.kind ?? "pg";
  const sections = db.diagSections(kind);
  const active = signal(sections[0]?.key ?? "");
  const results = signal<Record<string, DiagResult>>({});
  const errors = signal<Record<string, string>>({});
  const loading = signal<string | null>(null);
  const auto = signal(false);
  const pending = signal<Pending | null>(null);
  const busy = signal(false);
  let alive = true;
  let timer: ReturnType<typeof setInterval> | undefined;
  cleanup(() => {
    alive = false;
    if (timer) clearInterval(timer);
  });

  const current = () => sections.find((s) => s.key === active());

  async function load(key: string) {
    if (!conns.isConnected(id)) {
      if (!conns.isLoading(id)) void loadTables(id);
      return;
    }
    loading.set(key);
    try {
      const r = await db.diagRun(kind, id, key);
      if (!alive) return;
      results.set({ ...results(), [key]: r });
      const { [key]: _, ...rest } = errors();
      errors.set(rest);
    } catch (e) {
      reportError(id, e);
      if (alive) errors.set({ ...errors(), [key]: errorText(e) });
    } finally {
      if (alive && loading() === key) loading.set(null);
    }
  }

  function select(key: string) {
    active.set(key);
    const s = sections.find((x) => x.key === key);
    if (s && !s.manual && !results()[key]) void load(key);
  }

  function setAuto(on: boolean) {
    auto.set(on);
    if (timer) clearInterval(timer);
    timer = undefined;
    if (on) {
      timer = setInterval(() => {
        const s = current();
        if (s && !s.manual && loading() === null && pending() === null) void load(s.key);
      }, AUTO_MS);
    }
  }

  async function confirm() {
    const p = pending();
    if (!p) return;
    busy.set(true);
    try {
      await db.diagAct(kind, id, p.action, p.args);
      toast.success(t(`diag.done.${p.action}`));
      pending.set(null);
      const s = current();
      if (s) void load(s.key);
    } catch (e) {
      reportError(id, e);
      toast.error(errorText(e));
    } finally {
      busy.set(false);
    }
  }

  // 连接还没建立(直接从侧栏打开诊断)时先连上,连上后加载当前分区;连接失败只试一次,之后点「刷新」重试
  let triedConnect = false;
  effect(() => {
    if (!conns.isConnected(id)) {
      if (!triedConnect && !conns.isLoading(id)) {
        triedConnect = true;
        void loadTables(id);
      }
      return;
    }
    untracked(() => {
      const s = current();
      if (s && !s.manual && !results()[s.key]) void load(s.key);
    });
  });

  return (
    <View testID="diagnostics" class="min-h-0 flex-1 bg-background">
      <View class="shrink-0 gap-3 px-5 pt-4">
        <View class="flex-row items-center gap-3">
          <Icon name="stethoscope" size={16} color="data" />
          <Text class={`${FS.base} font-bold text-foreground`}>{t("diag.heading", { name: conn()?.name ?? "" })}</Text>
          <If when={conn()}>{(c) => <EnvBadge env={c().env} />}</If>
          <View class="flex-1" />
          <ToggleBtn
            testID="diag-auto"
            icon="refresh-cw"
            label={t("diag.auto", { secs: AUTO_MS / 1000 })}
            pressed={auto()}
            onPress={() => setAuto(!auto())}
          />
          <Btn
            testID="diag-refresh"
            small
            variant="outline"
            icon="refresh-cw"
            label={current()?.manual ? t("diag.run") : t("diag.refresh")}
            disabled={loading() !== null}
            onPress={() => void load(active())}
          />
        </View>
        <Scroll horizontal class="shrink-0">
          <Tabs
            testID="diag-tabs"
            class="flex-row items-center gap-1 py-1"
            indicatorClass="inset-y-1 rounded-(--radius) bg-raised"
          >
            <Each of={sections}>
              {(s) => {
                const on = () => active() === s().key;
                return (
                  <Tab
                    testID={`diag-tab-${s().key}`}
                    selected={on()}
                    onPress={() => select(s().key)}
                    class="h-7 flex-row items-center rounded-(--radius) px-3"
                    classList={{ "hover:bg-list-hover": !on() }}
                  >
                    <Text
                      class={`${FS.sm} font-medium`}
                      classList={{ "text-foreground": on(), "text-muted-foreground": !on() }}
                    >
                      {tDyn(`diag.section.${s().key}`)}
                    </Text>
                  </Tab>
                );
              }}
            </Each>
          </Tabs>
        </Scroll>
      </View>

      <Scroll class="min-h-0 flex-1" contentClass="gap-3 px-5 py-3">
        <If when={current()}>
          {(s) => (
            <View class="gap-3">
              <View class="flex-row items-center gap-2">
                <Hint class={`${FS.xs} flex-1`}>{tDyn(`diag.hint.${kind}.${s().key}`)}</Hint>
                <If when={results()[s().key]?.script}>
                  {(script) => (
                    <Btn
                      testID="diag-script"
                      small
                      variant="outline"
                      icon="code-xml"
                      label={tDyn(`diag.script.${s().key}`)}
                      onPress={() => openQueryOn(id, script().trimEnd())}
                    />
                  )}
                </If>
                <Each of={s().dbActions}>
                  {(a) => (
                    <Btn
                      testID={`diag-${a()}`}
                      small
                      variant="outline"
                      icon={ACTION_ICON[a()]}
                      label={t(`diag.action.${a()}`)}
                      onPress={() => pending.set({ action: a(), args: [], context: null })}
                    />
                  )}
                </Each>
              </View>
              <If
                when={results()[s().key]}
                else={
                  <If
                    when={errors()[s().key]}
                    else={
                      // 没连上:连接中转圈;连接失败写明原因 + 重试(不再一直显示「正在连接…」)
                      <If
                        when={!conns.isConnected(id) && !conns.isLoading(id) ? conns.loadError(id) : undefined}
                        else={
                          <If
                            when={!conns.isConnected(id) || !s().manual || loading() === s().key}
                            else={<Hint>{t("diag.manual_hint")}</Hint>}
                          >
                            <Loading
                              testID="diag-loading"
                              label={!conns.isConnected(id) ? t("diag.connecting") : t("diag.loading")}
                            />
                          </If>
                        }
                      >
                        {(err) => (
                          <View testID="diag-connect-error" class="items-start gap-2">
                            <ErrorText class="self-stretch" text={t("diag.connect_failed", { error: err() })} />
                            <Btn
                              testID="diag-retry"
                              small
                              variant="outline"
                              icon="refresh-cw"
                              label={t("diag.retry")}
                              onPress={() => void load(s().key)}
                            />
                          </View>
                        )}
                      </If>
                    }
                  >
                    {(e) => <ErrorText text={e()} />}
                  </If>
                }
              >
                {(r) => (
                  <View class="gap-2">
                    <If when={errors()[s().key]}>{(e) => <ErrorText text={e()} />}</If>
                    <If
                      when={r().unavailable}
                      else={
                        <If when={s().layout === "cards"} else={<Table r={r()} section={s()} connId={id} kind={kind} onAction={(p) => pending.set(p)} />}>
                          <Cards r={r()} />
                        </If>
                      }
                    >
                      {(u) => (
                        <View testID="diag-unavailable" class="gap-1 rounded-(--radius) border border-border bg-panel px-3 py-2">
                          <View class="flex-row items-start gap-1.5">
                            <Icon name="triangle-alert" size={13} color="warning" class="mt-0.5" />
                            <Text class={`${FS.sm} flex-1 text-foreground`}>{tDyn(`diag.unavailable.${u().reason}`)}</Text>
                          </View>
                          <If when={u().detail}>
                            {(d) => <ErrorText mono size="xs" tone="text-muted-foreground" text={d()} />}
                          </If>
                        </View>
                      )}
                    </If>
                    <If when={s().layout === "table" && !r().unavailable && r().rows.length > 0}>
                      <Text class={`${FS.xs} text-fg-faint`}>{t("diag.row_count", { n: r().rows.length })}</Text>
                    </If>
                  </View>
                )}
              </If>
            </View>
          )}
        </If>
      </Scroll>

      <ConfirmDialog
        pending={pending()}
        busy={busy()}
        prod={conn()?.env === "prod"}
        onClose={() => pending.set(null)}
        onConfirm={() => void confirm()}
      />
    </View>
  );
}
