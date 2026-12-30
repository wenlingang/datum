// Redis 分析 tab:概览(INFO)、整库扫描(最大的 key、前缀占用、TTL / 类型分布、热 key)与慢日志。
// 扫描在 core 后台进行,这里轮询进度;离开 tab 不取消(回来接着看),「取消」按钮才中止。

import { cleanup, effect, type JSX, Scroll, signal, Text, untracked, View } from "nsh";
import { Dialog, Progress } from "nsh/base";
import { t } from "nsh/i18n";
import { db, errorText } from "../lib/native";
import type {
  KeyDetail,
  RedisGroupStat,
  RedisKeyStat,
  RedisKeyValue,
  RedisOverview,
  RedisReport,
  RedisSlowEntry,
} from "../lib/types";
import { conns, reportError } from "../store/conns";
import { recordWrite } from "../store/journal";
import { toast } from "../store/toast";
import { Btn, Hint, Icon, IconButton, SectionLabel, Loading } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import { openTable } from "./index";
import { ErrorText } from "../ui/error";
import { RedisKeyEditor } from "./RedisKeyEditor";
import { ConfirmFrame, dialogMaxHeight } from "../dialogs/controls";

type Load<T> = { state: "loading" } | { state: "ok"; value: T } | { state: "error"; error: string };

/** 按加载状态显示:加载中 / 出错 / 内容。 */
function Loaded<T>(props: { load: Load<T>; error?: (e: string) => string; children: (v: T) => JSX.Element }) {
  const err = () => {
    const l = props.load;
    return l.state === "error" ? l.error : "";
  };
  return (
    <If
      when={props.load.state === "ok"}
      else={
        <If when={props.load.state === "error"} else={<Loading label={t("rinsight.loading")} />}>
          <ErrorText text={props.error ? props.error(err()) : err()} />
        </If>
      }
    >
      {props.children((props.load as { value: T }).value)}
    </If>
  );
}

