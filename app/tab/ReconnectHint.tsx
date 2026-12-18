// tab 错误区里的「重新连接」:连接的用户会话断了时出现在错误文案下面。

import { View } from "nsh";
import { t } from "nsh/i18n";
import { conns, reconnect } from "../store/conns";
import { Btn } from "../ui/kit";

export function ReconnectHint(props: { connId: string }) {
  return (
    <If when={conns.state(props.connId) === "lost"}>
      <View class="flex-row px-3 pb-2">
        <Btn
          testID="query-reconnect"
          small
          variant="primary"
          icon="refresh-cw"
          label={t("workspace.reconnect")}
          onPress={() => void reconnect(props.connId)}
        />
      </View>
    </If>
  );
}
