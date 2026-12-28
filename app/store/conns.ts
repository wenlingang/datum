// 连接:列表、当前聚焦连接、每个连接懒加载的对象列表 / 列信息 / 库列表缓存。
// 对应 GPUI 版 store.rs 的 ConnectionStore。

import { batch, effect, signal, untracked, wakeCount } from "nsh";
import { t } from "nsh/i18n";
import { db, errorText, isConnectionLost, store } from "../lib/native";
import { type ColumnsByTable, type Connection, type ForeignKey, supportsSql } from "../lib/types";
import { forgetConnConvos } from "./ai";
import { toast } from "./toast";

const connections = signal<Connection[]>([]);
const activeId = signal<string | null>(null);
const tables = signal<Record<string, string[]>>({});
const columns = signal<Record<string, ColumnsByTable>>({});
const foreignKeys = signal<Record<string, ForeignKey[]>>({});
const databases = signal<Record<string, string[]>>({});
/** 连接的真实状态;从未连接为 undefined。 */
export type ConnState = "connecting" | "connected" | "lost";
const states = signal<Record<string, ConnState>>({});
const loading = signal<Record<string, true>>({});
/** 各连接的配置版本:影响会话的配置一改就 +1,按旧配置加载的结果回来直接丢掉。 */
const epochs: Record<string, number> = {};
const epochOf = (id: string) => epochs[id] ?? 0;
/** 最近一次加载表列表失败的原因(成功或重新加载时清掉)。 */
const loadErrors = signal<Record<string, string>>({});

export const conns = {
  /** 全部连接。 */
  list: () => connections(),
  get: (id: string | null | undefined) => (id ? connections().find((c) => c.id === id) : undefined),
  /** 侧栏聚焦的连接 id。 */
  activeId: () => activeId(),
  active: () => conns.get(activeId()),
  tables: (id: string) => tables()[id],
  columns: (id: string) => columns()[id],
  /** 外键(物理 + 推断),补全 JOIN 的 ON 条件用;没加载完为 undefined。 */
  foreignKeys: (id: string) => foreignKeys()[id],
  databases: (id: string) => databases()[id],
  /** 连接状态(从未连接为 undefined)。 */
  state: (id: string): ConnState | undefined => states()[id],
  isConnected: (id: string) => states()[id] === "connected",
  isLoading: (id: string) => !!loading()[id],
  /** 最近一次加载表列表失败的原因;没有失败为 undefined。 */
  loadError: (id: string): string | undefined => loadErrors()[id],
};

/** 从磁盘重读连接列表。 */
export function reloadConnections() {
  try {
    connections.set(store.connections());
  } catch (e) {
    toast.error(t("store.load_connections_failed", { error: errorText(e) }));
  }
}

export function activate(id: string) {
  activeId.set(id);
}

function setKey<T>(s: { update(f: (v: Record<string, T>) => Record<string, T>): void }, id: string, v: T | undefined) {
  s.update((m) => {
    const next = { ...m };
    if (v === undefined) delete next[id];
    else next[id] = v;
    return next;
  });
}

/** 原生调用出错后上报:用户会话断了就把连接标为「已断开」,刚断开时提示一次(已是断开的不再提示)。
 *  `silent`:后台探测(唤醒后 ping)发现的断开只更新状态,不弹 Toast —— 状态栏和竖轨已经会显示。 */
export function reportError(id: string, e: unknown, opts?: { silent?: boolean }) {
  if (!isConnectionLost(e)) return;
  const was = states()[id];
  setKey(states, id, "lost");
  const conn = conns.get(id);
  if (was !== "lost" && conn && !opts?.silent) toast.error(t("workspace.conn_lost_toast", { name: conn.name }));
}

/** 加载连接的表/key 列表。只有从未连接过时才建立连接:已连接(或已断开)时只重读表清单 ——
 *  再 connect 会换掉用户会话,里面没提交的事务就悄悄没了;断开后要用户自己「重新连接」。
 *  关系库在后台顺带拉取整库列信息(失败静默)。 */
