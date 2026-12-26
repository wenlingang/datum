// ER 图 tab:工具条 + 画布。
//
// 画布 = 一张屏幕坐标的 Canvas(点阵背景、连线、箭头)
//      + 绝对定位的表节点(只渲染视口内的;缩得很小时只画表名)
//      + 最上层的 Canvas(选中边的列配对)
//      + 左下角小地图(全图缩略与视野框)。工具条「导出」把整张图画成 PNG(export.ts)。
// 交互:滚轮 / 双指平移;⌘/Ctrl + 滚轮以指针为中心缩放;捏合缩放(手势中原生变换预览,
// 松手并入缩放);拖空白平移、拖表移动;点表高亮关联;双击开表;搜索高亮并移到命中处。

import { Canvas, computed, createAnimatedValue, effect, Scroll, signal, Text, untracked, View, type JSX } from "nsh";
import { t } from "nsh/i18n";
import type { ErdNode } from "../lib/types";
import { errorText, shell } from "../lib/native";
import { conns } from "../store/conns";
import { toast } from "../store/toast";
import { openTable } from "../tab";
import { Button, Toggle, ToggleGroup, Toolbar as NshToolbar } from "nsh/base";
import { Btn, color, Icon, IconButton, tip, ToggleBtn, SearchField, EmptyState } from "../ui/kit";
import { FS } from "../ui/text";
import { renderPng } from "./export";
import {
  bounds,
  intersects,
  LOD_SIMPLE,
  MINIMAP_H,
  MINIMAP_W,
  minimapFrame,
  minimapToWorld,
  NODE_HEADER_H,
  NODE_PAD_Y,
  NODE_ROW_H,
  routeEdge,
  union,
  wheelPoints,
  worldView,
  type MinimapFrame,
  type Pt,
} from "./geom";
import {
  applyPendingFit,
  centerOn,
  expand,
  fitTo,
  load,
  moveNode,
  nodeState,
  panBy,
  rebuild,
  setFocus,
  setSearch,
  setView,
  toggleInferred,
  zoomBy,
  type ErdModel,
} from "./model";

/** 两次点击间隔在此之内算双击(ms)。 */
const DOUBLE_CLICK_MS = 350;

export function ErdView(props: { m: ErdModel }) {
  const m = props.m;
  if (!untracked(m.schema) && !untracked(m.loading)) void load(m);
  // 列数据晚到(后台拉取)时按新尺寸就地更新,不整图重排
  effect(() => {
    conns.columns(m.connId);
    conns.tables(m.connId);
    untracked(() => rebuild(m, true));
  });
  return (
    <View testID="erd" class="flex-1 bg-background">
      <Toolbar m={m} />
      <Board m={m} />
    </View>
  );
}

// ------------------------------------------------------------ 工具条

