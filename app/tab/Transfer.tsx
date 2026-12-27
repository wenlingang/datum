import { Scroll, signal, Text, View } from "nsh";
import { Editor } from "nsh/base";
import { t } from "nsh/i18n";
import { connLabel } from "../chat/actions";
import { CheckBox, ConfirmFrame, Dropdown, SwitchField } from "../dialogs/controls";
import type { TransferColumnPlan, TransferMode, TransferStatus, TransferTablePlan } from "../lib/types";
import { conns } from "../store/conns";
import { ErrorText } from "../ui/error";
import { Btn, DbIcon, EnvBadge, Hint, Icon, SearchField, SectionLabel, TextField } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import {
  cancel,
  canStart,
  counts,
  focusedPlan,
  requestStart,
  setColumnType,
  setFlag,
  setMode,
  setRename,
  setTarget,
  sourceTables,
  start,
  targetConns,
  toggleTable,
  toggleVisible,
  type TransferModel,
  visibleTables,
} from "./transferModel";

const fmt = (n: number) => n.toLocaleString();
const MODES: TransferMode[] = ["create", "createOrAppend", "append", "recreate"];
/** 表清单 + 列映射 + 脚本这一块的最小高度:矮窗口下保证列映射还有几行可见,不够时外层滚动 */
const MAIN_MIN_H = 460;

const STATUS_ICON: Record<TransferStatus, { icon: "circle-check" | "circle-x" | "loader-circle" | "clock" | "square" | "chevron-right"; color: string }> = {
  pending: { icon: "clock", color: "fg-faint" },
  running: { icon: "loader-circle", color: "data" },
  done: { icon: "circle-check", color: "success" },
  failed: { icon: "circle-x", color: "negative" },
  cancelled: { icon: "square", color: "warning" },
  skipped: { icon: "chevron-right", color: "fg-faint" },
};

function seconds(ms: number): string {
  return (ms / 1000).toFixed(1);
}

