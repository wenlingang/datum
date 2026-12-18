// 底部状态栏:连接状态 + 当前 tab 的统计 / 分页(TabStatus)+ 版本号;品牌洗色与上缘渐变发丝线。
// 对应 GPUI 版 workspace/chrome.rs 的 render_status_bar。

import { Text, View } from "nsh";
import { t } from "nsh/i18n";
import { prefsStore } from "../lib/native";
import { KIND_LABEL } from "../lib/types";
import { conns, reconnect } from "../store/conns";
import { workspace } from "../store/workspace";
import { TabStatus } from "../tab";
import { BrandLine, BrandWash, Btn, Dot, Icon } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import { UpdatePill } from "./UpdatePill";

const VERSION = prefsStore.appVersion();

/** 连接状态 → 圆点颜色 / 文案(none = 选中了但从未连接)。 */
const DOT = { connected: "success", connecting: "fg-faint", lost: "negative", none: "fg-faint" } as const;
const LABEL = {
  connected: "workspace.connected",
  connecting: "workspace.status_connecting",
  lost: "workspace.status_lost",
  none: "workspace.status_not_connected",
} as const;

export function StatusBar() {
  return (
    <View class="relative h-7 shrink-0 border-t border-border bg-status-bar">
      <BrandWash mirror />
      <View class="flex-1 flex-row items-center justify-between pl-3.5 pr-2.5">
        <If when={workspace.headConn()}>
          {(c) => (
            <View class="shrink-0 flex-row items-center gap-1.5 pr-2.5" testID="status-conn">
              <If when={conns.state(c().id) === "connecting"} else={<Dot color={DOT[conns.state(c().id) ?? "none"]} />}>
                <Icon name="loader-circle" size={11} />
              </If>
              <Text class={`${FS.xs}`} classList={{ "text-negative": conns.state(c().id) === "lost", "text-muted-foreground": conns.state(c().id) !== "lost" }}>
                {t(LABEL[conns.state(c().id) ?? "none"])}
              </Text>
              <Text class={`${FS.xs} ${MONO} text-fg-faint`}>{KIND_LABEL[c().kind]}</Text>
              <If when={conns.state(c().id) === "lost"}>
                <Btn testID="status-reconnect" small variant="outline" icon="refresh-cw" label={t("workspace.reconnect")} onPress={() => void reconnect(c().id)} />
              </If>
            </View>
          )}
        </If>
        {/* 中段归当前 tab:左侧行列数 / 耗时,右侧分页(TabStatus 自己左右排布) */}
        <View class="min-w-0 flex-1 flex-row items-center overflow-hidden">
          <TabStatus />
        </View>
        <UpdatePill />
        <Text class={`${FS.xs} ${MONO} shrink-0 pl-2.5 text-fg-faint`}>v{VERSION}</Text>
      </View>
      <BrandLine mirror top />
    </View>
  );
}