function Toolbar(props: { m: ErdModel }) {
  const m = props.m;
  const stats = () => {
    const g = m.graph();
    if (!g.nodes.length && m.loading()) return "…";
    const n = g.edges.filter((e) => e.inferred).length;
    const base = t("erd.stats", { tables: g.nodes.length, edges: g.edges.length });
    return n ? base + t("erd.stats_inferred", { n }) : base;
  };
  const noEdges = () => !m.loading() && !m.error() && m.graph().nodes.length > 0 && !m.graph().edges.length;
  const empty = () => !m.graph().nodes.length;
  const exporting = signal(false);
  const exportDiagram = async () => {
    if (exporting()) return;
    exporting.set(true);
    try {
      const { bytes, pixels } = await renderPng(m.graph(), m.rects());
      const base = (m.focus() ?? conns.get(m.connId)?.name ?? "erd").replace(/[^\w.-]+/g, "_");
      const path = await shell.saveBytes(`erd_${base}_${shell.fileTimestamp()}.png`, bytes);
      if (!path) return;
      const label = m.viewMode() === "er" ? t("erd.exported_er") : t("erd.exported_struct");
      toast.success(`${label} · ${pixels}`);
    } catch (e) {
      toast.error(t("erd.export_failed", { error: errorText(e) }));
    } finally {
      exporting.set(false);
    }
  };
  return (
    // 窄的时候(如右侧开着 AI 面板)依次让位:统计文字先截断,再收窄搜索框(不小于 min-w-28),
    // 最后开关与按钮所在的一段横向滚动,按钮不会被截掉或点不到。
    <NshToolbar class="h-10 shrink-0 flex-row items-center gap-2.5 border-b border-border bg-panel px-3.5">
      <View class="min-w-0 flex-1 flex-row items-center gap-2.5">
        <If when={m.focus()}>
          <Btn small variant="outline" icon="chevron-left" label={t("erd.back_to_all")} onPress={() => setFocus(m, null)} testID="erd-back" class="shrink-0" />
        </If>
        <Text class={`${FS.xs} min-w-0 shrink line-clamp-1 tabular-nums text-fg-faint`}>{stats()}</Text>
        <If when={noEdges()}>
          <Text class={`${FS.xs} min-w-0 shrink line-clamp-1 text-fg-faint`}>
            {m.focus() ? t("erd.no_edges_table") : t("erd.no_edges_db")}
          </Text>
        </If>
      </View>
      <If when={m.loading()}>
        <Icon name="loader-circle" size={14} color="fg-faint" class="shrink-0" />
      </If>
      <SearchField
        small
        testID="erd-search"
        class="w-56 min-w-28 shrink"
        value={m.search()}
        onChange={(v) => setSearch(m, v)}
        placeholder={t("erd.search_placeholder")}
      />
      <Scroll horizontal class="min-w-0 shrink-[0.01]" contentClass="flex-row items-center gap-2.5" testID="erd-toolbar-tools">
        <ToggleBtn
          label={t("erd.inferred")}
          tooltip={t("erd.inferred_tooltip")}
          pressed={m.inferred()}
          onPress={() => toggleInferred(m)}
          testID="erd-inferred"
        />
        <ToggleGroup class="shrink-0 flex-row gap-1" disabled={empty()}>
          <ToggleBtn label={t("erd.view_struct")} pressed={m.viewMode() === "struct"} onPress={() => setView(m, "struct")} testID="erd-view-struct" />
          <ToggleBtn label={t("erd.view_er")} pressed={m.viewMode() === "er"} onPress={() => setView(m, "er")} testID="erd-view-er" />
        </ToggleGroup>
        <Btn
          small
          variant="outline"
          icon="image-down"
          label={exporting() ? t("erd.exporting") : t("erd.export")}
          tooltip={t("erd.export_tooltip")}
          disabled={exporting() || empty() || m.loading()}
          onPress={() => void exportDiagram()}
          testID="erd-export"
          class="shrink-0"
        />
        <IconButton small icon="refresh-cw" tooltip={t("erd.refresh_tooltip")} onPress={() => void load(m)} />
      </Scroll>
    </NshToolbar>
  );
}

// ------------------------------------------------------------ 画布

interface Drag {
  /** 拖动的表;null = 平移 */
  table: string | null;
  /** 上一次的表面坐标 */
  last: Pt;
  moved: boolean;
}

/** 移动超过它(点)才算拖动,否则仍是点击。 */
const DRAG_SLOP = 3;

