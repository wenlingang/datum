// 破坏性语句执行前的审查弹窗:逐条列出命中(风险等级 + 语句 + 影响范围预估),
// 标明目标连接与数据库,点「仍要执行」放行。所有编辑器执行入口共用。对应 GPUI 版 dialogs/risk.rs。

import { Clipboard, Scroll, Text, View } from "nsh";
import { Button, Editor } from "nsh/base";
import { t } from "nsh/i18n";
import { impactRowsText, tDyn } from "../lib/i18n";
import type { AlterAlgorithm, AlterAssessment, AlterOpVerdict, AlterRisk, Env } from "../lib/types";
import { conns } from "../store/conns";
import { toast } from "../store/toast";
import { Btn, EnvBadge, Icon } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import type { AlterState, ImpactState, RiskGate, TabModel } from "./model";
import { formatBytes } from "./RedisInsight";
import { DialogFrame } from "../dialogs/controls";

/** 预览表格最多显示的列数(其余列折叠,避免弹窗被宽表撑开)。 */
const PREVIEW_COLS = 6;

/** 影响范围:行数一句话 + 前几行预览。 */
function Impact(props: { s: ImpactState | undefined }) {
  const s = () => props.s;
  const line = () => {
    const v = s();
    if (!v || v.state === "loading") return t("risk.impact_loading");
    if (v.state === "none") return t("risk.impact_none");
    if (v.state === "error") return t("risk.impact_failed", { error: v.error });
    const n = v.impact.count.toLocaleString();
    if (v.impact.count === 0) return v.impact.wholeTable ? t("risk.impact_table_empty") : t("risk.impact_zero");
    return v.impact.wholeTable ? t("risk.impact_table", { count: n }) : impactRowsText(v.impact);
  };
  const ok = () => {
    const v = s();
    return v?.state === "ok" ? v.impact : null;
  };
  const cols = () => (ok()?.columns ?? []).slice(0, PREVIEW_COLS);
  const hidden = () => Math.max(0, (ok()?.columns.length ?? 0) - PREVIEW_COLS);
  return (
    <View testID="risk-impact" class="gap-1.5 border-t border-border bg-background px-2.5 py-2">
      <View class="flex-row items-center gap-1.5">
        <Icon
          name={s()?.state === "loading" ? "loader-circle" : s()?.state === "ok" ? "table" : "info"}
          size={12}
          color={s()?.state === "error" ? "negative" : "muted-foreground"}
        />
        <Text
          class={`${FS.xs} min-w-0 flex-1`}
          classList={{
            "font-bold text-foreground": s()?.state === "ok" && (ok()?.count ?? 0) > 0,
            "text-negative": s()?.state === "error",
            "text-muted-foreground": s()?.state !== "error" && !((ok()?.count ?? 0) > 0),
          }}
        >
          {line()}
        </Text>
      </View>
      <If when={(ok()?.rows.length ?? 0) > 0}>
        {/* 只横向滚动:预览至多 10 行,不限高(限高会把末尾几行切成半截),纵向交给外层滚动 */}
        <Scroll horizontal>
          <View class="gap-0.5">
            <View class="flex-row gap-3">
              <Each of={cols()}>
                {(c) => (
                  <Text class={`${FS.xs} ${MONO} w-[110px] font-bold text-muted-foreground line-clamp-1`}>{c()}</Text>
                )}
              </Each>
              <If when={hidden() > 0}>
                <Text class={`${FS.xs} text-fg-faint`}>{t("risk.impact_more_cols", { count: hidden() })}</Text>
              </If>
            </View>
            <Each of={ok()?.rows ?? []}>
              {(r) => (
                <View class="flex-row gap-3">
                  <Each of={cols()}>
                    {(_, ci) => (
                      <Text class={`${FS.xs} ${MONO} w-[110px] text-foreground line-clamp-1`}>
                        {r()[ci()] ?? "NULL"}
                      </Text>
                    )}
                  </Each>
                </View>
              )}
            </Each>
          </View>
        </Scroll>
        <If when={(ok()?.count ?? 0) > (ok()?.rows.length ?? 0)}>
          <Text class={`${FS.xs} text-fg-faint`}>
            {t("risk.impact_preview_of", { shown: ok()?.rows.length ?? 0, count: ok()?.count.toLocaleString() ?? "" })}
          </Text>
        </If>
      </If>
    </View>
  );
}