/** 顶部:源 → 目标、模式、开关、开始 / 停止。 */
function Setup(props: { m: TransferModel }) {
  const m = props.m;
  const source = () => conns.get(m.sourceConn);
  const target = () => (m.targetConn() ? conns.get(m.targetConn()!) : undefined);
  const plan = () => m.plan();
  return (
    <View class="shrink-0 gap-3 border-b border-border px-5 py-4">
      <View class="flex-row flex-wrap items-center gap-2">
        <Icon name="send" size={16} color="data" />
        <Text class={`${FS.base} font-bold text-foreground`}>{t("xfer.title")}</Text>
        <Text class={`${FS.sm} text-muted-foreground`}>{t("xfer.subtitle")}</Text>
      </View>
      <View class="flex-row flex-wrap items-center gap-3">
        <View class="flex-row items-center gap-2 rounded-(--radius) border border-border bg-panel px-3 py-1.5">
          <Text class={`${FS.xs} text-muted-foreground`}>{t("xfer.source")}</Text>
          <If when={source()}>
            {(c) => (
              <>
                <DbIcon kind={c().kind} size={13} />
                <Text class={`${FS.sm} font-bold text-foreground`}>{connLabel(c())}</Text>
                <EnvBadge env={c().env} />
              </>
            )}
          </If>
        </View>
        <Icon name="chevron-right" size={14} />
        <View class="flex-row items-center gap-2 rounded-(--radius) border border-border bg-panel px-3 py-1.5">
          <Text class={`${FS.xs} text-muted-foreground`}>{t("xfer.target")}</Text>
          <Dropdown
            testID="xfer-target"
            small
            items={targetConns().map((c) => ({ value: c.id, title: connLabel(c), leading: () => <DbIcon kind={c.kind} size={13} /> }))}
            value={m.targetConn()}
            label={target() ? connLabel(target()!) : ""}
            leading={target() ? <DbIcon kind={target()!.kind} size={13} /> : undefined}
            placeholder={t("xfer.pick_target")}
            accessibilityLabel={t("xfer.target")}
            disabled={m.running()}
            onChange={(v) => setTarget(m, v)}
            style={{ width: 200 }}
          />
          <If when={target()}>{(c) => <EnvBadge env={c().env} />}</If>
        </View>
        <View class="flex-row items-center gap-2">
          <Text class={`${FS.xs} text-muted-foreground`}>{t("xfer.mode")}</Text>
          <Dropdown
            testID="xfer-mode"
            small
            items={MODES.map((x) => ({ value: x, title: t(`xfer.mode_${x}`) }))}
            value={m.mode()}
            label={t(`xfer.mode_${m.mode()}`)}
            accessibilityLabel={t("xfer.mode")}
            tooltip={t("xfer.mode_tooltip")}
            disabled={m.running()}
            onChange={(v) => setMode(m, v as TransferMode)}
            style={{ width: 160 }}
          />
        </View>
        <View class="flex-1" />
        <If
          when={m.running()}
          else={
            <Btn
              testID="xfer-start"
              small
              variant="primary"
              icon="play"
              label={t("xfer.start")}
              loading={m.planning()}
              disabled={!canStart(m)}
              onPress={() => requestStart(m)}
            />
          }
        >
          <Btn testID="xfer-cancel" small icon="square" label={t("xfer.cancel")} onPress={() => cancel(m)} />
        </If>
      </View>
      <View class="flex-row flex-wrap items-center gap-5">
        <SwitchField
          testID="xfer-indexes"
          checked={m.includeIndexes()}
          label={t("xfer.include_indexes")}
          onChange={(v) => setFlag(m, m.includeIndexes, v)}
        />
        <SwitchField
          testID="xfer-fks"
          checked={m.includeForeignKeys()}
          label={t("xfer.include_fks")}
          onChange={(v) => setFlag(m, m.includeForeignKeys, v)}
        />
        <SwitchField
          testID="xfer-stop-on-error"
          checked={m.stopOnError()}
          label={t("xfer.stop_on_error")}
          onChange={(v) => setFlag(m, m.stopOnError, v)}
        />
      </View>
      <If when={plan()?.blocked}>{(b) => <ErrorText testID="xfer-blocked" text={b()} />}</If>
      <If when={m.planError()}>{(e) => <ErrorText text={e()} />}</If>
      <If when={m.error()}>{(e) => <ErrorText testID="xfer-error" text={e()} />}</If>
    </View>
  );
}

/** 表清单里一行的状态:执行中 / 完成后显示进度,否则显示规划出的动作。 */
function TableState(props: { m: TransferModel; table: string }) {
  const prog = () => props.m.progress()?.tables.find((x) => x.source === props.table);
  const plan = () => props.m.plan()?.tables.find((x) => x.source === props.table);
  return (
    <If
      when={prog()}
      else={
        <If when={plan()}>
          {(p) => (
            <If
              when={!p().error}
              else={<Icon name="circle-alert" size={13} color="negative" />}
            >
              <Text class={`${FS.xs} text-muted-foreground`}>
                {t(`xfer.action_${p().action}`)}
                {p().estRows !== null ? ` · ${t("xfer.rows_est", { n: fmt(p().estRows!) })}` : ""}
              </Text>
              <If when={p().warnings.length > 0}>
                <Icon name="triangle-alert" size={13} color="warning" />
              </If>
            </If>
          )}
        </If>
      }
    >
      {(x) => (
        <>
          <Text class={`${FS.xs} ${MONO} text-muted-foreground`}>
            {x().total !== null && x().status === "running"
              ? `${fmt(x().rows)} / ${fmt(x().total!)}`
              : t("xfer.rows", { n: fmt(x().rows) })}
          </Text>
          <View testID={`xfer-status:${props.table}`} accessibilityLabel={t(`xfer.status_${x().status}`)}>
            <Icon name={STATUS_ICON[x().status].icon} size={13} color={STATUS_ICON[x().status].color} />
          </View>
        </>
      )}
    </If>
  );
}

