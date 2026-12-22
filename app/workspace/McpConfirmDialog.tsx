// MCP 写确认弹窗:AI 客户端要在某连接上执行写语句时弹出,显示来源、连接与环境、SQL、预计影响行数与风险标记。
// 「执行」放行、「拒绝」或 Esc 拒绝;多条排队时先处理第一条。样式沿用 tab/RiskDialog 的风险徽章与只读编辑器。

import { cleanup, effect, signal, Text, View } from "nsh";
import { Editor } from "nsh/base";
import { t } from "nsh/i18n";
import { ConfirmFrame } from "../dialogs/controls";
import type { McpRequest } from "../lib/types";
import { mcpQueue, respondMcp } from "../store/mcp";
import { EnvBadge, Icon } from "../ui/kit";
import { FS } from "../ui/text";

function Body(props: { r: McpRequest }) {
  const r = () => props.r;
  const lines = () => Math.min(10, Math.max(1, r().sql.split("\n").length));
  return (
    <View class="min-h-0 shrink gap-3">
      <View class="flex-row flex-wrap items-center gap-1.5">
        <Text testID="mcp-confirm-source" class={`${FS.sm} text-muted-foreground`}>
          {t("mcp.confirm_source", { client: r().client, conn: r().connName })}
        </Text>
        <EnvBadge env={r().env} />
      </View>
      <View class="overflow-hidden rounded-(--radius) border border-border">
        <If when={r().risks.length > 0}>
          <View class="flex-row flex-wrap gap-1.5 border-b border-border bg-background px-2 py-1">
            <Each of={r().risks}>
              {(f) => (
                <View
                  class="flex-row gap-1.5 self-start rounded-full px-2"
                  classList={{ "bg-destructive": f().level === "danger", "bg-warning": f().level !== "danger" }}
                >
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
              )}
            </Each>
          </View>
        </If>
        <Editor
          testID="mcp-confirm-sql"
          class="bg-editor"
          style={{ height: lines() * 20 + 16 }}
          value={r().sql}
          readOnly
          lineNumbers={false}
          folding={false}
          softWrap
          activeLine={false}
          language="sql"
          fontSize={13}
        />
        <If when={r().affected !== null}>
          <View class="flex-row items-center gap-1.5 border-t border-border bg-background px-2.5 py-2">
            <Icon name="table" size={12} color="muted-foreground" />
            <Text testID="mcp-confirm-affected" class={`${FS.xs} text-muted-foreground`}>
              {t("mcp.confirm_affected", { count: (r().affected ?? 0).toLocaleString() })}
            </Text>
          </View>
        </If>
      </View>
      <View class="flex-row items-center gap-3">
        <Text class={`${FS.xs} min-w-0 flex-1 text-fg-faint`}>{t("mcp.confirm_timeout")}</Text>
        <If when={mcpQueue.waiting() > 0}>
          <Text testID="mcp-confirm-queue" class={`${FS.xs} text-muted-foreground`}>
            {t("mcp.confirm_queue", { count: mcpQueue.waiting() })}
          </Text>
        </If>
      </View>
    </View>
  );
}

/** 换到另一条请求后,「执行」要等这么久才可点:防止前一条超时被撤下的瞬间,误批准刚换上来、还没看过的那条。 */
const ARM_DELAY_MS = 800;

/** 挂在应用根部:队列里有请求就弹队首。 */
export function McpConfirmDialog() {
  const head = () => mcpQueue.head();
  // 「执行」只对已经显示满 ARM_DELAY_MS 的那条请求生效(按 id 绑定,不按点击时的队首)
  const armedFor = signal<string | null>(null);
  effect(() => {
    const id = head()?.id ?? null;
    if (!id) return;
    const timer = setTimeout(() => armedFor.set(id), ARM_DELAY_MS);
    cleanup(() => clearTimeout(timer));
  });
  const armed = () => {
    const r = head();
    return r !== null && armedFor() === r.id;
  };
  const danger = () => head()?.risks.some((x) => x.level === "danger") ?? false;
  return (
    <ConfirmFrame
      testID="mcp-confirm"
      open={head() !== null}
      onClose={() => {
        const r = head();
        if (r) respondMcp(r.id, false);
      }}
      title={t("mcp.confirm_title")}
      icon="triangle-alert"
      iconColor={danger() ? "destructive" : "warning"}
      cancelLabel={t("mcp.reject")}
      cancelTestID="mcp-reject"
      confirmLabel={t("mcp.execute")}
      confirmTestID="mcp-execute"
      confirmVariant={danger() ? "danger" : "primary"}
      confirmDisabled={!armed()}
      onConfirm={() => {
        const r = head();
        if (r && armed()) respondMcp(r.id, true);
      }}
    >
      {/* 按 id 重建:换到下一条时编辑器内容跟着换 */}
      <Each of={head() ? [head()!] : []} key={(r) => r.id}>
        {(r) => <Body r={r()} />}
      </Each>
    </ConfirmFrame>
  );
}