const ALGORITHM: Record<AlterAlgorithm, string> = { instant: "INSTANT", inplace: "INPLACE", copy: "COPY" };

/** 风险档位的底色(主题 token)。 */
const RISK_BG: Record<AlterRisk, string> = {
  low: "bg-success",
  medium: "bg-warning",
  high: "bg-destructive",
  unknown: "bg-muted-foreground",
};

const RISK_FG: Record<AlterRisk, string> = {
  low: "text-success-foreground",
  medium: "text-warning-foreground",
  high: "text-destructive-foreground",
  unknown: "text-background",
};

/** 估算行数只给两位有效数字:TABLE_ROWS 本来就是估计值,精确到个位反而误导。 */
function approxRows(n: number): string {
  if (n < 10000) return n.toLocaleString();
  const p = 10 ** (Math.floor(Math.log10(n)) - 1);
  return (Math.round(n / p) * p).toLocaleString();
}

/** 整条语句的结论:算法 · 是否重建 · 是否阻塞写入。 */
function summary(a: AlterAssessment): string {
  if (a.fails) return t("risk.alter_summary_fails", { requested: a.requested ?? "" });
  if (!a.algorithm) return t("risk.alter_summary_unknown");
  const parts = [ALGORITHM[a.algorithm]];
  if (a.rebuild !== null) parts.push(a.rebuild ? t("risk.alter_rebuild") : t("risk.alter_no_rebuild"));
  if (a.blocksWrites !== null) parts.push(a.blocksWrites ? t("risk.alter_blocks_writes") : t("risk.alter_online"));
  return parts.join(" · ");
}

/** 表大小与耗时量级(都是估计)。 */
function sizeLine(a: AlterAssessment): string {
  const parts = [a.server];
  if (a.rows !== null) parts.push(t("risk.alter_rows", { count: approxRows(a.rows) }));
  if (a.bytes !== null) parts.push(formatBytes(a.bytes));
  return parts.join(" · ");
}

function durationLine(a: AlterAssessment): string | null {
  if (!a.duration || !a.algorithm) return null;
  return tDyn(`risk.alter_duration.${a.duration}`, { algorithm: ALGORITHM[a.algorithm] });
}

/** 一个子操作:算法标签 + 子句 + 依据。 */
function OpRow(props: { op: AlterOpVerdict }) {
  const o = () => props.op;
  const detail = () => {
    const what = tDyn(`risk.alter_op.${o().op}`) + (o().target ? ` ${o().target}` : "");
    return o().note ? `${what} — ${tDyn(`risk.alter_note.${o().note}`)}` : what;
  };
  return (
    <View class="flex-row items-start gap-2">
      <View
        class="mt-0.5 w-[58px] items-center rounded-(--radius) border px-1"
        classList={{
          "border-success": o().algorithm === "instant",
          "border-warning": o().algorithm === "inplace",
          "border-destructive": o().algorithm === "copy",
          "border-border": o().algorithm === null,
        }}
      >
        <Text
          class={`${FS.xs} font-bold`}
          classList={{
            "text-success": o().algorithm === "instant",
            "text-warning": o().algorithm === "inplace",
            "text-destructive": o().algorithm === "copy",
            "text-muted-foreground": o().algorithm === null,
          }}
        >
          {o().algorithm ? ALGORITHM[o().algorithm!] : "?"}
        </Text>
      </View>
      <View class="min-w-0 flex-1 gap-0.5">
        <Text class={`${FS.xs} ${MONO} text-foreground line-clamp-1`}>{o().clause}</Text>
        <Text class={`${FS.xs} text-muted-foreground`}>{detail()}</Text>
      </View>
      <If when={o().concurrentDml === false}>
        <Icon name="lock" size={12} color="destructive" class="mt-0.5" />
      </If>
    </View>
  );
}

