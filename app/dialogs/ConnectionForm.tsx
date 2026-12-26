// 新建/编辑连接:类型、名称、环境、主机端口、用户密码、数据库(SQLite 为文件),
// 带连接串预览与真实连通性测试。对应 GPUI 版 dialogs/connection_form.rs。

import { cleanup, Scroll, signal, Text, View } from "nsh";
import { t } from "nsh/i18n";
import { dialogsNative, errorText, probeDatabases, store } from "../lib/native";
import { type Connection, DB_KINDS, ENVS, KIND_LABEL, MCP_ACCESSES, type McpAccess, SSH_AUTHS, type SshAuth, SSL_MODES } from "../lib/types";
import { activate, loadTables, saveConnection } from "../store/conns";
import { privacy } from "../store/privacy";
import { toast } from "../store/toast";
import { Btn, DbIcon, envLabel, envToken, Hint, Icon, IconButton, TextField } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import {
  connectionAndPassword,
  draftFrom,
  mcpAccessFor,
  previewString,
  sslLabel,
  validate,
  withKind,
  withSslDefault,
  type ConnDraft,
} from "./connection";
import { DialogFrame, Dropdown, Field, MaskedField, Segmented, SuggestField, SwitchField } from "./controls";
import { ErrorBox } from "../ui/error";

const TEST_TIMEOUT_SECS = 10;

const MCP_LABEL: Record<McpAccess, "conn_form.mcp_off" | "conn_form.mcp_read_only" | "conn_form.mcp_confirm_write" | "conn_form.mcp_auto_write"> = {
  off: "conn_form.mcp_off",
  readOnly: "conn_form.mcp_read_only",
  confirmWrite: "conn_form.mcp_confirm_write",
  autoWrite: "conn_form.mcp_auto_write",
};

type TestStatus =
  | { kind: "idle" }
  | { kind: "testing" }
  | { kind: "success"; ms: number }
  | { kind: "failed"; error: string };

export function ConnectionFormDialog(props: {
  conn?: Connection;
  database?: string;
  open: boolean;
  onClose: () => void;
}) {
  // 打开时的快照:每次打开都会重建这个组件
  const editing = !!props.conn;
  const id = props.conn?.id ?? crypto.randomUUID();
  // 表单改过:Esc / × / 点遮罩先问「放弃修改?」
  const dirty = signal(false);
  return (
    <DialogFrame
      open={props.open}
      onClose={props.onClose}
      dirty={dirty()}
      title={editing ? t("conn_form.edit_title") : t("conn_form.new_title")}
      width={600}
      testID="conn-form"
    >
      <ConnectionForm
        conn={props.conn}
        database={props.database}
        id={id}
        editing={editing}
        onDone={props.onClose}
        onDirty={(v) => dirty.set(v)}
      />
    </DialogFrame>
  );
}