function Board(props: { m: ErdModel }) {
  const m = props.m;
  // 捏合:手势中原生驱动的倍数(以画布中心为原点变换预览),松手后并入 zoom 并归 1
  const pinch = createAnimatedValue(1);
  let drag: Drag | null = null;
  /** 手指按下的表:节点的 onTouchStart 先于画布的(由内向外冒泡)记下它 */
  let grabbed: string | null = null;
  /** 刚拖动过:吞掉随后的那次点击 */
  let dragged = false;
  /** 手指按在小地图上:小地图自己处理,画布不平移(小地图的 onTouchStart 先于画布的) */
  let onMinimap = false;

  // 拖动走触摸事件:桌面上鼠标拖动同时也是触摸;用表面坐标(pageX/Y)求增量,与视图变换无关
  const onTouchStart = (e: { pageX: number; pageY: number }) => {
    drag = onMinimap ? null : { table: grabbed, last: { x: e.pageX, y: e.pageY }, moved: false };
    onMinimap = false;
    grabbed = null;
    dragged = false;
  };
  const onTouchMove = (e: { pageX: number; pageY: number }) => {
    if (!drag) return;
    const dx = e.pageX - drag.last.x;
    const dy = e.pageY - drag.last.y;
    if (!drag.moved && Math.abs(dx) + Math.abs(dy) < DRAG_SLOP) return;
    drag.last = { x: e.pageX, y: e.pageY };
    drag.moved = true;
    dragged = true;
    if (drag.table) moveNode(m, drag.table, dx, dy);
    else panBy(m, dx, dy);
  };
  const onTouchEnd = () => {
    drag = null;
  };

  /** 视口内的节点(带边距),平移时只增删进出视野的那几个。 */
  const visible = computed(() => {
    const w = worldView(m.viewport(), m.size());
    const rects = m.rects();
    return m.graph().nodes.filter((n) => {
      const r = rects[n.table];
      return r && intersects(w, r.x, r.y, r.x + r.w, r.y + r.h);
    });
  });

  effect(() => {
    m.size();
    m.rects();
    untracked(() => applyPendingFit(m));
  });

  return (
    <View
      testID="erd-board"
      class="relative min-h-0 flex-1 overflow-hidden bg-editor"
      onLayout={({ bounds }) => m.size.set({ width: bounds.size.width, height: bounds.size.height })}
      onWheel={(e) => {
        const d = wheelPoints(e.delta, e.deltaMode);
        if (e.modifiers.platform || e.modifiers.control) zoomBy(m, Math.exp(-d.y / 200), e.position);
        else panBy(m, -d.x, -d.y);
      }}
      pinch={{ scale: pinch }}
      onPinchEnd={async () => {
        const s = await pinch.getValue();
        pinch.set(1);
        if (s > 0 && Math.abs(s - 1) > 0.001) zoomBy(m, s);
      }}
      onTouchStart={onTouchStart}
      onTouchMove={onTouchMove}
      onTouchEnd={onTouchEnd}
      onTouchCancel={onTouchEnd}
      onPress={() => {
        if (dragged) dragged = false;
        else m.selected.set(null);
      }}
    >
      <View style={{ position: "absolute", left: 0, top: 0, right: 0, bottom: 0, scale: pinch }}>
        <Edges m={m} />
        <View style={{ position: "absolute", left: m.viewport().pan.x, top: m.viewport().pan.y }}>
          <Each of={visible()} key={(n) => n.table}>
            {(n) => (
              <NodeView
                m={m}
                node={n}
                grab={(table) => (grabbed = table)}
                consumeDrag={() => {
                  const d = dragged;
                  dragged = false;
                  return d;
                }}
              />
            )}
          </Each>
        </View>
        <EdgeLabels m={m} />
      </View>
      <Overlay m={m} />
      <Minimap m={m} grab={() => (onMinimap = true)} />
      <Controls m={m} />
    </View>
  );
}

/** 加载中 / 失败 / 空库的居中提示。 */
function Overlay(props: { m: ErdModel }) {
  const m = props.m;
  // 空库:加载完成、没出错、一张表都没有(只剩点阵画布时说清楚是「库里没有表」)
  const emptyDb = () => m.schema() !== null && !m.loading() && !m.error() && !m.focus() && !m.graph().nodes.length;
  return (
    <If when={m.error() || (m.loading() && !m.graph().nodes.length) || emptyDb()}>
      <View class="absolute inset-0 items-center justify-center gap-3 p-6">
        <If
          when={m.error()}
          else={
            <If when={emptyDb()} else={<Icon name="loader-circle" size={24} color="fg-faint" />}>
              <EmptyState testID="erd-empty" class="" icon="network" title={t("erd.empty_db")} />
            </If>
          }
        >
          {(e) => (
            <EmptyState class="" icon="circle-alert" iconColor="destructive" title={t("erd.load_failed", { error: e() })}>
              <Btn small variant="outline" icon="refresh-cw" label={t("erd.retry")} onPress={() => void load(m)} class="mt-1" />
            </EmptyState>
          )}
        </If>
      </View>
    </If>
  );
}

function Controls(props: { m: ErdModel }) {
  const m = props.m;
  return (
    <NshToolbar class="absolute bottom-3 right-3 flex-row items-center gap-0.5 rounded-(--radius) border border-border bg-panel p-0.5 shadow-sm">
      <IconButton icon="zoom-out" tooltip={t("erd.zoom_out")} onPress={() => zoomBy(m, 1 / 1.2)} />
      <Text testID="erd-zoom" class={`${FS.xs} w-10 text-center font-mono text-fg-soft`}>
        {`${Math.round(m.viewport().zoom * 100)}%`}
      </Text>
      <IconButton icon="zoom-in" tooltip={t("erd.zoom_in")} onPress={() => zoomBy(m, 1.2)} />
      <IconButton icon="maximize" tooltip={t("erd.fit_view")} onPress={() => fitTo(m, null)} />
      <Toggle
        testID="erd-minimap-toggle"
        pressed={m.minimap()}
        onChange={({ pressed }) => m.minimap.set(pressed)}
        accessibilityLabel={t("erd.minimap_show")}
        tooltip={tip(() => (m.minimap() ? t("erd.minimap_hide") : t("erd.minimap_show")))}
        class="group flex-row items-center justify-center rounded-(--radius) p-1.5 hover:bg-list-hover active:bg-secondary-active aria-pressed:bg-secondary"
      >
        <Icon name="map" size={15} color={m.minimap() ? "foreground" : "muted-foreground"} />
      </Toggle>
    </NshToolbar>
  );
}

