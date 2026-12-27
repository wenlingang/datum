// 无标签页时的空白工作区。对应 GPUI 版 workspace/chrome.rs 的 empty_workspace。

import { Image, Text, View } from "nsh";
import { t } from "nsh/i18n";
import appIcon from "../assets/app-icon.png";
import { openConnectionForm } from "../dialogs";
import { conns } from "../store/conns";
import { workspace } from "../store/workspace";
import { Btn } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import { newQuery } from "./commands";

/** 空白页的三种情形:还没有连接 → 引导新建连接;有连接但没选中 → 提示去左侧选;选中了 → 新建查询。 */

export function EmptyWorkspace() {
  const noConn = () => conns.list().length === 0;
  const hasHead = () => !!workspace.headConn();
  const hint = () => (noConn() ? t("workspace.empty_hint_no_conn") : hasHead() ? t("workspace.empty_hint") : t("workspace.empty_hint_pick_conn"));
  return (
    <View class="flex-1 items-center justify-center gap-1 bg-editor p-6" testID="empty-workspace">
      <Image src={appIcon} style={{ width: 112, height: 112, opacity: 0.92 }} />
      <Text class={`${FS.sm} ${MONO} mt-6 font-bold text-fg-soft`}>{t("workspace.ready")}</Text>
      <Text testID="empty-hint" class={`${FS.sm} mt-1.5 text-center text-fg-faint`}>
        {hint()}
      </Text>
      <If when={noConn()}>
        <View class="mt-4">
          <Btn
            variant="primary"
            small
            icon="plus"
            label={t("workspace.new_connection_ellipsis")}
            onPress={() => openConnectionForm()}
            testID="empty-new-conn"
          />
        </View>
      </If>
      <If when={hasHead()}>
        <View class="mt-4">
          <Btn variant="primary" small icon="terminal" label={t("workspace.new_sql_query")} onPress={newQuery} testID="empty-new-query" />
        </View>
      </If>
    </View>
  );
}