/** 改表结构的风险评估:每个子操作的判定、整体结论、表大小与耗时量级、建议。 */
function Alter(props: { s: AlterState | undefined }) {
  const s = () => props.s;
  const ok = () => {
    const v = s();
    return v?.state === "ok" ? v.assessment : null;
  };
  const copyGuarded = async (text: string) => {
    await Clipboard.writeText(text);
    toast.info(t("risk.alter_copied"));
  };
  return (
    <View testID="risk-alter" class="gap-2 border-t border-border bg-background px-2.5 py-2">
      <If when={s()?.state !== "ok"}>
        <View class="flex-row items-center gap-1.5">
          <Icon
            name={s()?.state === "loading" || !s() ? "loader-circle" : "info"}
            size={12}
            color={s()?.state === "error" ? "negative" : "muted-foreground"}
          />
          <Text
            class={`${FS.xs} min-w-0 flex-1`}
            classList={{ "text-negative": s()?.state === "error", "text-muted-foreground": s()?.state !== "error" }}
          >
            {(() => {
              const v = s();
              if (!v || v.state === "loading") return t("risk.alter_loading");
              if (v.state === "error") return t("risk.alter_failed", { error: v.error });
              return t("risk.alter_none");
            })()}
          </Text>
        </View>
      </If>
      <If when={ok()}>
        {(a) => (
          <View class="gap-2">
            <View class="flex-row items-center gap-2">
              <View testID="risk-alter-risk" class={`rounded-full px-2 ${RISK_BG[a().risk]}`}>
                <Text class={`font-bold ${RISK_FG[a().risk]} ${FS.xs}`}>
                  {t(`risk.alter_risk.${a().risk}`)}
                </Text>
              </View>
              <Text class={`${FS.xs} min-w-0 flex-1 font-bold text-foreground`}>{summary(a())}</Text>
            </View>
            <View class="gap-0.5">
              <Text class={`${FS.xs} text-muted-foreground`}>{sizeLine(a())}</Text>
              <If when={durationLine(a())}>{(d) => <Text class={`${FS.xs} text-muted-foreground`}>{d()}</Text>}</If>
              <Each of={a().notes}>
                {(n) => <Text class={`${FS.xs} text-muted-foreground`}>{tDyn(`risk.alter_note.${n()}`)}</Text>}
              </Each>
            </View>
            <View class="gap-1.5">
              <Each of={a().ops}>{(o) => <OpRow op={o()} />}</Each>
            </View>
            <If when={a().fails}>
              {(f) => <Text class={`${FS.xs} text-muted-foreground`}>{tDyn(`risk.alter_fails.${f()}`)}</Text>}
            </If>
            <If when={a().suggestOsc}>
              <View class="flex-row items-start gap-1.5">
                <Icon name="triangle-alert" size={12} color="negative" class="mt-0.5" />
                <Text class={`${FS.xs} min-w-0 flex-1 text-negative`}>{t("risk.alter_suggest_osc")}</Text>
              </View>
            </If>
            <If when={a().risk !== "low" ? a().guarded : null}>
              {(g) => (
                <View class="gap-1">
                  <View class="flex-row items-center gap-2">
                    <Text class={`${FS.xs} min-w-0 flex-1 text-muted-foreground`}>{t("risk.alter_guarded")}</Text>
                    <Button
                      testID="risk-alter-copy"
                      onPress={() => void copyGuarded(g())}
                      class="h-6 flex-row items-center gap-1 rounded-(--radius) border border-input px-2 hover:bg-list-hover"
                    >
                      <Icon name="copy" size={11} />
                      <Text class={`${FS.xs} text-foreground`}>{t("risk.alter_copy")}</Text>
                    </Button>
                  </View>
                  <Text class={`${FS.xs} ${MONO} rounded-(--radius) bg-editor px-2 py-1 text-foreground`}>{g()}</Text>
                </View>
              )}
            </If>
            <Text class={`${FS.xs} text-fg-faint`}>{t("risk.alter_mdl")}</Text>
          </View>
        )}
      </If>
    </View>
  );
}