// ------------------------------------------------------------ 小地图

/** 左下角的全图缩略:表的位置(搜索命中 / 点选的亮起)与当前视野框;按下或拖动把视野中心移过去。 */
function Minimap(props: { m: ErdModel; grab: () => void }) {
  const m = props.m;
  /** 范围:表的包围盒与当前视野的并集 */
  const frame = computed(() => {
    const b = bounds(Object.values(m.rects()));
    if (!b) return null;
    const s = m.size();
    const v = m.viewport();
    const view = { x0: -v.pan.x / v.zoom, y0: -v.pan.y / v.zoom, x1: (s.width - v.pan.x) / v.zoom, y1: (s.height - v.pan.y) / v.zoom };
    return minimapFrame(union(b, view));
  });
  /** 拖动中沿用按下时的映射:视野移动会改变范围,跟着变的话手指下的点会漂 */
  let held: MinimapFrame | null = null;
  const jump = (e: { locationX: number; locationY: number }) => {
    const f = held ?? frame();
    if (f) centerOn(m, minimapToWorld(f, { x: e.locationX, y: e.locationY }));
  };
  return (
    <If when={m.minimap() && !m.error() && m.graph().nodes.length > 0}>
      <View
        testID="erd-minimap"
        class="absolute bottom-12 right-3 overflow-hidden rounded-(--radius) border border-border bg-panel shadow-sm"
        style={{ width: MINIMAP_W, height: MINIMAP_H, opacity: 0.92 }}
        onPress={() => {}}
        onTouchStart={(e) => {
          props.grab();
          held = frame();
          jump(e);
        }}
        onTouchMove={jump}
        onTouchEnd={() => (held = null)}
        onTouchCancel={() => (held = null)}
      >
        <Canvas
          style={{ position: "absolute", left: 0, top: 0, right: 0, bottom: 0 }}
          draw={(cx) => {
            const f = frame();
            if (!f) return;
            const rects = m.rects();
            const hits = m.hits();
            const sel = m.selected();
            const primary = color("primary");
            const faint = color("fg-faint");
            for (const [table, r] of Object.entries(rects)) {
              const lit = hits ? hits.has(table) : sel === table;
              cx.globalAlpha = lit ? 1 : 0.55;
              cx.fillStyle = lit ? primary : faint;
              cx.fillRect(f.ox + r.x * f.scale, f.oy + r.y * f.scale, Math.max(1.5, r.w * f.scale), Math.max(1.5, r.h * f.scale));
            }
            // 视野框
            const s = m.size();
            const v = m.viewport();
            const x = f.ox + (-v.pan.x / v.zoom) * f.scale;
            const y = f.oy + (-v.pan.y / v.zoom) * f.scale;
            const w = (s.width / v.zoom) * f.scale;
            const h = (s.height / v.zoom) * f.scale;
            cx.globalAlpha = 0.12;
            cx.fillStyle = primary;
            cx.fillRect(x, y, w, h);
            cx.globalAlpha = 1;
            cx.strokeStyle = primary;
            cx.lineWidth = 1.2;
            cx.strokeRect(x + 0.5, y + 0.5, w - 1, h - 1);
          }}
        />
      </View>
    </If>
  );
}

// ------------------------------------------------------------ 连线

