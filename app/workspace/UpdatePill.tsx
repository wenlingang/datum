// 状态栏右侧的新版本提示:可更新(未跳过)/ 下载中 / 安装中 / 安装失败时显示一个小标签,
// 点开是更新面板(说明 + 立即更新 / 跳过此版本)。点面板外关闭即「稍后」,标签保留。
// 状态都在 store/update.ts,这里只读派生值。

import { openUrl, signal, Text, View } from "nsh";
import { Button, Popover, TextView } from "nsh/base";
import { t } from "nsh/i18n";
import { ConfirmFrame } from "../dialogs/controls";
import { installConfirm, installUpdate, pendingWork, promptVersion, requestInstall, retryUpdate, skipVersion, updatePanel, updates } from "../store/update";
import { Btn, tip } from "../ui/kit";
import { FS } from "../ui/text";

const POPUP = "rounded-(--radius-lg) border border-border bg-popover shadow-lg";

/** 更新说明的最大高度(约 5 行),超出部分底部渐隐。 */
const NOTES_MAX_HEIGHT = 100;

/** 失败原因在标签里最多显示的字数(全文在提示里),保证「重试」不被挤掉。 */
const REASON_MAX = 40;

const shortReason = (error: string) => {
  const chars = Array.from(error.replace(/\s+/g, " ").trim());
  return chars.length > REASON_MAX ? `${chars.slice(0, REASON_MAX).join("")}…` : chars.join("");
};

const releasePage = (version: string) => `https://github.com/wenlingang/datum/releases/tag/v${version}`;

export function UpdatePill() {
  const s = () => updates.status();
  /** 说明比框高(被截断)时才显示底部渐隐 */
  const notesClipped = signal(false);
  const available = () => {
    const x = s();
    return x.kind === "available" ? x.update : null;
  };
  const label = (version: string) => {
    const x = s();
    if (x.kind === "downloading")
      return x.pct == null ? t("workspace.update_downloading_unknown", { version }) : t("workspace.update_downloading", { version, pct: x.pct });
    if (x.kind === "checking") return t("workspace.update_checking");
    if (x.kind === "installing") return t("workspace.update_installing");
    if (x.kind === "failed")
      return x.error ? t("workspace.update_failed_pill_reason", { error: shortReason(x.error) }) : t("workspace.update_failed_pill");
    return t("workspace.update_pill", { version });
  };
  const failed = () => s().kind === "failed";
  /** 失败时的完整原因(悬停提示) */
  const failTip = () => {
    const x = s();
    return x.kind === "failed" && x.error ? tip(t("workspace.update_failed_tip", { error: x.error })) : undefined;
  };
  // 标签就是 Popover 的 trigger,按下由 Popover 报告开关(按钮上再挂 onPress 会切换两次)。
  // 失败:按下 = 重新检查;可更新:开关面板;下载 / 安装中:不打开
  const onOpenChange = (open: boolean) => {
    if (failed()) {
      if (open) void retryUpdate();
      return;
    }
    updatePanel.set(open && available() !== null);
  };

  return (
    <>
    <ConfirmFrame
      testID="update-confirm"
      open={installConfirm.open()}
      onClose={() => installConfirm.set(false)}
      title={t("workspace.update_confirm_title")}
      icon="triangle-alert"
      iconColor="warning"
      cancelLabel={t("workspace.update_cancel")}
      confirmLabel={t("workspace.update_install")}
      confirmTestID="update-confirm-ok"
      onConfirm={() => {
        installConfirm.set(false);
        void installUpdate();
      }}
    >
      <Text class={`${FS.sm} text-foreground`}>{t("workspace.update_confirm_body", { staged: pendingWork().staged, running: pendingWork().running })}</Text>
    </ConfirmFrame>
    <If when={promptVersion()}>
      {(version) => (
        <Popover
          open={updatePanel.open() && available() !== null}
          onOpenChange={(e) => onOpenChange(e.open)}
          placement="top"
          align="end"
          offset={6}
          popupClass={POPUP}
          trigger={
            <Button
              testID="update-pill"
              tooltip={failTip()}
              class={`mr-2 h-5 shrink-0 flex-row items-center gap-1.5 rounded-full px-2 ${failed() ? "bg-negative/15" : "bg-primary/15"} hover:opacity-90`}
            >
              <If when={!failed()}>
                <View class="size-1.5 rounded-full bg-primary" />
              </If>
              <Text class={`${FS.xs} font-semibold ${failed() ? "text-negative" : "text-link"}`}>{label(version())}</Text>
            </Button>
          }
        >
          <If when={available()}>
            {(u) => (
              <View testID="update-panel" class="w-80 gap-3 p-3.5">
                <View class="gap-0.5">
                  <Text class={`${FS.base} font-bold text-foreground`}>{t("workspace.update_title", { version: u().version })}</Text>
                  <Text class={`${FS.sm} text-muted-foreground`}>{t("workspace.update_current", { version: updates.version() ?? "" })}</Text>
                </View>
                <If when={u().notes?.trim() ? u().notes : null}>
                  {(notes) => (
                    <View testID="update-notes" class="relative overflow-hidden rounded-(--radius) bg-raised px-2.5 py-2" style={{ maxHeight: NOTES_MAX_HEIGHT }}>
                      <View onLayout={({ bounds }) => notesClipped.set(bounds.size.height > NOTES_MAX_HEIGHT - 16)}>
                        <TextView markdown={notes()} options={{ html: false }} class={`${FS.sm} leading-5 text-fg-soft`} />
                      </View>
                      {/* 超出部分渐隐;完整内容在「完整说明」 */}
                      <If when={notesClipped()}>
                        <View class="pointer-events-none absolute bottom-0 left-0 right-0 h-5 bg-linear-to-b from-raised/0 to-raised" />
                      </If>
                    </View>
                  )}
                </If>
                <View class="flex-row items-center gap-1.5">
                  <Btn
                    testID="update-install"
                    variant="primary"
                    small
                    label={u().canInstall ? t("workspace.update_install") : t("workspace.update_download_page")}
                    onPress={() => (u().canInstall ? requestInstall() : void installUpdate())}
                  />
                  <Btn testID="update-skip" variant="outline" small label={t("workspace.update_skip")} onPress={() => skipVersion(u().version)} />
                  <View class="flex-1" />
                  <Btn
                    testID="update-full-notes"
                    variant="ghost"
                    small
                    icon="file-text"
                    label={t("workspace.update_full_notes")}
                    onPress={() => void openUrl(releasePage(u().version)).catch(() => {})}
                  />
                </View>
              </View>
            )}
          </If>
        </Popover>
      )}
    </If>
    </>
  );
}