/** 左栏:勾选要迁移的表。 */
function TableList(props: { m: TransferModel }) {
  const m = props.m;
  const visible = () => visibleTables(m);
  const allOn = () => visible().length > 0 && visible().every((x) => m.selected().includes(x));
  return (
    // 宽窗口 320;窄窗口(最小 900)按比例让出位置给列映射,不低于 200
    <View class="shrink-0 border-r border-border" style={{ width: "32%", maxWidth: 320, minWidth: 200 }}>
      <View class="shrink-0 gap-2 border-b border-border px-3 py-2">
        <SearchField testID="xfer-search" value={m.search()} onChange={(v) => m.search.set(v)} placeholder={t("xfer.search")} clearable />
        <View class="flex-row items-center gap-2">
          <CheckBox testID="xfer-all" checked={allOn()} label={t("xfer.select_all")} onChange={(v) => !m.running() && toggleVisible(m, v)} />
          <Text class={`${FS.xs} text-muted-foreground flex-1`}>
            {t("xfer.selected", { n: m.selected().length, total: sourceTables(m).length })}
          </Text>
        </View>
      </View>
      <Scroll class="min-h-0 flex-1">
        <Each of={visible()} key={(x) => x}>
          {(name) => (
            <View
              testID={`xfer-table:${name()}`}
              role="button"
              onPress={() => m.focus.set(name())}
              class="h-9 flex-row items-center gap-2 border-b border-border px-3 hover:bg-list-hover"
              classList={{ "bg-selection": m.focus() === name() }}
            >
              <CheckBox
                testID={`xfer-check:${name()}`}
                checked={m.selected().includes(name())}
                label={name()}
                onChange={(v) => !m.running() && toggleTable(m, name(), v)}
              />
              <Icon name="table" size={13} color="data" />
              <Text class={`${FS.sm} text-foreground flex-1 line-clamp-1`}>{name()}</Text>
              <If when={m.selected().includes(name())}>
                <TableState m={m} table={name()} />
              </If>
            </View>
          )}
        </Each>
      </Scroll>
    </View>
  );
}

function ColumnRow(props: { m: TransferModel; table: TransferTablePlan; col: TransferColumnPlan }) {
  const c = () => props.col;
  const draft = signal(props.col.targetType);
  const commit = () => setColumnType(props.m, props.table.source, c().name, draft(), c().mappedType);
  const notes = () =>
    [
      props.table.pk.includes(c().name) ? t("xfer.col_pk") : "",
      c().autoInc ? t("xfer.col_auto_inc") : "",
      c().notNull ? "NOT NULL" : "",
      c().default !== null ? `DEFAULT ${c().default}` : "",
    ]
      .filter(Boolean)
      .join(" · ");
  return (
    <View testID={`xfer-col:${c().name}`} class="h-9 flex-row items-center gap-3 border-b border-border px-4" classList={{ "opacity-50": c().skipped }}>
      <Text class={`${FS.sm} ${MONO} text-foreground w-[180px] line-clamp-1`}>{c().name}</Text>
      <Text class={`${FS.sm} ${MONO} text-muted-foreground w-[180px] line-clamp-1`}>{c().sourceType}</Text>
      <Icon name="chevron-right" size={12} />
      <If
        when={!c().skipped}
        else={<Text class={`${FS.xs} text-muted-foreground w-[200px]`}>{t("xfer.col_skipped")}</Text>}
      >
        <TextField
          testID={`xfer-type:${c().name}`}
          mono
          class="h-7 w-[200px]"
          value={draft()}
          placeholder={c().mappedType}
          accessibilityLabel={t("xfer.col_target_type")}
          disabled={props.m.running() || props.table.action === "append"}
          onChange={({ value }) => draft.set(value)}
          onSubmit={commit}
          onBlur={commit}
        />
      </If>
      <If when={c().targetType !== c().mappedType}>
        <Text class={`${FS.xs} text-warning`}>{t("xfer.col_overridden", { mapped: c().mappedType })}</Text>
      </If>
      <Text class={`${FS.xs} text-muted-foreground flex-1 line-clamp-1`}>{notes()}</Text>
    </View>
  );
}