/** 有高危语句:标题说「破坏性」、确认按钮用红色;只需核对的(如 prod 上带 WHERE 的 UPDATE)降一档。 */
const isDanger = (g: RiskGate) => g.findings.some((f) => f.level === "danger");

/** 只有单表 UPDATE / DELETE 能生成撤销(执行时才知道能不能);其余写法(DROP、TRUNCATE、改表结构、INSERT、
 *  Redis 命令……)一定撤销不了。 */
const MAYBE_UNDOABLE = /^\s*(update|delete)\b/i;

/** 底部提示:`undoable` 为调用方确知的结果;不给时按语句判断——一定撤销不了才说「不可撤销」,
 *  可能撤销得了(执行时再生成)就只提醒核对目标。 */
function irreversible(g: RiskGate, undoable: boolean | undefined): boolean {
  if (undoable !== undefined) return !undoable;
  return !g.relational || !g.findings.every((f) => !f.schemaChange && MAYBE_UNDOABLE.test(f.sql));
}

/** 影响行数 / 改表评估还在预估:确认按钮转圈,预估完再放行。 */
function estimating(g: RiskGate): boolean {
  const impacts = g.relational && !g.noImpact && g.impacts().some((s) => s.state === "loading");
  return impacts || g.alters().some((s) => s.state === "loading");
}

/** 在哪儿执行:连接名 + 环境徽章 + 库名,正文色,放在标题下第一行。 */
function Target(props: { gate: RiskGate; env: Env | null }) {
  const g = props.gate;
  return (
    <View testID="risk-target" class="flex-row flex-wrap items-center gap-1.5">
      <If when={g.targetLabel}>
        <Text class={`${FS.sm} font-medium text-foreground`}>{g.targetLabel}</Text>
      </If>
      <If when={props.env}>{(env) => <EnvBadge env={env()} />}</If>
      <If when={g.database}>
        {(db) => (
          <>
            <If when={g.targetLabel || props.env}>
              <Text class={`${FS.sm} text-fg-faint`}>/</Text>
            </If>
            <Text class={`${FS.sm} ${MONO} min-w-0 shrink text-foreground line-clamp-1`}>{db()}</Text>
          </>
        )}
      </If>
    </View>
  );
}