function ConnectionForm(props: {
  conn?: Connection;
  database?: string;
  id: string;
  editing: boolean;
  onDone: () => void;
  onDirty: (dirty: boolean) => void;
}) {
  const initial = draftFrom(props.conn, props.database);
  const draft = signal<ConnDraft>(initial);
  const test = signal<TestStatus>({ kind: "idle" });
  const error = signal<string | null>(null);
  let attempt = 0;
  let fadeTimer: ReturnType<typeof setTimeout> | undefined;
  cleanup(() => {
    attempt++;
    if (fadeTimer) clearTimeout(fadeTimer);
  });

  const d = () => draft();
  /** 改草稿都走这里:顺带告诉外框是否与打开时不同 */
  const replace = (next: ConnDraft) => {
    draft.set(next);
    props.onDirty((Object.keys(initial) as (keyof ConnDraft)[]).some((k) => next[k] !== initial[k]));
  };
  const set = (patch: Partial<ConnDraft>) => replace({ ...d(), ...patch });
  // 编辑已有连接时不自动改 SSL;新建时用户手动选过也不再跟着环境 / 类型变
  let sslTouched = props.editing;
  const sqlite = () => d().kind === "sqlite";
  const preview = () => {
    try {
      return previewString(d(), privacy.demo());
    } catch {
      return "";
    }
  };

  async function pickFile() {
    try {
      const path = await dialogsNative.pickFile(t("conn_form.pick_sqlite"), null, []);
      if (path) set({ filePath: path });
    } catch (e) {
      toast.error(errorText(e));
    }
  }

  async function pickKey() {
    try {
      const path = await dialogsNative.pickFile(t("conn_form.ssh_pick_key"), null, []);
      if (path) set({ sshKeyPath: path });
    } catch (e) {
      toast.error(errorText(e));
    }
  }

  const sshAuthLabel = (a: SshAuth) => t(`conn_form.ssh_auth_${a}`);

  async function runTest() {
    if (test().kind === "testing") return;
    const mine = ++attempt;
    if (fadeTimer) clearTimeout(fadeTimer);
    let conn: Connection;
    let password: string | null;
    try {
      ({ conn, password } = connectionAndPassword(d(), props.id, props.editing));
    } catch (e) {
      test.set({ kind: "failed", error: errorText(e) });
      return;
    }
    // 编辑时没改密码(null):由后端用已保存的密码测试,密码不经过界面
    test.set({ kind: "testing" });
    const started = Date.now();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(t("conn_form.timeout", { secs: TEST_TIMEOUT_SECS }))), TEST_TIMEOUT_SECS * 1000);
    });
    let result: TestStatus;
    try {
      await Promise.race([store.testConnection(conn, password), timeout]);
      result = { kind: "success", ms: Date.now() - started };
    } catch (e) {
      result = { kind: "failed", error: errorText(e) };
    } finally {
      clearTimeout(timer);
    }
    if (mine !== attempt) return;
    test.set(result);
    // 成功后几秒淡回 idle
    if (result.kind === "success") {
      fadeTimer = setTimeout(() => {
        if (mine === attempt && test().kind === "success") test.set({ kind: "idle" });
      }, 4000);
    }
  }

  function save() {
    let conn: Connection;
    let password: string | null;
    try {
      ({ conn, password } = connectionAndPassword(d(), props.id, props.editing));
    } catch (e) {
      error.set(errorText(e));
      return;
    }
    const invalid = validate(conn);
    if (invalid) {
      error.set(invalid);
      return;
    }
    let saved: Connection;
    try {
      saved = saveConnection(conn, password);
    } catch (e) {
      toast.error(t("conn_form.save_failed", { error: errorText(e) }));
      return;
    }
    activate(saved.id);
    void loadTables(saved.id);
    props.onDone();
  }

  const testIcon = () => {
    switch (test().kind) {
      case "idle":
        return "activity" as const;
      case "testing":
        return "loader-circle" as const;
      case "success":
        return "circle-check" as const;
      case "failed":
        return "circle-alert" as const;
    }
  };
  const testLabel = () => {
    switch (test().kind) {
      case "idle":
        return t("conn_form.test");
      case "testing":
        return t("conn_form.testing");
      case "success":
        return t("conn_form.test_success");
      case "failed":
        return t("conn_form.test_failed");
    }
  };
  /** 测试失败的完整报错(在底部按钮上方整段显示,不截断) */
  const testError = () => {
    const s = test();
    return s.kind === "failed" ? s.error : null;
  };
  const testNote = () => {
    const s = test();
    if (s.kind === "success") return { text: t("conn_form.test_success_note", { ms: s.ms }), color: "text-success" };
    return null;
  };

  /** 数据库下拉:打开时用表单当前参数临时连一次实例,列出库名 */
  const dbList = signal<{ state: "idle" | "loading" | "ok" | "error"; items: string[]; error?: string }>({
    state: "idle",
    items: [],
  });
  let dbAttempt = 0;
  let dbKey = "";
  async function loadDatabases() {
    const cur = d();
    // 库名本身不参与:输入库名时不必重新连;其余参数变了才重新拉
    const key = JSON.stringify([
      cur.kind,
      cur.host,
      cur.port,
      cur.user,
      cur.password,
      cur.ssl,
      cur.ssh,
      cur.sshHost,
      cur.sshPort,
      cur.sshUser,
      cur.sshAuth,
      cur.sshKeyPath,
      cur.sshSecret,
    ]);
    if (key === dbKey && (dbList().state === "ok" || dbList().state === "loading")) return;
    dbKey = key;
    const mine = ++dbAttempt;
    let conn: Connection;
    let password: string | null;
    try {
      ({ conn, password } = connectionAndPassword(d(), props.id, props.editing));
    } catch (e) {
      dbList.set({ state: "error", items: [], error: errorText(e) });
      return;
    }
    dbList.set({ state: "loading", items: [] });
    try {
      const items = await probeDatabases(conn, password);
      if (mine === dbAttempt) dbList.set({ state: "ok", items });
    } catch (e) {
      if (mine === dbAttempt) dbList.set({ state: "error", items: [], error: errorText(e) });
    }
  }

  return (
    <View class="min-h-0 shrink gap-4">
      {/* 字段区可滚动:开了 SSH 隧道后表单变高,底部按钮仍留在窗口内 */}
      <Scroll testID="conn-fields" class="min-h-0 shrink" contentClass="gap-4">
        <View class="flex-row gap-4">
          <Field label={t("conn_form.type")}>
            <Dropdown
              testID="conn-kind"
              items={DB_KINDS.map((k) => ({ value: k, title: KIND_LABEL[k], leading: () => <DbIcon kind={k} size={14} /> }))}
              value={d().kind}
              label={KIND_LABEL[d().kind]}
              accessibilityLabel={t("conn_form.type")}
              leading={<Icon name={`db-${d().kind}`} size={16} color="primary" />}
              onChange={(k) => replace(withSslDefault(withKind(d(), k as ConnDraft["kind"]), sslTouched))}
            />
          </Field>
          <Field label={t("conn_form.name")}>
            <TextField
              testID="conn-name"
              autoFocus
              value={d().name}
              placeholder={t("conn_form.name_placeholder")}
              onChange={({ value }) => set({ name: value })}
            />
          </Field>
        </View>

        <If when={sqlite()}>
          <Field label={t("conn_form.file_path")} class="">
            <View class="flex-row gap-2">
              <TextField
                testID="conn-file"
                class="flex-1"
                value={d().filePath}
                placeholder={t("conn_form.file_placeholder")}
                onChange={({ value }) => set({ filePath: value })}
              />
              <IconButton
                icon="folder-open"
                tooltip={t("conn_form.choose_file")}
                onPress={pickFile}
                color="foreground"
                class="h-8 w-8 border border-input"
              />
            </View>
          </Field>
        </If>

        <If when={!sqlite()}>
          <Field label={t("conn_form.env")} class="">
            <Segmented
              testID="conn-env"
              options={ENVS.map((e) => ({ value: e, label: envLabel(e), color: envToken(e) }))}
              value={d().env}
              onChange={(env) => replace(withSslDefault({ ...d(), env, mcpAccess: mcpAccessFor(d().mcpAccess, env) }, sslTouched))}
            />
          </Field>
        </If>

        <If when={!sqlite()}>
          <View class="flex-row gap-4">
            <Field label={t("conn_form.host")}>
              <TextField testID="conn-host" value={d().host} placeholder="127.0.0.1" onChange={({ value }) => set({ host: value })} />
            </Field>
            <Field label={t("conn_form.port")} class="shrink-0" style={{ width: 132 }}>
              <TextField
                testID="conn-port"
                value={d().port}
                placeholder="5432"
                keyboardType="number-pad"
                onChange={({ value }) => set({ port: value })}
              />
            </Field>
          </View>
          <View class="flex-row gap-4">
            <Field label={t("conn_form.user")}>
              <TextField testID="conn-user" value={d().user} placeholder="postgres" onChange={({ value }) => set({ user: value })} />
            </Field>
            <Field label={t("conn_form.password")}>
              <MaskedField
                testID="conn-password"
                value={d().password}
                placeholder={props.editing ? t("conn_form.password_keep") : t("conn_form.password_none")}
                onChange={({ value }) => set({ password: value })}
              />
            </Field>
          </View>
          <View class="flex-row gap-4">
            <Field label={t("conn_form.database")}>
              <SuggestField
                testID="conn-database"
                value={d().database}
                placeholder="postgres"
                onChange={(database) => set({ database })}
                onOpen={() => void loadDatabases()}
                items={dbList().items}
                state={dbList().state}
                error={dbList().error}
                loadingText={t("conn_form.db_loading")}
                emptyText={t("conn_form.db_none")}
                toggleLabel={t("conn_form.db_pick")}
              />
            </Field>
            <Field label={t("conn_form.ssl_mode")} class="shrink-0" style={{ width: 200 }}>
              <Dropdown
                testID="conn-ssl"
                items={SSL_MODES.map((m) => ({ value: m, title: sslLabel(m) }))}
                value={d().ssl}
                label={sslLabel(d().ssl)}
                accessibilityLabel={t("conn_form.ssl_mode")}
                tooltip={d().kind === "redis" ? t("conn_form.ssl_redis_hint") : t("conn_form.ssl_hint")}
                leading={<Icon name={d().ssl === "disable" ? "lock-open" : "lock"} size={15} color="foreground" />}
                onChange={(m) => {
                  sslTouched = true;
                  set({ ssl: m as ConnDraft["ssl"] });
                }}
              />
            </Field>
          </View>
        </If>


        <If when={!sqlite()}>
          <View class="gap-3">
            <SwitchField
              testID="conn-ssh"
              checked={d().ssh}
              label={t("conn_form.ssh")}
              onChange={(ssh) => set({ ssh })}
            />
            <If when={d().ssh}>
              <View testID="conn-ssh-fields" class="gap-3 rounded-(--radius) border border-border bg-background px-3.5 py-3">
                <View class="flex-row gap-4">
                  <Field label={t("conn_form.ssh_host")}>
                    <TextField
                      testID="conn-ssh-host"
                      value={d().sshHost}
                      placeholder={t("conn_form.ssh_host_placeholder")}
                      onChange={({ value }) => set({ sshHost: value })}
                    />
                  </Field>
                  <Field label={t("conn_form.port")} class="shrink-0" style={{ width: 132 }}>
                    <TextField
                      testID="conn-ssh-port"
                      value={d().sshPort}
                      placeholder="22"
                      keyboardType="number-pad"
                      onChange={({ value }) => set({ sshPort: value })}
                    />
                  </Field>
                </View>
                <View class="flex-row gap-4">
                  <Field label={t("conn_form.ssh_user")}>
                    <TextField
                      testID="conn-ssh-user"
                      value={d().sshUser}
                      placeholder={t("conn_form.ssh_user_placeholder")}
                      onChange={({ value }) => set({ sshUser: value })}
                    />
                  </Field>
                  <Field label={t("conn_form.ssh_auth")} class="shrink-0" style={{ width: 240 }}>
                    <Segmented
                      testID="conn-ssh-auth"
                      options={SSH_AUTHS.map((a) => ({ value: a, label: sshAuthLabel(a) }))}
                      value={d().sshAuth}
                      onChange={(sshAuth) => set({ sshAuth })}
                    />
                  </Field>
                </View>
                <Field label={t("conn_form.ssh_proxy_jump")} class="">
                  <TextField
                    testID="conn-ssh-jump"
                    value={d().sshProxyJump}
                    placeholder={t("conn_form.ssh_proxy_jump_placeholder")}
                    onChange={({ value }) => set({ sshProxyJump: value })}
                  />
                </Field>
                <If when={d().sshAuth === "key"}>
                  <Field label={t("conn_form.ssh_key_path")} class="">
                    <View class="flex-row gap-2">
                      <TextField
                        testID="conn-ssh-key"
                        class="flex-1"
                        value={d().sshKeyPath}
                        placeholder={t("conn_form.ssh_key_placeholder")}
                        onChange={({ value }) => set({ sshKeyPath: value })}
                      />
                      <IconButton
                        icon="folder-open"
                        tooltip={t("conn_form.choose_file")}
                        onPress={pickKey}
                        color="foreground"
                        class="h-8 w-8 border border-input"
                      />
                    </View>
                  </Field>
                </If>
                <If when={d().sshAuth !== "agent"}>
                  <Field label={d().sshAuth === "key" ? t("conn_form.ssh_passphrase") : t("conn_form.ssh_password")} class="">
                    <MaskedField
                      testID="conn-ssh-secret"
                      value={d().sshSecret}
                      placeholder={
                        props.editing
                          ? t("conn_form.password_keep")
                          : d().sshAuth === "key"
                            ? t("conn_form.ssh_passphrase_none")
                            : t("conn_form.password_none")
                      }
                      onChange={({ value }) => set({ sshSecret: value })}
                    />
                  </Field>
                </If>
                <Hint class={FS.xs}>{t("conn_form.ssh_hint")}</Hint>
              </View>
            </If>
          </View>
        </If>

        {/* MCP 访问:第一期不提供 Redis;「可写(免确认)」只给本地库 */}
        <If when={d().kind !== "redis"}>
          <Field label={t("conn_form.mcp_access")} class="">
            <View class="gap-1.5">
              <Dropdown
                testID="conn-mcp"
                style={{ width: 240 }}
                items={MCP_ACCESSES.filter((a) => a !== "autoWrite" || d().env === "local").map((a) => ({
                  value: a,
                  title: t(MCP_LABEL[a]),
                }))}
                value={d().mcpAccess}
                label={t(MCP_LABEL[d().mcpAccess])}
                accessibilityLabel={t("conn_form.mcp_access")}
                onChange={(v) => set({ mcpAccess: mcpAccessFor(v as McpAccess, d().env) })}
              />
              <If when={d().env === "prod" && d().mcpAccess !== "off"}>
                <View testID="conn-mcp-prod-warning" class="flex-row items-center gap-1.5">
                  <Icon name="triangle-alert" size={12} color="warning" />
                  <Text class={`${FS.xs} text-muted-foreground`}>{t("conn_form.mcp_prod_warning")}</Text>
                </View>
              </If>
            </View>
          </Field>
        </If>

        <View class="flex-row items-center gap-2.5 rounded-(--radius) border border-border bg-background px-3.5 py-3">
          <Icon name="link-2" size={14} color="fg-faint" />
          <Text testID="conn-preview" class={`${FS.xs} ${MONO} flex-1 text-muted-foreground line-clamp-1`}>
            {preview()}
          </Text>
        </View>
      </Scroll>

      <If when={error()}>
        {(e) => <ErrorBox testID="conn-error" text={e()} />}
      </If>

      <If when={testError()}>
        {(e) => <ErrorBox testID="conn-test-error" mono text={e()} />}
      </If>

      <View class="flex-row items-center justify-between gap-3 pt-2">
        <View class="min-w-0 flex-1 flex-row items-center gap-3">
          <Btn
            testID="conn-test"
            variant="outline"
            icon={testIcon()}
            label={testLabel()}
            loading={test().kind === "testing"}
            onPress={runTest}
          />
          <If when={testNote()}>
            {(n) => (
              <Text testID="conn-test-note" class={`${FS.xs} flex-1 font-semibold line-clamp-1 ${n().color}`}>
                {n().text}
              </Text>
            )}
          </If>
        </View>
        <View class="shrink-0 flex-row gap-2">
          <Btn variant="ghost" label={t("conn_form.cancel")} onPress={props.onDone} testID="conn-cancel" />
          <Btn variant="primary" label={t("conn_form.save")} onPress={save} testID="conn-save" />
        </View>
      </View>
    </View>
  );
}