/** 右栏上半:选中表的目标名、提示与列映射。 */
function TableDetail(props: { m: TransferModel; p: TransferTablePlan }) {
  const m = props.m;
  const p = () => props.p;
  const name = signal(props.p.target);
  const commit = () => setRename(m, p().source, name());
  return (
    <View class="min-h-0 flex-[3]">
      <View class="shrink-0 gap-2 px-4 py-3">
        <View class="flex-row flex-wrap items-center gap-2">
          <Text class={`${FS.sm} ${MONO} font-bold text-foreground`}>{p().source}</Text>
          <Icon name="chevron-right" size={12} />
          <TextField
            testID="xfer-rename"
            mono
            class="h-7 w-[220px]"
            value={name()}
            disabled={m.running()}
            accessibilityLabel={t("xfer.target_table")}
            onChange={({ value }) => name.set(value)}
            onSubmit={commit}
            onBlur={commit}
          />
          <Text testID="xfer-action" class={`${FS.xs} font-bold`} classList={{ "text-negative": p().action === "recreate", "text-foreground": p().action !== "recreate" }}>
            {t(`xfer.action_${p().action}`)}
          </Text>
          <If when={p().estRows !== null}>
            <Text class={`${FS.xs} text-muted-foreground`}>{t("xfer.rows_est", { n: fmt(p().estRows ?? 0) })}</Text>
          </If>
        </View>
        <If when={p().error}>{(e) => <ErrorText testID="xfer-table-error" text={e()} />}</If>
        <Each of={p().warnings}>
          {(w) => (
            <View class="flex-row items-start gap-1.5">
              <Icon name="triangle-alert" size={13} color="warning" />
              <Text testID="xfer-warning" class={`${FS.xs} text-warning flex-1`}>{w()}</Text>
            </View>
          )}
        </Each>
      </View>
      {/* 列映射的列宽是固定的:放不下时(窄窗口)表头和行一起横向滚动 */}
      <Scroll horizontal class="min-h-0 flex-1" contentStyle={{ flexGrow: 1, minWidth: 720 }} testID="xfer-columns">
        <View class="h-8 shrink-0 flex-row items-center gap-3 border-y border-border bg-panel px-4">
          <Text class={`${FS.xs} font-bold text-muted-foreground w-[180px]`}>{t("xfer.col_name")}</Text>
          <Text class={`${FS.xs} font-bold text-muted-foreground w-[180px]`}>{t("xfer.col_source_type")}</Text>
          <View class="w-3" />
          <Text class={`${FS.xs} font-bold text-muted-foreground w-[200px]`}>{t("xfer.col_target_type")}</Text>
        </View>
        <Scroll class="min-h-0 flex-1">
          <Each of={p().columns} key={(c) => `${c.name}\u0000${c.targetType}`}>
            {(c) => <ColumnRow m={m} table={p()} col={c()} />}
          </Each>
        </Scroll>
      </Scroll>
    </View>
  );
}

/** 进度 / 结果汇总。 */
function Summary(props: { m: TransferModel }) {
  const p = () => props.m.progress();
  return (
    <If when={p()}>
      {(x) => (
        <View class="shrink-0 gap-1 border-b border-border px-5 py-2">
          <Text testID="xfer-summary" class={`${FS.sm} text-foreground`}>
            {x().done
              ? t("xfer.summary_done", { ...counts(x()), secs: seconds(x().ms) })
              : t("xfer.summary_running", {
                  table: x().current !== null ? x().tables[x().current!]?.source ?? "" : "",
                  n: x().tables.filter((y) => y.status === "done").length,
                  total: x().tables.length,
                })}
          </Text>
          <Each of={x().tables.filter((y) => y.error)}>
            {(y) => (
              <ErrorText size="xs" text={`${y().source}: ${y().error}`} />
            )}
          </Each>
          <Each of={x().fkErrors}>{(e) => <ErrorText size="xs" text={e()} />}</Each>
        </View>
      )}
    </If>
  );
}