export async function loadTables(id: string): Promise<string[]> {
  const conn = conns.get(id);
  if (!conn) return [];
  if (loading()[id]) return tables()[id] ?? [];
  batch(() => {
    setKey(loading, id, true);
    setKey(loadErrors, id, undefined);
  });
  const epoch = epochOf(id);
  const fresh = states()[id] === undefined;
  let list: string[];
  try {
    if (fresh) {
      setKey(states, id, "connecting");
      await db.connect(conn.kind, id);
    }
    list = await db.listObjects(conn.kind, id);
    if (epoch !== epochOf(id)) return [];
  } catch (e) {
    if (epoch !== epochOf(id)) return [];
    // 原因写进 loadErrors,侧栏表列表里直接显示(带重试)。侧栏正显示这个连接、且没有旧列表时
    // 错误已经在列表位置写明,不再弹 Toast;其他情况(后台给别的连接加载、刷新时保留旧列表)照旧提示
    const inline = tables()[id] === undefined && activeId() === id;
    batch(() => {
      setKey(loading, id, undefined);
      setKey(loadErrors, id, errorText(e));
      if (fresh && states()[id] === "connecting") setKey(states, id, undefined);
    });
    if (isConnectionLost(e)) reportError(id, e);
    else if (!inline) toast.error(t("store.conn_load_failed", { name: conn.name, error: errorText(e) }));
    return [];
  }
  batch(() => {
    setKey(loading, id, undefined);
    setKey(tables, id, list);
    if (fresh) setKey(states, id, "connected");
  });
  if (supportsSql(conn.kind)) {
    db.completionSchema(conn.kind, id)
      .then((s) => {
        if (epoch !== epochOf(id)) return;
        batch(() => {
          setKey(columns, id, s.columns);
          setKey(foreignKeys, id, s.foreignKeys);
        });
      })
      .catch(() => {});
  }
  return list;
}

/** 实例下的库列表(带缓存)。 */
export async function loadDatabases(id: string): Promise<string[]> {
  const cached = databases()[id];
  if (cached) return cached;
  const conn = conns.get(id);
  if (!conn) return [];
  const list = await db.listDatabases(conn.kind, id);
  setKey(databases, id, list);
  return list;
}

/** 丢弃某连接的缓存,下次展开重新加载。 */
export function forget(id: string) {
  batch(() => {
    setKey(tables, id, undefined);
    setKey(columns, id, undefined);
    setKey(foreignKeys, id, undefined);
    setKey(databases, id, undefined);
    setKey(states, id, undefined);
    setKey(loadErrors, id, undefined);
  });
}

/** 连接的配置换了或删了:丢掉缓存,正在按旧配置加载的也作废。 */
function invalidate(id: string) {
  epochs[id] = epochOf(id) + 1;
  setKey(loading, id, undefined);
  forget(id);
}

/** 同一台服务器(类型、主机、端口、用户与 SSH 跳板机都相同)。 */
const sameServer = (a: Connection, b: Connection): boolean =>
  a.kind === b.kind &&
  a.host === b.host &&
  a.port === b.port &&
  a.user === b.user &&
  (a.ssh && b.ssh
    ? a.ssh.host === b.ssh.host &&
      a.ssh.port === b.ssh.port &&
      a.ssh.user === b.ssh.user &&
      a.ssh.auth === b.ssh.auth &&
      a.ssh.keyPath === b.ssh.keyPath &&
      (a.ssh.proxyJump ?? "") === (b.ssh.proxyJump ?? "")
    : !a.ssh && !b.ssh);

/** 建连参数是否相同(不比较密码);与 core 的 `Connection::same_session` 一致。 */
const sameSession = (a: Connection, b: Connection): boolean =>
  sameServer(a, b) && a.database === b.database && (a.filePath ?? null) === (b.filePath ?? null) && a.sslMode === b.sslMode;