function Edges(props: { m: ErdModel }) {
  const m = props.m;
  return (
    <Canvas
      style={{ position: "absolute", left: 0, top: 0, right: 0, bottom: 0 }}
      draw={(cx, { width, height }) => {
        const { zoom: z, pan } = m.viewport();
        const rects = m.rects();
        const hits = m.hits();
        const sel = m.selected();
        const faint = color("fg-faint");
        const primary = color("primary");

        // 点阵背景;缩小时点距翻倍,避免一帧画上万个点
        let gap = 22 * z;
        while (gap < 16) gap *= 2;
        cx.fillStyle = color("hairline");
        const ox = ((pan.x % gap) + gap) % gap;
        const oy = ((pan.y % gap) + gap) % gap;
        for (let y = oy; y < height; y += gap) for (let x = ox; x < width; x += gap) cx.fillRect(x, y, 1.2, 1.2);

        const view = worldView(m.viewport(), { width, height });
        // 缩得很小时虚线看不清:改用实线
        const dashOk = z >= 0.5;
        const arrow = Math.min(9, Math.max(4, 7 * z));
        for (const e of m.graph().edges) {
          const s = rects[e.source];
          const d = rects[e.target];
          if (!s || !d) continue;
          const route = routeEdge(s, d);
          const xs = route.map((p) => p.x);
          const ys = route.map((p) => p.y);
          if (!intersects(view, Math.min(...xs), Math.min(...ys), Math.max(...xs), Math.max(...ys))) continue;
          const lit = !hits && !!sel && (sel === e.source || sel === e.target);
          const dim = hits ? !(hits.has(e.source) && hits.has(e.target)) : !!sel && !lit;
          const pts = route.map((p) => ({ x: pan.x + p.x * z, y: pan.y + p.y * z }));
          cx.globalAlpha = dim ? 0.25 : 1;
          cx.strokeStyle = lit ? primary : faint;
          cx.fillStyle = lit ? primary : faint;
          cx.lineWidth = lit ? 2 : 1.4;
          cx.setLineDash(e.inferred && dashOk ? [6, 4] : []);
          cx.beginPath();
          cx.moveTo(pts[0].x, pts[0].y);
          for (const p of pts.slice(1)) cx.lineTo(p.x, p.y);
          cx.stroke();
          // 箭头指向被引用表
          const tip = pts[pts.length - 1];
          cx.setLineDash([]);
          cx.beginPath();
          cx.moveTo(tip.x, tip.y);
          cx.lineTo(tip.x - arrow, tip.y - arrow * 0.6);
          cx.lineTo(tip.x - arrow, tip.y + arrow * 0.6);
          cx.closePath();
          cx.fill();
        }
        cx.globalAlpha = 1;
      }}
    />
  );
}

/** 点选表时相连边的列配对:贴在折线中段,画在节点之上(单独一层,不挡点击)。 */
function EdgeLabels(props: { m: ErdModel }) {
  const m = props.m;
  return (
    <Canvas
      style={{ position: "absolute", left: 0, top: 0, right: 0, bottom: 0, pointerEvents: "none" }}
      draw={(cx) => {
        const sel = m.selected();
        if (!sel || m.hits()) return;
        const { zoom: z, pan } = m.viewport();
        const rects = m.rects();
        cx.font = "11px monospace";
        for (const e of m.graph().edges) {
          if (e.source !== sel && e.target !== sel) continue;
          const s = rects[e.source];
          const d = rects[e.target];
          if (!s || !d) continue;
          const route = routeEdge(s, d);
          const mid = route[route.length / 2 - 1];
          const lines = e.label.split("\n");
          const w = Math.max(...lines.map((t) => cx.measureText(t).width)) + 12;
          const h = lines.length * 15 + 6;
          const x = pan.x + mid.x * z + 6;
          const y = pan.y + mid.y * z - h / 2;
          cx.fillStyle = color("popover");
          cx.strokeStyle = color("primary");
          cx.lineWidth = 1;
          cx.beginPath();
          cx.roundRect(x, y, w, h, 4);
          cx.fill();
          cx.stroke();
          cx.fillStyle = color("popover-foreground");
          lines.forEach((t, i) => cx.fillText(t, x + 6, y + 3 + 11 + i * 15));
        }
      }}
    />
  );
}

// ------------------------------------------------------------ 表节点