function ConfirmStart(props: { m: TransferModel }) {
  const m = props.m;
  const plan = () => m.plan();
  const target = () => (m.targetConn() ? conns.get(m.targetConn()!) : undefined);
  const recreated = () => plan()?.tables.filter((x) => x.action === "recreate" && !x.error).map((x) => x.target) ?? [];
  return (
    <ConfirmFrame
      open={m.confirmOpen()}
      onClose={() => m.confirmOpen.set(false)}
      title={t("xfer.confirm_title")}
      icon="triangle-alert"
      iconColor="warning"
      testID="xfer-confirm"
      cancelLabel={t("xfer.confirm_cancel")}
      confirmLabel={t("xfer.confirm_ok")}
      confirmTestID="xfer-confirm-ok"
      confirmVariant={recreated().length > 0 ? "danger" : "primary"}
      onConfirm={() => void start(m, true)}
    >
      <View class="flex-row items-center gap-2">
        <Text class={`${FS.sm} text-foreground`}>{t("xfer.confirm_target", { name: target() ? connLabel(target()!) : "" })}</Text>
        <If when={target()}>{(c) => <EnvBadge env={c().env} />}</If>
      </View>
      <Text class={`${FS.sm} text-foreground`}>
        {t("xfer.confirm_tables", { n: plan()?.tables.filter((x) => !x.error).length ?? 0 })}
      </Text>
      <If when={recreated().length > 0}>
        <Text testID="xfer-confirm-recreate" class={`${FS.sm} text-negative`}>
          {t("xfer.confirm_recreate", { tables: recreated().join(", ") })}
        </Text>
      </If>
    </ConfirmFrame>
  );
}

export function Transfer(props: { m: TransferModel }) {
  const m = props.m;
  const detail = () => focusedPlan(m);
  return (
    <View testID="transfer" class="min-h-0 flex-1 bg-background">
      {/* 顶部设置栏(含「开始」)固定;下面是滚动区:窗口够高时铺满视口(flexGrow),
          矮窗口(900×600)下主区至少 MAIN_MIN_H 高、整体可滚,列映射行不会落到窗口外 */}
      <Setup m={m} />
      <Scroll class="min-h-0 flex-1" contentStyle={{ flexGrow: 1 }} testID="xfer-body">
        <Summary m={m} />
        <View class="flex-1 flex-row" style={{ minHeight: MAIN_MIN_H }}>
          <TableList m={m} />
          <View class="min-h-0 flex-1">
            <If
              when={detail()}
              else={
                <View class="flex-[3] items-center justify-center p-6">
                  <Hint>{m.selected().length === 0 ? t("xfer.empty") : m.planning() ? t("xfer.planning") : t("xfer.pick_table")}</Hint>
                </View>
              }
            >
              {/* 换表或目标名变了就重建(输入框的草稿从新值开始) */}
              <Each of={detail() ? [detail()!] : []} key={(x) => `${x.source}\u0000${x.target}`}>
                {(p) => <TableDetail m={m} p={p()} />}
              </Each>
            </If>
            <View class="min-h-0 flex-[2] border-t border-border">
              <View class="h-9 shrink-0 flex-row items-center border-b border-border px-3">
                <SectionLabel class="flex-1">{t("xfer.script")}</SectionLabel>
              </View>
              <Editor testID="xfer-sql" class="flex-1 bg-editor" value={m.plan()?.sql ?? ""} readOnly language="sql" fontSize={13} softWrap />
            </View>
          </View>
        </View>
      </Scroll>
      <ConfirmStart m={m} />
    </View>
  );
}
