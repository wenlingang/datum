// 结果区:状态行(执行中 / 出错 / 成功 · 行数 · 耗时)与结果主体(错误、执行成功、空结果、
// 筛选无命中、行数上限提示、网格)。对应 GPUI 版 tab/mod.rs 的 render_status_line / render_results。

import { Scroll, Text, View } from "nsh";
import { Tab, Tabs } from "nsh/base";
import { t } from "nsh/i18n";
import { confirmDiscard } from "../dialogs/controls";
import { ReconnectHint } from "./ReconnectHint";
import { maxRows } from "../store/prefs";
import { shortcutLabel } from "../store/keymap";
import { supportsSql } from "../lib/types";
import { sql as sqlText } from "../lib/native";
import { Btn, Dot, Hint, tip, EmptyState, Loading, Icon, SectionLabel } from "../ui/kit";
import { FS } from "../ui/text";
import { ResultGrid } from "./Grid";
import { PlanView } from "./PlanView";
import {
  aiExplainPlan,
  aiFixError,
  canAnalyze,
  commit,
  discardStaged,
  explainAnalyze,
  hasStaged,
  selectResult,
  stagedCount,
  type StmtResult,
  suggestIndexes,
  viewIndices,
  type TabModel,
} from "./model";
import { ErrorText } from "../ui/error";
import { ViewSwitch } from "./ui";

function okSummary(m: TabModel): string {
  const r = m.result();
  if (m.resultIsQuery()) return t("tab.query_ok_rows", { n: viewIndices(m).length });
  const affected = r?.affected ? ` · ${t("tab.affected_rows", { n: r.affected })}` : "";
  return `${t("tab.exec_ok")}${affected}`;
}

/** 最近一次执行的是写语句(非查询、非 Explain):失败时状态说「执行出错」而不是「查询出错」。 */
function failedWrite(m: TabModel): boolean {
  const last = m.lastRun();
  return !!last && !last.explain && !sqlText.isQuery(last.sql);
}

/** 查询 tab 结果区上方的状态行。 */
export function StatusLine(props: { m: TabModel }) {
  const m = props.m;
  const state = () => (m.running() ? "running" : m.err() !== null ? "error" : m.result() ? "ok" : "ready");
  return (
    <View class="h-[30px] shrink-0 flex-row items-center gap-2.5 border-b border-border bg-panel px-4">
      <If when={state() === "running"}>
        <Dot color="data" />
        <Text class={`${FS.xs} text-muted-foreground`}>{t("tab.running")}</Text>
      </If>
      <If when={state() === "error"}>
        <Dot color="destructive" />
        <Text class={`${FS.xs} font-bold text-destructive`}>{failedWrite(m) ? t("tab.exec_error") : t("tab.query_error")}</Text>
      </If>
      <If when={state() === "ok"}>
        <Dot color="success" />
        <Text testID="status-summary" class={`${FS.xs} text-muted-foreground`}>
          {okSummary(m)}
        </Text>
        <If when={m.elapsedMs() !== null}>
          <Text class={`${FS.xs} font-mono text-fg-faint`}>{t("tab.elapsed_ms", { ms: m.elapsedMs() ?? 0 })}</Text>
        </If>
      </If>
      <If when={state() === "ready"}>
        <Text class={`${FS.xs} text-fg-faint`}>{t("tab.ready")}</Text>
      </If>
    </View>
  );
}

type Body = "error" | "execOk" | "noRows" | "noMatch" | "grid" | "running" | "none";

function bodyOf(m: TabModel): Body {
  // 表 tab 已有结果时(提交失败、刷新失败)报错改放网格上方的条里,网格和暂存标记保留
  if (m.err() !== null && !(m.kind === "table" && m.result())) return "error";
  const r = m.result();
  if (r) {
    const rows = r.rows.length;
    if (rows === 0 && !m.resultIsQuery()) return "execOk";
    if (rows === 0 && r.columns.length === 0) return "noRows";
    if (rows > 0 && viewIndices(m).length === 0) return "noMatch";
    return "grid";
  }
  return m.running() ? "running" : "none";
}

/** 多语句结果的一个标签:序号 + 行数 / 影响行数 / 错误 / 未执行。 */
function stmtLabel(x: StmtResult, i: number): string {
  const n = i + 1;
  if (x.skipped) return t("tab.stmt_tab_skipped", { n });
  if (x.error !== null) return t("tab.stmt_tab_error", { n });
  if (x.isQuery) return t("tab.stmt_tab_rows", { n, rows: x.result?.rows.length ?? 0 });
  return t("tab.stmt_tab_affected", { n, rows: x.result?.affected ?? 0 });
}