function NodeView(props: { m: ErdModel; node: () => ErdNode; grab: (table: string) => void; consumeDrag: () => boolean }) {
  const m = props.m;
  const table = () => props.node().table;
  const r = () => m.rects()[table()];
  const z = () => m.viewport().zoom;
  const state = () => nodeState(m, table());
  const selected = () => m.selected() === table();
  let lastPress = 0;

  const onPress = () => {
    if (props.consumeDrag()) return;
    const now = Date.now();
    if (now - lastPress < DOUBLE_CLICK_MS) {
      lastPress = 0;
      openTable(m.connId, table());
      return;
    }
    lastPress = now;
    m.selected.set(selected() ? null : table());
  };

  return (
    <View
      testID={`erd-node:${table()}`}
      onPress={onPress}
      onTouchStart={() => props.grab(table())}
      class="overflow-hidden border bg-panel shadow-sm"
      style={{
        position: "absolute",
        left: (r()?.x ?? 0) * z(),
        top: (r()?.y ?? 0) * z(),
        width: (r()?.w ?? 0) * z(),
        height: (r()?.h ?? 0) * z(),
        borderRadius: 8 * z(),
        opacity: state().dim ? 0.25 : 1,
        borderColor: color(state().hit || selected() ? "primary" : "border"),
      }}
    >
      <If when={z() >= LOD_SIMPLE} else={<SimpleNode node={props.node} z={z} />}>
        <NodeHeader m={m} node={props.node} z={z} />
        <View style={{ paddingTop: NODE_PAD_Y * z(), paddingBottom: NODE_PAD_Y * z() }}>
          <Each of={props.node().columns} key={(c) => c.name}>
            {(c) => (
              <Row z={z}>
                <View style={{ width: 12 * z() }} class="shrink-0">
                  <If when={c().isPk || c().isFk}>
                    <Icon name={c().isPk ? "key-round" : "link-2"} size={11 * z()} color={c().isPk ? "data" : "fg-faint"} />
                  </If>
                </View>
                <Text class="line-clamp-1 min-w-0 flex-1 font-mono text-foreground" style={{ fontSize: 12 * z() }}>
                  {c().name}
                </Text>
                <Text class="line-clamp-1 shrink-0 text-muted-foreground" style={{ fontSize: 11 * z() }}>
                  {c().dataType}
                </Text>
              </Row>
            )}
          </Each>
          <If when={!props.node().columns.length}>
            <Row z={z}>
              <Text class="italic text-fg-faint" style={{ fontSize: 12 * z() }}>
                {t("erd.no_key_columns")}
              </Text>
            </Row>
          </If>
          <If when={props.node().hiddenCount > 0}>
            <View
              testID={`erd-more:${table()}`}
              onPress={() => expand(m, table())}
              class="flex-row items-center hover:bg-list-hover"
              style={{ height: NODE_ROW_H * z(), paddingLeft: 10 * z(), paddingRight: 10 * z(), gap: 5 * z() }}
            >
              <Icon name="chevron-down" size={11 * z()} color="fg-faint" />
              <Text class="text-fg-faint" style={{ fontSize: 11 * z() }}>
                {t("erd.more_columns", { n: props.node().hiddenCount })}
              </Text>
            </View>
          </If>
        </View>
      </If>
    </View>
  );
}

function Row(props: { z: () => number; children: JSX.Element }) {
  const z = props.z;
  return (
    <View class="flex-row items-center" style={{ height: NODE_ROW_H * z(), paddingLeft: 10 * z(), paddingRight: 10 * z(), gap: 6 * z() }}>
      {props.children}
    </View>
  );
}

function NodeHeader(props: { m: ErdModel; node: () => ErdNode; z: () => number }) {
  const z = props.z;
  const n = props.node;
  return (
    <View
      class="flex-row items-center border-b border-border bg-raised"
      style={{
        height: NODE_HEADER_H * z(),
        paddingLeft: 10 * z(),
        paddingRight: 10 * z(),
        gap: 6 * z(),
        borderTopWidth: n().isFocus ? 2 : 0,
        borderTopColor: color("primary"),
      }}
    >
      <Icon name="table-2" size={12 * z()} />
      <Text class="line-clamp-1 min-w-0 flex-1 font-mono font-semibold text-foreground" style={{ fontSize: 13 * z() }}>
        {n().table}
      </Text>
      <If when={!n().isFocus}>
        <Button
          testID={`erd-focus:${n().table}`}
          onPress={() => setFocus(props.m, n().table)}
          hitSlop={4}
          accessibilityLabel={t("erd.focus_table", { table: n().table })}
          tooltip={tip(t("erd.focus_table", { table: n().table }))}
        >
          <Icon name="crosshair" size={12 * z()} />
        </Button>
      </If>
    </View>
  );
}

/** 细节层级:缩得很小时只画表名(字号有下限),不再为成千个字段行排版文字。 */
function SimpleNode(props: { node: () => ErdNode; z: () => number }) {
  const z = props.z;
  return (
    <View class="flex-1 bg-raised" style={{ paddingLeft: Math.max(2, 10 * z()), paddingRight: Math.max(2, 10 * z()), paddingTop: Math.max(1, 8 * z()) }}>
      <Text class="line-clamp-1 font-mono font-semibold text-foreground" style={{ fontSize: Math.max(9, 13 * z()) }}>
        {props.node().table}
      </Text>
    </View>
  );
}