/** 轮询扫描进度的间隔。 */
const POLL_MS = 300;

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 100 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`;
}

export function formatTtl(ms: number): string {
  if (ms < 0) return t("rinsight.ttl_never");
  const s = Math.round(ms / 1000);
  if (s < 60) return t("rinsight.ttl_s", { n: s });
  if (s < 3600) return t("rinsight.ttl_m", { n: Math.round(s / 60) });
  if (s < 86400) return t("rinsight.ttl_h", { n: Math.round(s / 3600) });
  return t("rinsight.ttl_d", { n: Math.round(s / 86400) });
}

const pct = (part: number, whole: number) => (whole > 0 ? Math.round((part / whole) * 1000) / 10 : 0);

function Card(props: { label: string; value: string; testID?: string }) {
  return (
    <View testID={props.testID} class="min-w-[150px] flex-1 gap-1 rounded-(--radius) border border-border bg-panel px-3 py-2">
      <Text class={`${FS.xs} text-muted-foreground`}>{props.label}</Text>
      <Text class={`${FS.base} font-bold text-foreground`}>{props.value}</Text>
    </View>
  );
}

function Section(props: { title: string; children: JSX.Element; right?: JSX.Element }) {
  return (
    <View class="gap-2">
      <View class="flex-row items-center gap-2">
        <SectionLabel class="flex-1">{props.title}</SectionLabel>
        {props.right}
      </View>
      {props.children}
    </View>
  );
}

/** 一行:名称 + 数值 + 占比条。 */
function BarRow(props: { name: string; detail: string; share: number; mono?: boolean }) {
  return (
    <View class="gap-1">
      <View class="flex-row items-center gap-3">
        <Text class={`${FS.sm} ${props.mono ? MONO : ""} min-w-0 flex-1 text-foreground line-clamp-1`}>{props.name}</Text>
        <Text class={`${FS.xs} ${MONO} text-muted-foreground`}>{props.detail}</Text>
      </View>
      <View class="h-1 rounded-full bg-raised">
        <View class="h-1 rounded-full bg-primary" style={{ width: `${Math.max(0.5, Math.min(100, props.share))}%` }} />
      </View>
    </View>
  );
}

function Overview(props: { o: RedisOverview }) {
  const o = props.o;
  const dash = (v: string | null | undefined) => (v === null || v === undefined || v === "" ? "—" : v);
  const maxMem = () => (o.maxMemory === "0B" || o.maxMemory === null ? t("rinsight.unlimited") : o.maxMemory);
  return (
    <View class="flex-row flex-wrap gap-2">
      <Card testID="ri-used-memory" label={t("rinsight.used_memory")} value={dash(o.usedMemory)} />
      <Card label={t("rinsight.peak_memory")} value={dash(o.usedMemoryPeak)} />
      <Card label={t("rinsight.max_memory")} value={`${maxMem()} · ${dash(o.maxMemoryPolicy)}`} />
      <Card label={t("rinsight.fragmentation")} value={dash(o.fragmentationRatio)} />
      <Card label={t("rinsight.hit_rate")} value={o.hitRate === null ? "—" : `${o.hitRate}%`} />
      <Card
        testID="ri-keys"
        label={t("rinsight.keys")}
        value={t("rinsight.keys_value", { keys: (o.keys ?? 0).toLocaleString(), expires: (o.expires ?? 0).toLocaleString() })}
      />
      <Card label={t("rinsight.clients")} value={dash(o.connectedClients)} />
      <Card label={t("rinsight.evicted")} value={dash(o.evictedKeys)} />
    </View>
  );
}

function KeyTable(props: {
  connId: string;
  keys: RedisKeyStat[];
  metric: "bytes" | "freq";
  testID: string;
  onView: (k: RedisKeyStat) => void;
  onDelete: (k: RedisKeyStat) => void;
}) {
  const cluster = () => props.keys.some((k) => k.node);
  return (
    <View testID={props.testID} class="rounded-(--radius) border border-border">
      <View class="flex-row gap-3 border-b border-border bg-panel px-3 py-1.5">
        <SectionLabel class="flex-1">key</SectionLabel>
        <If when={cluster()}>
          <SectionLabel class="w-[130px]">node</SectionLabel>
        </If>
        <SectionLabel class="w-[70px]">{t("rinsight.col_type")}</SectionLabel>
        <SectionLabel class="w-[90px] text-right">
          {props.metric === "bytes" ? t("rinsight.col_memory") : t("rinsight.col_freq")}
        </SectionLabel>
        <SectionLabel class="w-[90px] text-right">TTL</SectionLabel>
        <View class="w-[28px]" />
      </View>
      <Each of={props.keys} key={(k) => `${k.node ?? ""}\u0000${k.key}`}>
        {(k) => (
          <View
            class="flex-row items-center gap-3 px-3 py-0.5 hover:bg-list-hover"
            onPress={() => props.onView(k())}
            role="button"
            accessibilityLabel={k().key}
            accessibilityHint={t("rinsight.view_key_hint")}
          >
            <Text class={`${FS.sm} ${MONO} min-w-0 flex-1 text-foreground line-clamp-1`}>{k().key}</Text>
            <If when={cluster()}>
              <Text class={`${FS.xs} ${MONO} w-[130px] text-muted-foreground line-clamp-1`}>{k().node ?? ""}</Text>
            </If>
            <Text class={`${FS.xs} w-[70px] text-muted-foreground`}>{k().type}</Text>
            <Text class={`${FS.xs} ${MONO} w-[90px] text-right text-foreground`}>
              {props.metric === "bytes" ? formatBytes(k().bytes ?? 0) : String(k().freq ?? 0)}
            </Text>
            <Text class={`${FS.xs} w-[90px] text-right text-muted-foreground`}>{formatTtl(k().ttlMs)}</Text>
            <IconButton
              icon="trash"
              size={13}
              label={`${t("rinsight.delete_key")} ${k().key}`}
              tooltip={t("rinsight.delete_key")}
              onPress={() => props.onDelete(k())}
            />
          </View>
        )}
      </Each>
    </View>
  );
}

function groupDetail(g: RedisGroupStat, r: RedisReport): { detail: string; share: number } {
  const byBytes = r.memorySupported && r.totalBytes > 0;
  return byBytes
    ? {
        detail: t("rinsight.group_detail", { keys: g.keys.toLocaleString(), bytes: formatBytes(g.bytes), pct: pct(g.bytes, r.totalBytes) }),
        share: pct(g.bytes, r.totalBytes),
      }
    : {
        detail: t("rinsight.group_detail_keys", { keys: g.keys.toLocaleString(), pct: pct(g.keys, r.scanned) }),
        share: pct(g.keys, r.scanned),
      };
}

function Groups(props: { groups: RedisGroupStat[]; r: RedisReport; testID: string }) {
  return (
    <View testID={props.testID} class="gap-2">
      <Each of={props.groups}>
        {(g) => <BarRow name={g().name} {...groupDetail(g(), props.r)} />}
      </Each>
    </View>
  );
}

/** 前缀占用:按 `:` 分级,有子前缀的可以展开(`user:*` → `user:profile:*` → …)。 */
function PrefixTree(props: { r: RedisReport }) {
  const open = signal<Set<string>>(new Set());
  const toggle = (name: string) => {
    const next = new Set(open());
    if (next.has(name)) next.delete(name);
    else next.add(name);
    open.set(next);
  };
  const label = (g: RedisGroupStat) => {
    if (g.name === "") return t("rinsight.no_prefix");
    if (g.name.endsWith(":…")) return `${g.name.slice(0, -2)}:… · ${t("rinsight.other_children")}`;
    return `${g.name}:*`;
  };
  function Level(lp: { groups: RedisGroupStat[]; depth: number }): JSX.Element {
    return (
      <Each of={lp.groups} key={(g) => g.name}>
        {(g) => {
          const kids = () => (g().name ? props.r.prefixChildren[g().name] : undefined);
          return (
            <View class="gap-2">
              <View class="flex-row items-start gap-1" style={{ paddingLeft: lp.depth * 16 }}>
                <View class="w-[16px] pt-0.5">
                  <If when={kids()}>
                    <View
                      testID={`ri-prefix-toggle:${g().name}`}
                      onPress={() => toggle(g().name)}
                      role="button"
                      accessibilityLabel={label(g())}
                      accessibilityHint={t("rinsight.toggle_prefix_hint")}
                      accessibilityState={{ expanded: open().has(g().name) }}
                    >
                      <Icon name={open().has(g().name) ? "chevron-down" : "chevron-right"} size={13} />
                    </View>
                  </If>
                </View>
                <View class="min-w-0 flex-1">
                  <BarRow mono name={label(g())} {...groupDetail(g(), props.r)} />
                </View>
              </View>
              <If when={kids() && open().has(g().name)}>
                <Level groups={kids() ?? []} depth={lp.depth + 1} />
              </If>
            </View>
          );
        }}
      </Each>
    );
  }
  return (
    <View testID="ri-prefixes" class="gap-2">
      <Level groups={props.r.prefixes} depth={0} />
    </View>
  );
}

/** 排行榜里集群节点上的 key:在它所在的节点上查看与编辑(集合类最多 1000 个元素)。 */
function KeyValueDialog(props: {
  connId: string;
  target: { node: string; key: string } | null;
  onClose: () => void;
  onRenamed: (from: { node: string; key: string }) => void;
}) {
  const value = signal<RedisKeyValue | null>(null);
  const detail = signal<KeyDetail | null>(null);
  const error = signal<string | null>(null);
  async function load(tg: { node: string; key: string }) {
    try {
      const [v, d] = await Promise.all([db.redisKeyOn(props.connId, tg.node, tg.key), db.redisKeyDetailOn(props.connId, tg.node, tg.key)]);
      if (props.target !== tg) return;
      value.set(v);
      detail.set(d);
      error.set(null);
    } catch (e) {
      if (props.target === tg) error.set(errorText(e));
    }
  }
  effect(() => {
    const tg = props.target;
    untracked(() => {
      value.set(null);
      detail.set(null);
      error.set(null);
      if (tg) void load(tg);
    });
  });
  return (
    <Dialog
      testID="ri-value"
      open={props.target !== null}
      onOpenChange={(e) => !e.open && props.onClose()}
      closeOnEscape
      animation="fade"
      backdropClass="bg-overlay"
      class="m-auto h-[640px] w-[860px] max-w-[92%] gap-3 rounded-(--radius-lg) border border-border bg-popover p-5 shadow-lg"
      style={{ maxHeight: dialogMaxHeight(0.88) }}
    >
      <If when={error()}>{(e) => <ErrorText text={e()} />}</If>
      <If when={value()} else={<If when={!error()}><Loading label={t("rinsight.loading")} /></If>}>
        <RedisKeyEditor
          connId={props.connId}
          node={props.target?.node ?? null}
          value={value()}
          detail={detail()}
          reload={async () => {
            const tg = props.target;
            if (tg) await load(tg);
          }}
          onRenamed={() => {
            const tg = props.target;
            if (tg) props.onRenamed(tg);
          }}
        />
      </If>
      <View class="flex-row justify-end">
        <Btn testID="ri-value-close" variant="outline" label={t("rinsight.close")} onPress={props.onClose} />
      </View>
    </Dialog>
  );
}

function DeleteDialog(props: {
  target: RedisKeyStat | null;
  prod: boolean;
  busy: boolean;
  onClose: () => void;
  onConfirm: () => void;
}) {
  const k = () => props.target;
  return (
    <ConfirmFrame
      testID="ri-delete"
      open={k() !== null}
      onClose={props.onClose}
      title={t("rinsight.delete_title", { key: k()?.key ?? "" })}
      icon="trash"
      iconColor="destructive"
      width={520}
      cancelLabel={t("rinsight.cancel")}
      cancelTestID="ri-delete-cancel"
      confirmLabel={t("rinsight.delete_key")}
      confirmTestID="ri-delete-ok"
      confirmVariant="danger"
      confirmDisabled={props.busy}
      onConfirm={props.onConfirm}
    >
      <Text class={`${FS.sm} text-popover-foreground`}>{t("rinsight.delete_body")}</Text>
      <Text class={`${FS.xs} ${MONO} text-muted-foreground`}>
        {k() ? `${k()!.type} · ${formatBytes(k()!.bytes ?? 0)} · TTL ${formatTtl(k()!.ttlMs)}${k()!.node ? ` · ${k()!.node}` : ""}` : ""}
      </Text>
      <If when={props.prod}>
        <Text class={`${FS.xs} text-negative`}>{t("rinsight.delete_prod")}</Text>
      </If>
    </ConfirmFrame>
  );
}

function Nodes(props: { r: RedisReport }) {
  return (
    <View testID="ri-nodes" class="gap-1.5">
      <Hint class={FS.xs}>{t("rinsight.cluster_hint")}</Hint>
      <Each of={props.r.nodes}>
        {(n) => (
          <View class="flex-row items-start gap-3">
            <Text class={`${FS.sm} ${MONO} w-[180px] text-foreground`}>{n().addr}</Text>
            <If
              when={n().error}
              else={<Text class={`${FS.xs} text-muted-foreground`}>{t("rinsight.node_keys", { keys: n().keys.toLocaleString() })}</Text>}
            >
              {(e) => <Text class={`${FS.xs} min-w-0 flex-1 text-negative`}>{e()}</Text>}
            </If>
          </View>
        )}
      </Each>
    </View>
  );
}

function TtlDist(props: { r: RedisReport }) {
  const rows = () => {
    const b = props.r.ttl;
    return [
      [t("rinsight.ttl_never"), b.persistent],
      [t("rinsight.ttl_within_hour"), b.withinHour],
      [t("rinsight.ttl_within_day"), b.withinDay],
      [t("rinsight.ttl_within_week"), b.withinWeek],
      [t("rinsight.ttl_longer"), b.longer],
    ] as [string, number][];
  };
  return (
    <View testID="ri-ttl" class="gap-2">
      <Each of={rows()}>
        {(row) => (
          <BarRow
            name={row()[0]}
            detail={`${row()[1].toLocaleString()} · ${pct(row()[1], props.r.scanned)}%`}
            share={pct(row()[1], props.r.scanned)}
          />
        )}
      </Each>
    </View>
  );
}

function SlowLog(props: { entries: RedisSlowEntry[] }) {
  return (
    <If when={props.entries.length > 0} else={<Hint>{t("rinsight.slowlog_empty")}</Hint>}>
      <View testID="ri-slowlog" class="rounded-(--radius) border border-border">
        <View class="flex-row gap-3 border-b border-border bg-panel px-3 py-1.5">
          <SectionLabel class="w-[150px]">{t("rinsight.col_time")}</SectionLabel>
          <SectionLabel class="w-[80px] text-right">{t("rinsight.col_duration")}</SectionLabel>
          <SectionLabel class="flex-1">{t("rinsight.col_command")}</SectionLabel>
          <SectionLabel class="w-[160px]">{t("rinsight.col_client")}</SectionLabel>
        </View>
        <Each of={props.entries}>
          {(e) => (
            <View class="flex-row gap-3 px-3 py-1">
              <Text class={`${FS.xs} ${MONO} w-[150px] text-muted-foreground`}>
                {new Date(e().time * 1000).toLocaleString()}
              </Text>
              <Text class={`${FS.xs} ${MONO} w-[80px] text-right text-foreground`}>
                {(e().micros / 1000).toFixed(1)} ms
              </Text>
              <Text class={`${FS.xs} ${MONO} min-w-0 flex-1 text-foreground line-clamp-2`}>{e().command}</Text>
              <Text class={`${FS.xs} ${MONO} w-[160px] text-muted-foreground line-clamp-1`}>{e().client}</Text>
            </View>
          )}
        </Each>
      </View>
    </If>
  );
}

export function RedisInsight(props: { connId: string }) {
  const id = props.connId;
  const overview = signal<Load<RedisOverview>>({ state: "loading" });
  const slowlog = signal<Load<RedisSlowEntry[]>>({ state: "loading" });
  const report = signal<RedisReport | null>(null);
  const startError = signal<string | null>(null);
  /** 读取扫描进度失败(连接断开等):停止轮询,在页面里写明原因。 */
  const pollError = signal<string | null>(null);
  const viewing = signal<{ node: string; key: string } | null>(null);
  const deleting = signal<RedisKeyStat | null>(null);
  const busy = signal(false);
  let timer: ReturnType<typeof setInterval> | undefined;
  let alive = true;
  cleanup(() => {
    alive = false;
    if (timer) clearInterval(timer);
  });

  async function loadOverview() {
    overview.set({ state: "loading" });
    slowlog.set({ state: "loading" });
    try {
      const v = await db.redisOverview(id);
      if (alive) overview.set({ state: "ok", value: v });
    } catch (e) {
      if (alive) overview.set({ state: "error", error: errorText(e) });
    }
    try {
      const v = await db.redisSlowlog(id);
      if (alive) slowlog.set({ state: "ok", value: v });
    } catch (e) {
      if (alive) slowlog.set({ state: "error", error: errorText(e) });
    }
  }

  async function poll() {
    try {
      const r = await db.redisAnalysisReport(id);
      if (!alive) return;
      report.set(r);
      if (!r || r.done) {
        if (timer) clearInterval(timer);
        timer = undefined;
      }
    } catch (e) {
      // 轮询失败(连接断开等):停止轮询并写明原因,不再一直显示「扫描中…」;后台轮询不弹 Toast
      if (timer) clearInterval(timer);
      timer = undefined;
      if (!alive) return;
      reportError(id, e, { silent: true });
      pollError.set(errorText(e));
    }
  }

  function startPolling() {
    pollError.set(null);
    if (timer) clearInterval(timer);
    timer = setInterval(() => void poll(), POLL_MS);
    void poll();
  }

  async function start() {
    startError.set(null);
    try {
      await db.redisAnalysisStart(id);
      startPolling();
    } catch (e) {
      startError.set(errorText(e));
    }
  }

  /** 取消扫描:失败时写明原因(以前没接住,按了没反应也不知道为什么)。 */
  async function cancel() {
    startError.set(null);
    try {
      await db.redisAnalysisCancel(id);
    } catch (e) {
      if (alive) startError.set(t("rinsight.cancel_failed", { error: errorText(e) }));
    }
  }

  void loadOverview();
  // 之前开始过(离开再回来):接着显示 / 轮询
  startPolling();

  const running = () => {
    const r = report();
    return r !== null && !r.done && !pollError();
  };
  const progress = () => {
    const r = report();
    if (!r) return 0;
    return r.total > 0 ? Math.min(100, pct(r.scanned, r.total)) : r.done ? 100 : 0;
  };
  const conn = () => conns.get(id);

  /** 查看:单机直接打开 key 的标签;集群里的 key 在所在节点上读写,弹框显示。 */
  function view(k: RedisKeyStat) {
    if (!k.node) {
      openTable(id, k.key);
      return;
    }
    viewing.set({ node: k.node, key: k.key });
  }

  /** 排行榜里拿掉一个 key(删除或改名后;core 那边也已移除)。 */
  function dropFromReport(key: string, node: string | null) {
    const r = report();
    if (!r) return;
    const keep = (x: RedisKeyStat) => !(x.key === key && (x.node ?? null) === node);
    report.set({ ...r, biggest: r.biggest.filter(keep), hottest: r.hottest.filter(keep) });
  }

  async function confirmDelete() {
    const k = deleting();
    if (!k) return;
    busy.set(true);
    const command = `DEL ${/[\s"']/.test(k.key) ? JSON.stringify(k.key) : k.key}`;
    const started = Date.now();
    try {
      const n = await db.redisDeleteKey(id, k.node ?? null, k.key);
      recordWrite({ connId: id, source: "redis", sql: command, ok: true, affected: n, elapsedMs: Date.now() - started });
      toast.success(n > 0 ? t("rinsight.deleted") : t("rinsight.already_gone"));
      deleting.set(null);
      dropFromReport(k.key, k.node ?? null);
    } catch (e) {
      recordWrite({ connId: id, source: "redis", sql: command, ok: false, error: errorText(e), elapsedMs: Date.now() - started });
      toast.error(errorText(e));
    } finally {
      busy.set(false);
    }
  }

  return (
    <View testID="redis-insight" class="min-h-0 flex-1 bg-background">
      {/* 标题行固定在顶部,不随下面的内容滚走 */}
      <View class="shrink-0 flex-row items-center gap-3 px-5 pt-4 pb-3">
        <Icon name="activity" size={16} color="data" />
        <Text class={`${FS.base} flex-1 font-bold text-foreground`}>
          {t("rinsight.heading", { name: conn()?.name ?? "", db: conn()?.database || "0" })}
        </Text>
        <Btn small variant="outline" icon="refresh-cw" label={t("rinsight.refresh")} onPress={() => void loadOverview()} />
      </View>
      <Scroll class="min-h-0 flex-1" contentClass="gap-6 px-5 pt-3 pb-4">
        <Section title={t("rinsight.overview")}>
          <Loaded load={overview()}>{(o) => <Overview o={o} />}</Loaded>
        </Section>

        <Section
          title={t("rinsight.scan")}
          right={
            <If
              when={running()}
              else={
                <Btn
                  testID="ri-start"
                  small
                  variant="primary"
                  icon="play"
                  label={report() ? t("rinsight.rescan") : t("rinsight.start")}
                  onPress={() => void start()}
                />
              }
            >
              <Btn testID="ri-cancel" small icon="square" label={t("rinsight.cancel")} onPress={() => void cancel()} />
            </If>
          }
        >
          <Hint class={FS.xs}>{t("rinsight.scan_hint", { max: (200000).toLocaleString() })}</Hint>
          <If when={startError()}>{(e) => <ErrorText text={e()} />}</If>
          <If when={pollError()}>{(e) => <ErrorText testID="ri-poll-error" text={t("rinsight.poll_failed", { error: e() })} />}</If>
          <If when={report()}>
            {(r) => (
              <View class="gap-5">
                <View class="gap-1.5">
                  <Progress
                    value={progress()}
                    accessibilityLabel={t("rinsight.scan")}
                    trackClass="h-1.5 rounded-full bg-raised"
                    indicatorClass="h-1.5 rounded-full bg-primary"
                  />
                  <Text testID="ri-progress" class={`${FS.xs} text-muted-foreground`}>
                    {!r().done && pollError()
                      ? t("rinsight.scan_stalled", { scanned: r().scanned.toLocaleString(), total: r().total.toLocaleString() })
                      : r().done
                      ? r().error
                        ? t("rinsight.scan_failed", { error: r().error ?? "" })
                        : r().cancelled
                          ? t("rinsight.scan_cancelled", { scanned: r().scanned.toLocaleString() })
                          : r().truncated
                            ? t("rinsight.scan_truncated", { scanned: r().scanned.toLocaleString(), total: r().total.toLocaleString() })
                            : t("rinsight.scan_done", { scanned: r().scanned.toLocaleString(), bytes: formatBytes(r().totalBytes) })
                      : t("rinsight.scanning", { scanned: r().scanned.toLocaleString(), total: r().total.toLocaleString() })}
                  </Text>
                  <If when={!r().memorySupported}>
                    <Text class={`${FS.xs} text-warning`}>{t("rinsight.no_memory_usage")}</Text>
                  </If>
                </View>

                <If when={r().scanned > 0}>
                  <View class="gap-5">
                    <If when={r().memorySupported}>
                      <Section title={t("rinsight.biggest")}>
                        <KeyTable
                          testID="ri-biggest"
                          connId={id}
                          keys={r().biggest}
                          metric="bytes"
                          onView={view}
                          onDelete={(k) => deleting.set(k)}
                        />
                      </Section>
                    </If>
                    <If when={r().cluster}>
                      <Section title={t("rinsight.cluster_nodes")}>
                        <Nodes r={r()} />
                      </Section>
                    </If>
                    <Section title={t("rinsight.prefixes")}>
                      <PrefixTree r={r()} />
                    </Section>
                    <View class="flex-row gap-6">
                      <View class="min-w-0 flex-1">
                        <Section title={t("rinsight.ttl")}>
                          <TtlDist r={r()} />
                        </Section>
                      </View>
                      <View class="min-w-0 flex-1">
                        <Section title={t("rinsight.types")}>
                          <Groups testID="ri-types" groups={r().types} r={r()} />
                        </Section>
                      </View>
                    </View>
                    <Section title={t("rinsight.hottest")}>
                      <If when={r().lfu} else={<Hint class={FS.xs}>{t("rinsight.hot_needs_lfu")}</Hint>}>
                        <KeyTable
                          testID="ri-hottest"
                          connId={id}
                          keys={r().hottest}
                          metric="freq"
                          onView={view}
                          onDelete={(k) => deleting.set(k)}
                        />
                      </If>
                    </Section>
                  </View>
                </If>
              </View>
            )}
          </If>
        </Section>

        <Section title={t("rinsight.slowlog")}>
          <Loaded load={slowlog()} error={(error) => t("rinsight.slowlog_failed", { error })}>
            {(entries) => <SlowLog entries={entries} />}
          </Loaded>
        </Section>

        <KeyValueDialog
          connId={id}
          target={viewing()}
          onClose={() => viewing.set(null)}
          onRenamed={(from) => {
            viewing.set(null);
            dropFromReport(from.key, from.node);
          }}
        />
        <DeleteDialog
          target={deleting()}
          prod={conn()?.env === "prod"}
          busy={busy()}
          onClose={() => deleting.set(null)}
          onConfirm={() => void confirmDelete()}
        />
      </Scroll>
    </View>
  );
}