function Body(props: { gate: RiskGate; env: Env | null; undoable?: boolean }) {
  const g = props.gate;
  const count = g.findings.length;
  return (
    <View class="min-h-0 shrink gap-3">
      <View class="gap-1.5">
        <Target gate={g} env={props.env} />
        <Text class={`${FS.sm} text-muted-foreground`}>
          {t(isDanger(g) ? "risk.list_danger" : "risk.list_review", { count })}
        </Text>
        <If when={g.note}>{(n) => <Text class={`${FS.xs} text-muted-foreground`}>{n()}</Text>}</If>
      </View>
      <Scroll class="min-h-0 shrink" style={{ maxHeight: 460 }} contentClass="gap-2">
        <Each of={g.findings}>
          {(f, i) => (
            <View class="overflow-hidden rounded-(--radius) border border-border">
              {/* 等级与类型放在语句上方,不压住 SQL 末尾 */}
              <View class="flex-row border-b border-border bg-background px-2 py-1">
                <View
                  class="flex-row gap-1.5 self-start rounded-full px-2"
                  classList={{ "bg-destructive": f().level === "danger", "bg-warning": f().level !== "danger" }}
                >
                  {/* 徽章文字色跟底色配对:warning 底(暗色下是亮黄)用 warning-foreground,不能用白字 */}
                  <Text
                    class={`font-bold ${FS.xs}`}
                    classList={{ "text-destructive-foreground": f().level === "danger", "text-warning-foreground": f().level !== "danger" }}
                  >
                    {f().level === "danger" ? t("risk.danger") : t("risk.warning")}
                  </Text>
                  <Text
                    class={FS.xs}
                    classList={{ "text-destructive-foreground": f().level === "danger", "text-warning-foreground": f().level !== "danger" }}
                  >
                    {f().kind}
                  </Text>
                </View>
              </View>
              <Editor
                class="bg-editor"
                style={{ height: Math.min(8, Math.max(1, f().sql.split("\n").length)) * 20 + 16 }}
                value={f().sql}
                readOnly
                lineNumbers={false}
                folding={false}
                softWrap
                activeLine={false}
                language={g.relational ? "sql" : "text"}
                fontSize={13}
              />
              <If when={f().schemaChange}>
                <Alter s={g.alters()[i()]} />
              </If>
              <If when={g.relational && !f().schemaChange && !g.noImpact}>
                <Impact s={g.impacts()[i()]} />
              </If>
            </View>
          )}
        </Each>
        <If
          when={irreversible(g, props.undoable)}
          else={<Text class={`${FS.xs} text-muted-foreground`}>{t("risk.check_target")}</Text>}
        >
          <View class="flex-row items-center gap-1.5">
            <Icon name="triangle-alert" size={13} color="negative" />
            <Text class={`${FS.xs} font-bold text-negative`}>{t("risk.irreversible")}</Text>
          </View>
        </If>
      </Scroll>
    </View>
  );
}

/**
 * 风险审查弹窗:`gate` 非空时显示。编辑器之外的执行入口(如 SQLite 改表结构)也用它。
 * 可选:`connId` / `env` 让第一行带上环境徽章(都不给则不显示徽章);`undoable` 为调用方确知能否撤销
 * (不给按语句判断);`title` / `confirmLabel` 覆盖默认的标题与按钮文案。
 */
export function RiskGateDialog(props: {
  gate: RiskGate | null;
  onCancel: () => void;
  onConfirm: () => void;
  connId?: string | null;
  env?: Env | null;
  undoable?: boolean;
  title?: string;
  confirmLabel?: string;
}) {
  const danger = () => (props.gate ? isDanger(props.gate) : true);
  const env = () => props.env ?? conns.get(props.connId)?.env ?? null;
  return (
    <DialogFrame
      role="alertdialog"
      testID="risk-dialog"
      open={props.gate !== null}
      onClose={props.onCancel}
      title={props.title ?? (danger() ? t("risk.title") : t("risk.title_review"))}
      width={560}
      icon="triangle-alert"
      iconColor={danger() ? "destructive" : "warning"}
    >
      <View class="min-h-0 shrink gap-3">
        <If when={props.gate}>{(g) => <Body gate={g()} env={env()} undoable={props.undoable} />}</If>
      </View>
      <View class="flex-row justify-end gap-2">
        <Btn variant="outline" label={t("risk.cancel")} onPress={props.onCancel} testID="risk-cancel" />
        <Btn
          variant={danger() ? "danger" : "primary"}
          label={props.confirmLabel ?? t("risk.confirm")}
          loading={props.gate ? estimating(props.gate) : false}
          onPress={props.onConfirm}
          testID="risk-confirm"
        />
      </View>
    </DialogFrame>
  );
}

/** 风险审查弹窗宿主:模型的 `risk` 非空时显示。 */
export function RiskDialog(props: { m: TabModel }) {
  const m = props.m;
  const cancel = () => m.risk.set(null);
  const confirm = () => {
    const gate = m.risk();
    m.risk.set(null);
    gate?.onConfirm();
  };
  return <RiskGateDialog gate={m.risk()} onCancel={cancel} onConfirm={confirm} connId={m.connId} />;
}