/** 保存连接。影响会话的配置(主机、库、密码等)变了时 core 已断开旧会话,这里丢弃旧缓存;
 *  只改名称、环境这类的不动会话,没提交的事务还在。返回保存后的连接。 */
export function saveConnection(conn: Connection, password: string | null): Connection {
  const prev = conns.get(conn.id);
  const newSecret = !!conn.ssh && conn.ssh.auth !== "agent" && conn.ssh.secret != null;
  const saved = store.saveConnection(conn, password);
  if (!prev || password !== null || newSecret || !sameSession(prev, saved)) invalidate(saved.id);
  reloadConnections();
  return saved;
}

export function deleteConnection(id: string) {
  store.deleteConnection(id);
  invalidate(id);
  // 它的 AI 对话里可能有这个库的数据,一并删掉
  forgetConnConvos(id);
  if (activeId() === id) activeId.set(null);
  reloadConnections();
}

/** 切库:同实例已有该库的连接则复用,否则克隆一个。返回目标连接。 */
export function switchDatabase(id: string, database: string): Connection {
  const next = store.switchDatabase(id, database);
  reloadConnections();
  return next;
}

/** 断开连接(服务器侧会话随之终止)并清缓存。 */
export async function disconnect(id: string) {
  const conn = conns.get(id);
  if (!conn) return;
  await db.disconnect(conn.kind, id);
  forget(id);
}

/** 同实例(见 [`sameServer`])下指向 `database` 的其他连接。 */
export function siblings(conn: Connection, database: string): Connection[] {
  return connections().filter(
    (x) =>
      x.id !== conn.id &&
      sameServer(x, conn) &&
      x.database === database,
  );
}

/** 从缓存的库列表里去掉一个库(DROP DATABASE 之后)。 */
export function forgetDatabase(id: string, database: string) {
  const list = databases()[id];
  if (list) setKey(databases, id, list.filter((d) => d !== database));
}

/** 重新连接(用户点「重新连接」):换一条新的用户会话、重读表清单。
 *  PG / MySQL 提示会话状态(未提交的事务、会话变量、临时表)已丢失。 */
export async function reconnect(id: string): Promise<boolean> {
  const conn = conns.get(id);
  if (!conn) return false;
  const epoch = epochOf(id);
  setKey(states, id, "connecting");
  let list: string[];
  try {
    await db.connect(conn.kind, id);
    list = await db.listObjects(conn.kind, id);
    if (epoch !== epochOf(id)) return false;
  } catch (e) {
    if (epoch !== epochOf(id)) return false;
    setKey(states, id, "lost");
    toast.error(t("workspace.reconnect_failed", { name: conn.name, error: errorText(e) }));
    return false;
  }
  batch(() => {
    setKey(tables, id, list);
    setKey(loadErrors, id, undefined);
    setKey(states, id, "connected");
  });
  const stateful = conn.kind === "pg" || conn.kind === "mysql";
  toast.success(t(stateful ? "workspace.reconnected_state_lost" : "workspace.reconnected", { name: conn.name }));
  return true;
}

/** 唤醒后等这么久再探测:Wi-Fi 重新关联、VPN 重连常要几秒,马上探测容易超时。 */
const WAKE_PROBE_DELAY_MS = 3000;

/** 睡眠唤醒后对已连接的库各探测一次(会话正忙、没在时限内回应的都跳过);只在启动时调用一次。
 *  effect 只依赖 wakeCount:连接列表、状态的变化不能触发探测(那就成了后台心跳)。 */
export function startWakeChecks() {
  effect(() => {
    if (wakeCount() === 0) return;
    setTimeout(() => {
      untracked(() => {
        for (const c of connections()) {
          if (c.kind === "sqlite" || states()[c.id] !== "connected") continue;
          db.ping(c.kind, c.id).catch((e) => reportError(c.id, e, { silent: true }));
        }
      });
    }, WAKE_PROBE_DELAY_MS);
  });
}

/** 刷新对象列表(表结构变更后)。 */
export async function refreshTables(id: string) {
  setKey(tables, id, undefined);
  return loadTables(id);
}