/** 一次执行多条语句时,结果区上方按条切换。 */
function StmtTabs(props: { m: TabModel; list: StmtResult[] }) {
  const m = props.m;
  return (
    <Scroll horizontal class="shrink-0 border-b border-border bg-panel">
      <Tabs
        testID="stmt-tabs"
        class="flex-row items-center gap-1 px-2 py-1"
        indicatorClass="inset-y-1 rounded-(--radius) bg-raised"
      >
        <Each of={props.list}>
          {(x, i) => {
            const on = () => m.multiIndex() === i();
            return (
              <Tab
                testID={`stmt-tab:${i() + 1}`}
                selected={on()}
                onPress={() => selectResult(m, i())}
                tooltip={tip(x().sql.replace(/\s+/g, " ").slice(0, 200))}
                class="h-6 flex-row items-center gap-1.5 rounded-(--radius) px-2"
                classList={{ "hover:bg-list-hover": !on() }}
              >
                <Dot color={x().error !== null ? "destructive" : x().skipped ? "fg-faint" : "success"} />
                <Text
                  class={`${FS.xs} font-medium`}
                  classList={{ "text-foreground": on(), "text-muted-foreground": !on() }}
                >
                  {stmtLabel(x(), i())}
                </Text>
              </Tab>
            );
          }}
        </Each>
      </Tabs>
    </Scroll>
  );
}

/** 表格暂存改动的常驻条:N 处修改 · 丢弃 · 提交 ⌘S。 */
function StagedBar(props: { m: TabModel }) {
  const m = props.m;
  return (
    <View testID="staged-bar" class="flex-row items-center gap-2 border-b border-border bg-panel px-3 py-1.5">
      <Icon name="pencil" size={13} color="primary" />
      <Text testID="staged-count" class={`${FS.xs} min-w-0 flex-1 font-medium text-foreground`}>
        {t("tab.staged_count", { n: stagedCount(m) })}
      </Text>
      <Btn
        small
        variant="ghost"
        testID="staged-discard"
        label={t("tab.staged_discard")}
        disabled={m.running()}
        // 丢弃后不能恢复,按钮又紧挨着「提交」:先确认
        onPress={() => void confirmDiscard().then((ok) => ok && discardStaged(m))}
      />
      <Btn
        small
        variant="primary"
        testID="staged-commit"
        icon="check"
        label={t("tab.staged_commit")}
        kbd={shortcutLabel("tab::Commit")}
        loading={m.running()}
        onPress={() => void commit(m)}
      />
    </View>
  );
}

/** 结果主体。 */
export function Results(props: { m: TabModel }) {
  const m = props.m;
  const body = () => bodyOf(m);
  const limited = () =>
    m.browseTable() === null && m.resultIsQuery() && (m.result()?.rows.length ?? 0) >= maxRows();
  // 只对编辑器里自己写的 SQL 提供:表浏览拼出来的分页查询报错,交给 AI 也修不了什么
  const aiReady = () => supportsSql(m.dbKind) && m.kind === "query" && m.browseTable() === null && m.lastRun() !== null;
  const explained = () => aiReady() && m.lastRun()?.explain === true;
  return (
    <View class="min-h-0 flex-1 bg-background">
      <If when={hasStaged(m)}>
        <StagedBar m={m} />
      </If>
      {/* 表 tab 保留网格时的报错条 */}
      <If when={m.err() !== null && body() !== "error"}>
        <View class="border-b border-border">
          <ErrorText testID="query-error" mono class="px-3 py-2" text={m.err() ?? ""} />
          <ReconnectHint connId={m.connId} />
        </View>
      </If>
      <If when={(m.multi()?.length ?? 0) > 1 ? m.multi() : null}>{(list) => <StmtTabs m={m} list={list()} />}</If>
      <If when={m.multi()?.[m.multiIndex()]?.skipped}>
        <Hint class="p-3">{t("tab.stmt_skipped")}</Hint>
      </If>
      <If when={body() === "error"}>
        <ErrorText testID="query-error" mono class="p-3" text={m.err() ?? ""} />
        <ReconnectHint connId={m.connId} />
        <If when={aiReady()}>
          <View class="flex-row px-3">
            <Btn testID="ai-fix-error" small icon="sparkles" label={t("tab.ai_fix_error")} onPress={() => aiFixError(m)} />
          </View>
        </If>
      </If>
      <If when={body() === "execOk"}>
        <View class="flex-row items-center gap-1.5 p-3">
          <Icon name="circle-check" size={14} color="success" />
          <Text testID="exec-ok" class={`${FS.sm} min-w-0 flex-1 text-success`}>
            {okSummary(m)}
          </Text>
        </View>
        {/* 没有改到任何行:无需撤销,什么都不显示 */}
        <If when={m.undo() && (m.undo()!.statements.length > 0 || m.undo()!.reason) ? m.undo() : null}>
          {(u) => (
            <If
              when={u().statements.length > 0}
              else={<Text testID="undo-unavailable" class={`${FS.xs} px-3 text-fg-faint`}>{t("undo.unavailable", { reason: u().reason ?? "" })}</Text>}
            >
              <View class="flex-row items-center gap-2 px-3">
                <Btn small variant="outline" icon="undo-2" label={t("undo.button")} onPress={() => m.undoOpen.set(true)} testID="undo" />
                <Text class={`${FS.xs} text-muted-foreground`}>{t("undo.available", { rows: u().rows })}</Text>
              </View>
            </If>
          )}
        </If>
      </If>
      <If when={body() === "noRows"}>
        <EmptyState icon="table" title={t("tab.query_ok_no_rows")} />
      </If>
      <If when={body() === "noMatch"}>
        <EmptyState icon="funnel" title={t("tab.no_filter_match", { total: m.result()?.rows.length ?? 0 })} />
      </If>
      <If when={body() === "running"}>
        <Loading class="p-3" label={t("tab.running")} />
      </If>
      {/* 表格提交的暂存改动:提交后可撤销 */}
      <If when={m.kind === "table" && body() === "grid" && (m.undo()?.statements.length ?? 0) > 0 ? m.undo() : null}>
        {(u) => (
          <View class="flex-row items-center gap-2 border-b border-border px-3 py-1.5">
            <Btn small variant="outline" icon="undo-2" label={t("undo.button")} onPress={() => m.undoOpen.set(true)} testID="undo" />
            <Text class={`${FS.xs} text-muted-foreground`}>{t("undo.available", { rows: u().rows })}</Text>
          </View>
        )}
      </If>
      <If when={body() === "grid"}>
        <View class="min-h-0 flex-1">
          <If when={explained()}>
            <View class="flex-row flex-wrap items-center gap-2 border-b border-border px-3 py-1.5">
              <SectionLabel class="flex-1">
                {m.plan()?.analyzed ? t("plan.title_analyzed") : t("tab.plan_title")}
              </SectionLabel>
              <If when={m.plan()?.tree}>
                <ViewSwitch
                  value={m.planView()}
                  onChange={(v) => m.planView.set(v)}
                  options={[
                    { value: "tree", label: t("plan.view_tree"), testID: "plan-view-tree" },
                    { value: "raw", label: t("plan.view_raw"), testID: "plan-view-raw" },
                  ]}
                />
              </If>
              <If when={canAnalyze(m)}>
                <Btn
                  testID="plan-analyze"
                  small
                  variant="outline"
                  icon="play"
                  label={t("plan.analyze")}
                  tooltip={t("plan.analyze_tooltip")}
                  disabled={m.running()}
                  onPress={() => explainAnalyze(m)}
                />
              </If>
              <Btn
                testID="plan-suggest-indexes"
                small
                variant="outline"
                icon="scan-search"
                label={t("advisor.suggest")}
                tooltip={t("advisor.suggest_tooltip")}
                onPress={() => suggestIndexes(m, m.lastRun()?.sql)}
              />
              <Btn
                testID="ai-explain-plan"
                small
                icon="sparkles"
                label={t("tab.ai_explain_plan")}
                onPress={() => aiExplainPlan(m)}
              />
            </View>
          </If>
          <If when={limited()}>
            <Text class={`${FS.xs} border-b border-border px-3 py-1.5 text-warning`}>
              {t("tab.row_limit_reached", { n: maxRows() })}
            </Text>
          </If>
          <If
            when={explained() && m.planView() === "tree" && m.plan()?.tree ? m.plan() : null}
            else={<ResultGrid m={m} />}
          >
            {(plan) => <PlanView plan={plan()} />}
          </If>
        </View>
      </If>
    </View>
  );
}
