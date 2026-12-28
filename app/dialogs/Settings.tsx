// 设置:AI 服务商(多服务商 + 模型)/ 知识库 / 数据与隐私 / MCP 服务 / 外观(语言、主题、字体、字号、粗细、行数上限)/ 快捷键 / 关于与更新。
// 对应 GPUI 版 dialogs/settings.rs。

import { cleanup, Scroll, signal, Text, View, type JSX, type KeyEvent, type Signal, type ViewRef } from "nsh";
import { AlertDialog, Avatar, Button } from "nsh/base";
import { t, type TranslationKey } from "nsh/i18n";
import { ai, chat, dialogsNative, errorText, journal, mcp } from "../lib/native";
import type { LanguagePreference, McpStatus, ProviderConfig, ThemePreference } from "../lib/types";
import {
  currentPrefs,
  FONT_FAMILIES,
  FONT_SIZES,
  FONT_WEIGHTS,
  MAX_ROWS_CEILING,
  MAX_ROWS_OPTIONS,
  normalizeMaxRows,
  updatePrefs,
} from "../store/prefs";
import { checkUpdatesInline, requestInstall, skippedVersion, unskipVersion, updates } from "../store/update";
import { journalSettings, saveJournalSettings } from "../store/journal";
import { toast } from "../store/toast";
import { Btn, color, Hint, Icon, IconButton, NavRow, SectionLabel, TextField, SearchField, type IconName } from "../ui/kit";
import { FS, MONO } from "../ui/text";
import {
  aiSettings,
  knowledgeDoc,
  mergeModels,
  mutateAi,
  mutateProvider,
  providerOf,
  providerSubtitle,
  reloadAiSettings,
} from "./aiSettings";
import { ActionMenu, CheckBox, DialogFrame, Dropdown, MaskedField, SwitchField } from "./controls";
import type { SettingsSection } from "./state";
import { CopyButton, ErrorText } from "../ui/error";
import {
  ACTIONS,
  conflictOf,
  isOverridden,
  keystrokeOf,
  labelOf,
  resetAllShortcuts,
  resetShortcut,
  setRecording,
  setShortcut,
  shortcutOf,
  type ActionDef,
  type ActionGroup,
} from "../store/keymap";
import { privacy, setDemoMode } from "../store/privacy";

const SECTIONS: { id: SettingsSection; icon: IconName; key: TranslationKey }[] = [
  { id: "ai", icon: "sparkles", key: "settings.section_ai" },
  { id: "knowledge", icon: "file-text", key: "settings.section_knowledge" },
  { id: "privacy", icon: "lock", key: "settings.section_privacy" },
  { id: "mcp", icon: "terminal", key: "mcp.section" },
  { id: "appearance", icon: "type", key: "settings.section_appearance" },
  { id: "keymap", icon: "key-round", key: "settings.section_keymap" },
  { id: "about", icon: "info", key: "settings.section_about" },
];

const sectionTitle = (id: SettingsSection) => {
  const key = SECTIONS.find((s) => s.id === id)?.key;
  return key ? t(key) : "";
};

/** 表单标签列宽度 */
const LABEL_W = 76;

interface Notice {
  ok: boolean;
  text: string;
}

type Probe = { state: "running" } | { state: "ok" } | { state: "failed"; error: string };

export function SettingsDialog(props: { section: SettingsSection; open: boolean; onClose: () => void }) {
  return (
    <DialogFrame open={props.open} onClose={props.onClose} title={t("settings.title")} width={980} testID="settings">
      <SettingsView section={props.section} />
    </DialogFrame>
  );
}

function SettingsView(props: { section: SettingsSection }) {
  reloadAiSettings();
  // 初始分区只取打开时的值
  const section = signal<SettingsSection>(props.section);
  const notice = signal<Notice | null>(null);
  const current = aiSettings().current?.providerId;
  const selected = signal<string | null>(
    (current && providerOf(current) ? current : null) ?? aiSettings().providers[0]?.id ?? null,
  );

  const ctx: Ctx = { notice, selected };

  return (
    <View class="flex-row items-stretch" style={{ height: 620 }}>
      <View class="shrink-0 gap-1 border-r border-border pr-4" style={{ width: 168 }}>
        <Each of={SECTIONS} key={(s) => s.id}>
          {(s) => (
            <NavRow
              testID={`settings-section-${s().id}`}
              label={t(s().key)}
              icon={s().icon}
              selected={section() === s().id}
              onPress={() => {
                section.set(s().id);
                notice.set(null);
              }}
            />
          )}
        </Each>
      </View>
      <If
        when={section() === "ai"}
        else={
          <View class="min-w-0 flex-1 gap-3 pl-6">
            <SectionLabel>{sectionTitle(section())}</SectionLabel>
            <Scroll class="flex-1" contentClass="pb-2">
              <If when={section() === "knowledge"}>
                <KnowledgeSection ctx={ctx} />
              </If>
              <If when={section() === "privacy"}>
                <PrivacySection ctx={ctx} />
              </If>
              <If when={section() === "mcp"}>
                <McpSection />
              </If>
              <If when={section() === "appearance"}>
                <AppearanceSection />
              </If>
              <If when={section() === "keymap"}>
                <KeymapSection />
              </If>
              <If when={section() === "about"}>
                <AboutSection />
              </If>
            </Scroll>
          </View>
        }
      >
        <View class="min-w-0 flex-1 pl-6">
          <AiSection ctx={ctx} />
        </View>
      </If>
    </View>
  );
}

interface Ctx {
  notice: Signal<Notice | null>;
  selected: Signal<string | null>;
}

function NoticeLine(props: { ctx: Ctx }) {
  return (
    <If when={props.ctx.notice()}>
      {(n) => (
        <Text testID="settings-notice" class={`${FS.sm} ${n().ok ? "text-muted-foreground" : "text-negative"}`}>
          {n().text}
        </Text>
      )}
    </If>
  );
}

/** 标签 + 控件的一行。 */
function Row(props: { label: string; children: JSX.Element }) {
  return (
    <View class="flex-row items-center gap-3">
      <Text class={`${FS.sm} shrink-0 text-muted-foreground`} style={{ width: LABEL_W }}>
        {props.label}
      </Text>
      <View class="min-w-0 flex-1">{props.children}</View>
    </View>
  );
}

/** 带边框的分组卡片:标题 + 内容。 */
function Card(props: { title: string; right?: JSX.Element; children: JSX.Element; class?: string }) {
  return (
    <View class={`rounded-(--radius-lg) border border-border bg-panel p-4 ${props.class ?? "gap-3.5"}`}>
      <View class="flex-row items-center gap-2">
        <Text class={`${FS.sm} font-semibold text-foreground`}>{props.title}</Text>
        {props.right}
      </View>
      {props.children}
    </View>
  );
}

// ---------------------------------------------------------------- AI 服务商

/** 协议展示名(随 core 语言;读偏好语言以便切换语言后刷新)。 */
function protocolOptions() {
  void currentPrefs().language;
  try {
    return dialogsNative.aiProtocols();
  } catch {
    return [
      { id: "openai", label: "OpenAI" },
      { id: "anthropic", label: "Anthropic" },
      { id: "gemini", label: "Gemini" },
    ];
  }
}

function protocolLabel(id: string) {
  return protocolOptions().find((p) => p.id === id)?.label ?? id;
}

// 服务商头像的品牌色是数据色(各家品牌),不随主题变化;OpenAI 兼容用主色。
const BRAND: Record<string, string> = { anthropic: "#d97757", gemini: "#3b82f6" };

/** 服务商头像:nsh/base 的 Avatar,单字母放在 fallback 里(Avatar 自己取名字首字母会取两个),品牌色走 fallbackStyle。 */
function ProviderAvatar(props: { provider: ProviderConfig; size: number }) {
  const tone = () => BRAND[props.provider.protocol] ?? color("primary");
  const initial = () => props.provider.name.trim().charAt(0).toUpperCase() || "?";
  return (
    <Avatar
      name={props.provider.name}
      accessibilityLabel=""
      class="shrink-0"
      style={{ width: props.size, height: props.size }}
      fallbackClass="items-center justify-center"
      fallbackStyle={{ borderRadius: props.size * 0.3, backgroundColor: `${tone().slice(0, 7)}29` }}
      fallback={
        <Text class="font-bold" style={{ color: tone(), fontSize: props.size * 0.45 }}>
          {initial()}
        </Text>
      }
    />
  );
}

const nameOf = (p: ProviderConfig) => (p.name.trim() === "" ? t("settings.unnamed") : p.name);

function AiSection(props: { ctx: Ctx }) {
  const { notice, selected } = props.ctx;

  function select(id: string | null) {
    selected.set(id);
    notice.set(null);
  }

  function addProvider(preset: { name: string; protocol: string; baseUrl: string } | null) {
    const id = crypto.randomUUID();
    const provider: ProviderConfig = {
      id,
      name: preset?.name ?? t("settings.custom_provider_name"),
      protocol: preset?.protocol ?? "openai",
      baseUrl: preset?.baseUrl ?? "",
      apiKey: "",
      enabled: true,
      models: [],
    };
    const err = mutateAi((s) => ({ ...s, providers: [...s.providers, provider] }));
    select(id);
    if (err) notice.set({ ok: false, text: err });
  }

  const presets = () => {
    void currentPrefs().language;
    try {
      return chat.presets().map((p) => ({ name: p.displayName, protocol: p.protocol, baseUrl: p.baseUrl }));
    } catch {
      return [];
    }
  };

  return (
    <View class="flex-1 flex-row items-start">
      <View class="h-full shrink-0 border-r border-border pr-4" style={{ width: 220 }}>
        <View class="pb-2.5">
          <SectionLabel>{t("settings.providers")}</SectionLabel>
        </View>
        <Scroll class="min-h-0 flex-1" contentClass="gap-1">
          <Each of={aiSettings().providers} key={(p) => p.id}>
            {(p) => {
              const isSelected = () => selected() === p().id;
              const inUse = () => aiSettings().current?.providerId === p().id;
              return (
                <Button
                  testID={`provider-${p().id}`}
                  accessibilityLabel={nameOf(p())}
                  selected={isSelected()}
                  onPress={() => select(p().id)}
                  // hover: 优先级高于 selected:,只给未选中项加悬停底色
                  class={`h-12 flex-row items-center gap-2.5 rounded-(--radius-lg) px-2.5 ${isSelected() ? "bg-raised" : "hover:bg-list-hover"}`}
                  classList={{ "opacity-50": !p().enabled }}
                >
                  <ProviderAvatar provider={p()} size={28} />
                  <View class="min-w-0 flex-1 gap-0.5">
                    <Text class={`${FS.sm} font-medium text-foreground line-clamp-1`}>
                      {nameOf(p())}
                    </Text>
                    <Text class={`${FS.xs} text-fg-faint line-clamp-1`}>
                      {providerSubtitle(p(), protocolLabel(p().protocol))}
                    </Text>
                  </View>
                  <If when={inUse()}>
                    <View class="shrink-0 rounded-full bg-ai" style={{ width: 7, height: 7 }} />
                  </If>
                </Button>
              );
            }}
          </Each>
        </Scroll>
        <View class="pt-3">
          <ActionMenu
            testID="provider-add"
            actions={[
              ...presets().map((p) => ({ label: p.name, onSelect: () => addProvider(p) })),
              { label: t("settings.custom_openai"), onSelect: () => addProvider(null), separatorBefore: true },
            ]}
            trigger={
              <View class="h-7 flex-row items-center justify-center gap-1.5 rounded-(--radius) border border-input hover:bg-list-hover">
                <Icon name="plus" size={13} color="foreground" />
                <Text class={`${FS.xs} font-medium text-foreground`}>{t("settings.add_provider")}</Text>
              </View>
            }
          />
        </View>
      </View>
      <Scroll class="h-full min-w-0 flex-1" contentClass="pl-6 pr-1 pb-4">
        <If
          when={providerOf(selected())}
          else={
            <View class="items-center justify-center gap-2 pt-48">
              <Icon name="sparkles" size={28} color="ai" />
              <Text class={`${FS.base} text-foreground`}>{t("settings.no_providers")}</Text>
              <Text class={`${FS.sm} text-center text-fg-faint`}>{t("settings.no_providers_hint")}</Text>
            </View>
          }
        >
          {/* 按服务商 id 重建:切换服务商时清掉搜索词与手输模型名 */}
          <Each of={selected() ? [selected() as string] : []} key={(id) => id}>
            {(id) => <ProviderDetail id={id()} ctx={props.ctx} onDeleted={select} />}
          </Each>
        </If>
      </Scroll>
    </View>
  );
}

function endpointHint(protocol: string) {
  if (protocol === "anthropic") return t("settings.endpoint_anthropic");
  if (protocol === "gemini") return t("settings.endpoint_gemini");
  return t("settings.endpoint_openai");
}

function ProviderDetail(props: { id: string; ctx: Ctx; onDeleted: (next: string | null) => void }) {
  const { notice } = props.ctx;
  // 删除后到本组件卸载之间仍可能读到:用最后一次的值兜底
  let last = providerOf(props.id) as ProviderConfig;
  const p = () => {
    const found = providerOf(props.id);
    if (found) last = found;
    return last;
  };
  const newModel = signal("");
  const filter = signal("");
  const fetching = signal(false);
  const probes = signal<Record<string, Probe>>({});
  const probeKey = (model: string) => `${p().id}\u0000${model}`;

  const change = (f: (x: ProviderConfig) => ProviderConfig) => {
    const err = mutateProvider(p().id, f);
    if (err) notice.set({ ok: false, text: err });
  };

  async function deleteProvider() {
    const { action } = await AlertDialog.show({
      title: t("settings.delete_provider_title", { name: p().name }),
      description: t("settings.delete_provider_desc", { count: p().models.filter((m) => m.enabled).length }),
      actions: [
        { id: "cancel", label: t("settings.delete_provider_cancel"), role: "cancel" },
        { id: "delete", label: t("settings.delete_provider"), role: "destructive" },
      ],
      closeOnEscape: true,
    });
    if (action !== "delete") return;
    const id = p().id;
    const err = mutateAi((s) => ({ ...s, providers: s.providers.filter((x) => x.id !== id) }));
    props.onDeleted(aiSettings().providers[0]?.id ?? null);
    if (err) notice.set({ ok: false, text: err });
  }

  function addManualModel() {
    const model = newModel().trim();
    if (!model) return;
    change((x) => (x.models.some((m) => m.id === model) ? x : { ...x, models: [...x.models, { id: model, enabled: true }] }));
    newModel.set("");
  }

  // 上次拉取模型时用的 Key:失焦自动拉取只在 Key 变了时触发
  let fetchedKey = p().apiKey.trim();
  async function fetchModels() {
    const provider = p();
    fetchedKey = provider.apiKey.trim();
    fetching.set(true);
    notice.set(null);
    try {
      const ids = await ai.listModels(provider);
      let added = 0;
      const err = mutateProvider(provider.id, (x) => {
        const merged = mergeModels(x, ids);
        added = merged.added;
        return merged.provider;
      });
      notice.set(
        err
          ? { ok: false, text: err }
          : { ok: true, text: added > 0 ? t("settings.models_added", { count: added }) : t("settings.models_up_to_date") },
      );
    } catch (e) {
      notice.set({ ok: false, text: errorText(e) });
    } finally {
      fetching.set(false);
    }
  }

  async function testModel(model: string) {
    const key = probeKey(model);
    probes.update((m) => ({ ...m, [key]: { state: "running" } }));
    let next: Probe;
    try {
      await ai.testConfig(p(), model);
      next = { state: "ok" };
    } catch (e) {
      next = { state: "failed", error: errorText(e) };
    }
    probes.update((m) => ({ ...m, [key]: next }));
  }

  const enabledCount = () => p().models.filter((m) => m.enabled).length;
  const shown = () => {
    const f = filter().trim().toLowerCase();
    return f ? p().models.filter((m) => m.id.toLowerCase().includes(f)) : p().models;
  };

  return (
    <View class="gap-4">
      <View class="flex-row items-center gap-3 pb-1">
        <ProviderAvatar provider={p()} size={40} />
        <View class="min-w-0 flex-1 gap-1">
          <Text class={`${FS.lg} font-semibold text-foreground`}>{nameOf(p())}</Text>
          <Text class={`${FS.xs} text-fg-faint line-clamp-1`}>
            {p().baseUrl.trim() === "" ? protocolLabel(p().protocol) : `${protocolLabel(p().protocol)} · ${p().baseUrl.trim()}`}
          </Text>
        </View>
        <SwitchField
          testID="provider-enabled"
          checked={p().enabled}
          label={t("settings.provider_enabled")}
          onChange={(v) => change((x) => ({ ...x, enabled: v }))}
        />
        <IconButton icon="trash" tooltip={t("settings.delete_provider")} onPress={() => void deleteProvider()} />
      </View>

      <NoticeLine ctx={props.ctx} />

      <Card title={t("settings.connection_card")}>
        <Row label={t("settings.name")}>
          <TextField
            testID="provider-name"
            value={p().name}
            placeholder={t("settings.provider_name_placeholder")}
            onChange={({ value }) => change((x) => ({ ...x, name: value }))}
          />
        </Row>
        <Row label={t("settings.protocol")}>
          <Dropdown
            testID="provider-protocol"
            style={{ width: 220 }}
            items={protocolOptions().map((o) => ({ value: o.id, title: o.label }))}
            value={p().protocol}
            label={protocolLabel(p().protocol)}
            accessibilityLabel={t("settings.protocol")}
            onChange={(v) => change((x) => ({ ...x, protocol: v }))}
          />
        </Row>
        <View class="gap-1.5">
          <Row label={t("settings.api_url")}>
            <TextField
              testID="provider-base-url"
              value={p().baseUrl}
              placeholder="https://api.openai.com/v1"
              onChange={({ value }) => change((x) => ({ ...x, baseUrl: value }))}
            />
          </Row>
          <Text class={`${FS.xs} text-fg-faint`} style={{ paddingLeft: LABEL_W + 12 }}>
            {endpointHint(p().protocol)}
          </Text>
        </View>
        <Row label="API Key">
          <MaskedField
            testID="provider-api-key"
            value={p().apiKey}
            placeholder="sk-…"
            onChange={({ value }) => change((x) => ({ ...x, apiKey: value }))}
            onBlur={() => {
              // Key 填好(非空且与上次拉取时不同)失焦后自动拉模型
              const key = p().apiKey.trim();
              if (key && key !== fetchedKey && !fetching()) void fetchModels();
            }}
          />
        </Row>
      </Card>

      <Card
        title={t("settings.models")}
        class="gap-3"
        right={
          <>
            <View class="rounded-(--radius-sm) bg-raised px-1.5">
              <Text class={`${FS.xs} text-muted-foreground`}>
                {t("settings.models_enabled_count", { enabled: enabledCount(), total: p().models.length })}
              </Text>
            </View>
            <View class="flex-1" />
            <If when={p().models.length > 0 && enabledCount() < p().models.length}>
              <Btn
                testID="models-select-all"
                small
                variant="ghost"
                label={t("settings.models_select_all")}
                onPress={() => change((x) => ({ ...x, models: x.models.map((e) => ({ ...e, enabled: true })) }))}
              />
            </If>
            <Btn
              testID="models-fetch"
              small
              variant="outline"
              icon="refresh-cw"
              label={fetching() ? t("settings.fetching") : t("settings.fetch_models")}
              loading={fetching()}
              tooltip={t("settings.fetch_models_tip")}
              onPress={fetchModels}
            />
          </>
        }
      >
        <View class="flex-row gap-2">
          <SearchField
            testID="model-filter"
            value={filter()}
            placeholder={t("settings.model_search_placeholder")}
            onChange={(v) => filter.set(v)}
            class="flex-1"
          />
          <View class="flex-1 justify-center">
            <TextField
              testID="model-add"
              value={newModel()}
              placeholder={t("settings.model_add_placeholder")}
              submitBehavior="submit"
              onChange={({ value }) => newModel.set(value)}
              onSubmit={addManualModel}
              class="h-7 pl-7"
            />
            <View class="pointer-events-none absolute left-2.5">
              <Icon name="plus" size={13} color="fg-faint" />
            </View>
          </View>
        </View>
        <If
          when={p().models.length > 0}
          else={
            <View class="items-center gap-1 py-6">
              <Text class={`${FS.sm} text-fg-faint`}>{t("settings.no_models")}</Text>
              <Text class={`${FS.sm} text-fg-faint`}>{t("settings.no_models_hint")}</Text>
            </View>
          }
        >
          <If when={enabledCount() === 0}>
            <Hint>{t("settings.models_check_hint")}</Hint>
          </If>
          <View class="overflow-hidden rounded-(--radius) border border-border bg-background">
            <Each of={shown()} key={(m) => m.id}>
              {(m, index) => {
                const probe = () => probes()[probeKey(m().id)];
                return (
                  <View
                    class="group h-10 flex-row items-center gap-3 px-3 hover:bg-list-hover"
                    classList={{ "border-t border-border": index() > 0 }}
                  >
                    <CheckBox
                      testID={`model-on-${m().id}`}
                      label={m().id}
                      checked={m().enabled}
                      onChange={(v) =>
                        change((x) => ({ ...x, models: x.models.map((e) => (e.id === m().id ? { ...e, enabled: v } : e)) }))
                      }
                    />
                    <Text
                      class={`${FS.sm} ${MONO} min-w-0 flex-1 line-clamp-1`}
                      classList={{ "text-foreground": m().enabled, "text-muted-foreground": !m().enabled }}
                    >
                      {m().id}
                    </Text>
                    <If when={probe()?.state === "ok"}>
                      <View class="flex-row items-center gap-1">
                        <Icon name="circle-check" size={13} color="success" />
                        <Text class={`${FS.xs} text-success`}>{t("settings.model_available")}</Text>
                      </View>
                    </If>
                    <If when={probe()?.state === "failed" ? (probe() as { error: string }).error : null}>
                      {(err) => (
                        <View class="flex-row items-center gap-1" style={{ maxWidth: 220 }}>
                          <Icon name="circle-alert" size={13} color="negative" class="shrink-0" />
                          <Text class={`${FS.xs} text-negative line-clamp-1`}>{err()}</Text>
                          <CopyButton text={err()} />
                        </View>
                      )}
                    </If>
                    {/* 操作按钮常显(键盘聚焦时也看得见) */}
                    <View class="flex-row items-center gap-1">
                      <Btn
                        testID={`model-test-${m().id}`}
                        variant="ghost"
                        small
                        label={t("settings.model_test")}
                        loading={probe()?.state === "running"}
                        onPress={() => void testModel(m().id)}
                      />
                      <IconButton
                        icon="trash"
                        size={13}
                        tooltip={t("settings.model_remove")}
                        onPress={() => change((x) => ({ ...x, models: x.models.filter((e) => e.id !== m().id) }))}
                      />
                    </View>
                  </View>
                );
              }}
            </Each>
            <If when={shown().length === 0}>
              <Text class={`${FS.sm} py-4 text-center text-fg-faint`}>{t("settings.no_matching_models")}</Text>
            </If>
          </View>
        </If>
      </Card>
    </View>
  );
}

// ---------------------------------------------------------------- 知识库

function KnowledgeSection(props: { ctx: Ctx }) {
  const { notice } = props.ctx;
  const doc = signal(knowledgeDoc());
  const custom = () => aiSettings().knowledgePath !== "";

  /** 选择/恢复默认立即落盘:选文件本身就是一次完整、明确的操作。 */
  function save(name: string, path: string) {
    const err = mutateAi((s) => ({ ...s, knowledgeName: name, knowledgePath: path }));
    doc.set(knowledgeDoc());
    notice.set(
      err
        ? { ok: false, text: err }
        : { ok: true, text: name === "" ? t("settings.knowledge_reset_done") : t("settings.knowledge_enabled", { name }) },
    );
  }

  async function pick() {
    try {
      const path = await dialogsNative.pickFile(t("settings.knowledge_pick_prompt"), null, []);
      if (!path) return;
      const name = path.split(/[\\/]/).pop() ?? path;
      save(name, path);
    } catch (e) {
      notice.set({ ok: false, text: errorText(e) });
    }
  }

  return (
    <View class="gap-3">
      <Hint>{t("settings.knowledge_hint")}</Hint>
      <Row label={t("settings.document")}>
        <View class="flex-row items-center gap-1.5">
          <Icon name="file-text" size={14} />
          <Text testID="knowledge-name" class={`${FS.sm} min-w-0 flex-1 text-foreground line-clamp-1`}>
            {doc().name}
          </Text>
          <If
            when={custom()}
            else={<Text class={`${FS.xs} text-fg-faint`}>{t("settings.builtin_default")}</Text>}
          >
            <IconButton icon="x" size={13} tooltip={t("settings.restore_default")} onPress={() => save("", "")} />
          </If>
          <Btn
            testID="knowledge-pick"
            variant="outline"
            small
            label={custom() ? t("settings.change_file") : t("settings.choose_file")}
            onPress={() => void pick()}
          />
        </View>
      </Row>
      <Text
        class={`${FS.xs} ${doc().warning ? "text-negative" : "text-muted-foreground"}`}
        style={{ paddingLeft: LABEL_W + 12 }}
      >
        {doc().warning ?? t("settings.knowledge_stats", { count: [...doc().content].length })}
      </Text>
      <NoticeLine ctx={props.ctx} />
    </View>
  );
}

// ---------------------------------------------------------------- 数据与隐私

function PrivacySection(props: { ctx: Ctx }) {
  const { notice } = props.ctx;
  const allowed = () => aiSettings().allowProdData === true;
  function set(v: boolean) {
    const err = mutateAi((s) => ({ ...s, allowProdData: v }));
    notice.set(err ? { ok: false, text: err } : null);
  }
  return (
    <View class="gap-3">
      <SwitchField testID="allow-prod-data" checked={allowed()} onChange={set} label={t("settings.allow_prod_data")} />
      <Hint>{t("settings.allow_prod_data_hint")}</Hint>
      <View class="pt-2">
        <SwitchField
          testID="csv-formula-guard"
          checked={currentPrefs().csvFormulaGuard === true}
          onChange={(v) => updatePrefs({ csvFormulaGuard: v })}
          label={t("settings.csv_formula_guard")}
        />
      </View>
      <Hint>{t("settings.csv_formula_guard_hint")}</Hint>
      {/* 演示模式:全局强制遮罩敏感数据、不能显示原值,隐藏连接细节(⌘⇧D / 顶栏按钮) */}
      <View class="pt-2">
        <SwitchField testID="demo-mode" checked={privacy.demo()} onChange={setDemoMode} label={t("mask.demo_mode")} />
      </View>
      <Hint>{t("mask.demo_mode_hint")}</Hint>
      <Hint>{t("mask.settings_hint")}</Hint>
      <JournalCard ctx={props.ctx} />
      <NoticeLine ctx={props.ctx} />
    </View>
  );
}

const RETENTION_DAYS = [30, 90, 180, 365];

/** 写操作记录:开关、是否保存撤销用的行数据、保留天数、清空全部。 */
function JournalCard(props: { ctx: Ctx }) {
  const { notice } = props.ctx;
  const current = signal(journalSettings());
  function update(patch: Partial<ReturnType<typeof journalSettings>>) {
    try {
      current.set(saveJournalSettings({ ...current(), ...patch }));
      notice.set(null);
    } catch (e) {
      notice.set({ ok: false, text: errorText(e) });
    }
  }
  async function clearAll() {
    const { action } = await AlertDialog.show({
      title: t("journal.clear_all_title"),
      description: t("journal.clear_desc"),
      actions: [
        { id: "cancel", label: t("journal.cancel"), role: "cancel" },
        { id: "clear", label: t("journal.settings_clear_all"), role: "destructive" },
      ],
      closeOnEscape: true,
    });
    if (action !== "clear") return;
    try {
      await journal.clear(null);
      toast.success(t("journal.cleared_all"));
    } catch (e) {
      notice.set({ ok: false, text: errorText(e) });
    }
  }
  const days = (n: number) => t("journal.settings_days", { n });
  return (
    <Card title={t("journal.settings_title")} class="mt-2 gap-3">
      <SwitchField
        testID="journal-enabled"
        checked={current().enabled}
        onChange={(v) => update({ enabled: v })}
        label={t("journal.settings_enabled")}
      />
      <SwitchField
        testID="journal-store-rows"
        checked={current().storeRows}
        onChange={(v) => update({ storeRows: v })}
        label={t("journal.settings_store_rows")}
      />
      <Hint>{t("journal.settings_store_rows_hint")}</Hint>
      <Row label={t("journal.settings_retention")}>
        <Dropdown
          testID="journal-retention"
          small
          items={[...new Set([...RETENTION_DAYS, current().retentionDays])].sort((a, b) => a - b).map((n) => ({ value: String(n), title: days(n) }))}
          value={String(current().retentionDays)}
          label={days(current().retentionDays)}
          onChange={(v) => update({ retentionDays: Number(v) })}
          style={{ width: 160 }}
        />
      </Row>
      <Hint>{t("journal.settings_hint")}</Hint>
      <View class="flex-row">
        <Btn testID="journal-clear-all" small variant="outline" icon="trash" label={t("journal.settings_clear_all")} onPress={() => void clearAll()} />
      </View>
    </Card>
  );
}

// ---------------------------------------------------------------- MCP 服务

/** Claude Code 的接入命令。 */
export function claudeCodeCommand(port: number, token: string): string {
  return `claude mcp add --transport http datum http://127.0.0.1:${port}/mcp --header "Authorization: Bearer ${token}"`;
}

/** Cursor 的 ~/.cursor/mcp.json 片段。 */
export function cursorConfig(port: number, token: string): string {
  return JSON.stringify({
    mcpServers: { datum: { url: `http://127.0.0.1:${port}/mcp`, headers: { Authorization: `Bearer ${token}` } } },
  });
}

/** 界面上显示的令牌:只露末 4 位(复制按钮仍复制完整内容)。 */
const maskToken = (token: string) => (token.length > 4 ? `••••••••${token.slice(-4)}` : "••••••••");

/** 本机 MCP 服务:总开关、运行状态、令牌,以及 Claude Code / Cursor 的一键复制接入配置。 */
function McpSection() {
  const status = signal<McpStatus | null>(null);
  const error = signal<string | null>(null);
  const busy = signal(false);
  // 原生是同步调用;测试替身的回答经异步返回,统一按 Promise 处理
  void Promise.resolve()
    .then(() => mcp.status())
    .then((v) => status.set(v))
    .catch((e) => error.set(errorText(e)));

  async function setEnabled(on: boolean) {
    busy.set(true);
    error.set(null);
    try {
      // 写确认的订阅在应用启动时已建立(store/mcp),启停服务不用重新订阅
      status.set(await mcp.setEnabled(on));
    } catch (e) {
      error.set(errorText(e));
    } finally {
      busy.set(false);
    }
  }

  async function resetToken() {
    const { action } = await AlertDialog.show({
      title: t("mcp.token_reset_title"),
      description: t("mcp.token_reset_desc"),
      actions: [
        { id: "cancel", label: t("mcp.token_reset_cancel"), role: "cancel" },
        { id: "reset", label: t("mcp.token_reset_confirm"), role: "destructive" },
      ],
      closeOnEscape: true,
    });
    if (action !== "reset") return;
    error.set(null);
    try {
      status.set(await mcp.resetToken());
      toast.success(t("mcp.token_reset_done"));
    } catch (e) {
      error.set(errorText(e));
    }
  }

  const s = () => status();
  const statusLine = () => {
    const v = s();
    if (!v?.enabled) return t("mcp.status_off");
    if (v.running) return t("mcp.status_running", { addr: `127.0.0.1:${v.port}` });
    return t("mcp.status_stopped");
  };

  return (
    <View class="gap-3">
      <SwitchField
        testID="mcp-enabled"
        checked={s()?.enabled ?? false}
        onChange={(v) => void setEnabled(v)}
        label={t("mcp.enabled")}
      />
      <View class="flex-row items-center gap-1.5">
        <If when={s()?.running}>
          <View class="shrink-0 rounded-full bg-success" style={{ width: 7, height: 7 }} />
        </If>
        <Text testID="mcp-status" class={`${FS.sm} text-muted-foreground`}>
          {busy() ? t("mcp.status_busy") : statusLine()}
        </Text>
      </View>
      <If when={error() ?? s()?.error ?? null}>{(e) => <ErrorText testID="mcp-error" text={e()} />}</If>
      <Hint>{t("mcp.hint")}</Hint>
      <If when={s()?.enabled && s()?.token ? s() : null}>
        {(v) => (
          <>
            <Row label={t("mcp.token")}>
              <View class="flex-row items-center gap-1">
                <Text testID="mcp-token" class={`${FS.sm} ${MONO} min-w-0 flex-1 text-foreground line-clamp-1`}>
                  {maskToken(v().token)}
                </Text>
                <CopyButton testID="mcp-token-copy" text={v().token} />
                <IconButton testID="mcp-token-reset" icon="rotate-ccw" size={13} tooltip={t("mcp.token_reset")} onPress={() => void resetToken()} />
              </View>
            </Row>
            <McpSnippet
              testID="mcp-claude"
              title="Claude Code"
              shown={claudeCodeCommand(v().port, maskToken(v().token))}
              copy={claudeCodeCommand(v().port, v().token)}
            />
            <McpSnippet
              testID="mcp-cursor"
              title="Cursor · ~/.cursor/mcp.json"
              shown={cursorConfig(v().port, maskToken(v().token))}
              copy={cursorConfig(v().port, v().token)}
            />
          </>
        )}
      </If>
    </View>
  );
}

/** 一段接入配置:显示时令牌打码,复制按钮复制完整内容。 */
function McpSnippet(props: { testID: string; title: string; shown: string; copy: string }) {
  return (
    <Card title={props.title} class="gap-2" right={<><View class="flex-1" /><CopyButton testID={`${props.testID}-copy`} text={props.copy} /></>}>
      <View class="rounded-(--radius) border border-border bg-background px-3 py-2">
        <Text testID={props.testID} class={`${FS.xs} ${MONO} text-foreground`}>
          {props.shown}
        </Text>
      </View>
    </Card>
  );
}

// ---------------------------------------------------------------- 外观

const LANGUAGES: LanguagePreference[] = ["system", "zhCn", "zhTw", "en"];
const THEMES: { id: ThemePreference; icon: IconName; key: TranslationKey }[] = [
  { id: "light", icon: "sun", key: "prefs.theme_light" },
  { id: "dark", icon: "moon", key: "prefs.theme_dark" },
  { id: "system", icon: "monitor", key: "prefs.theme_system" },
];

function languageLabel(l: LanguagePreference) {
  switch (l) {
    case "system":
      return t("prefs.language_system");
    case "zhCn":
      return "简体中文";
    case "zhTw":
      return "繁體中文";
    case "en":
      return "English";
  }
}

/** 字体族的展示名;不在候选里的返回 null。 */
export function fontFamilyLabel(family: string): string | null {
  switch (family) {
    case ".SystemUIFont":
      return t("prefs.font_system");
    case "PingFang SC":
      return t("prefs.font_pingfang");
    case "Helvetica Neue":
      return "Helvetica Neue";
    case "Microsoft YaHei":
      return t("prefs.font_yahei");
    case "SF Mono":
    case "Menlo":
    case "JetBrains Mono":
      return t("prefs.font_mono", { name: family });
    default:
      return null;
  }
}

const SIZE_KEYS: Record<number, TranslationKey> = {
  12: "prefs.size_small",
  13: "prefs.size_standard",
  14: "prefs.size_medium",
  15: "prefs.size_large",
  16: "prefs.size_xlarge",
};
const WEIGHT_KEYS: Record<number, TranslationKey> = {
  400: "prefs.weight_regular",
  500: "prefs.weight_medium",
  600: "prefs.weight_semibold",
  700: "prefs.weight_bold",
};

const WEIGHT_CLASS: Record<number, string> = {
  400: "font-normal",
  500: "font-medium",
  600: "font-semibold",
  700: "font-bold",
};

const sizeLabel = (px: number) =>
  SIZE_KEYS[px] ? t("settings.font_size_option", { label: t(SIZE_KEYS[px]), px }) : `${px}px`;
const weightLabel = (w: number) => t(WEIGHT_KEYS[w] ?? "prefs.weight_regular");
const rowsLabel = (n: number) => t("toolbar.n_rows", { n: n.toLocaleString() });

function AppearanceSection() {
  const prefs = () => currentPrefs();
  const customRows = signal("");
  const customRowsInvalid = signal(false);
  // 自定义结果限制:回车或失焦即保存;空值不动,非法值在输入框下方提示
  function commitCustomRows(text: string) {
    if (!text.trim()) {
      customRowsInvalid.set(false);
      return;
    }
    const n = normalizeMaxRows(text);
    if (n == null) {
      customRowsInvalid.set(true);
      return;
    }
    customRowsInvalid.set(false);
    updatePrefs({ maxRows: n });
    customRows.set("");
  }
  const dropdown = { small: true, style: { width: 260 } };
  return (
    <View class="gap-3.5">
      <Row label={t("prefs.language")}>
        <Dropdown
          {...dropdown}
          testID="pref-language"
          accessibilityLabel={t("prefs.language")}
          items={LANGUAGES.map((l) => ({ value: l, title: languageLabel(l) }))}
          value={prefs().language}
          label={languageLabel(prefs().language)}
          onChange={(v) => updatePrefs({ language: v as LanguagePreference })}
        />
      </Row>
      <Row label={t("settings.theme")}>
        <Dropdown
          {...dropdown}
          testID="pref-theme"
          accessibilityLabel={t("settings.theme")}
          items={THEMES.map((x) => ({ value: x.id, title: t(x.key), icon: x.icon }))}
          value={prefs().theme}
          label={t(THEMES.find((x) => x.id === prefs().theme)?.key ?? "prefs.theme_dark")}
          onChange={(v) => updatePrefs({ theme: v as ThemePreference })}
        />
      </Row>
      <Row label={t("settings.font")}>
        <Dropdown
          {...dropdown}
          testID="pref-font"
          accessibilityLabel={t("settings.font")}
          items={FONT_FAMILIES.map((f) => ({ value: f, title: fontFamilyLabel(f) ?? f }))}
          value={prefs().fontFamily}
          label={fontFamilyLabel(prefs().fontFamily) ?? t("settings.font_custom")}
          onChange={(v) => updatePrefs({ fontFamily: v })}
        />
      </Row>
      <Row label={t("settings.font_size")}>
        <Dropdown
          {...dropdown}
          testID="pref-font-size"
          accessibilityLabel={t("settings.font_size")}
          items={FONT_SIZES.map((s) => ({ value: String(s), title: sizeLabel(s) }))}
          value={String(prefs().fontSize)}
          label={sizeLabel(prefs().fontSize)}
          onChange={(v) => updatePrefs({ fontSize: Number(v) })}
        />
      </Row>
      <Row label={t("settings.font_weight")}>
        <Dropdown
          {...dropdown}
          testID="pref-font-weight"
          accessibilityLabel={t("settings.font_weight")}
          items={FONT_WEIGHTS.map((w) => ({ value: String(w), title: weightLabel(w) }))}
          value={String(prefs().fontWeight)}
          label={weightLabel(prefs().fontWeight)}
          onChange={(v) => updatePrefs({ fontWeight: Number(v) })}
        />
      </Row>
      <Row label={t("toolbar.limit_title")}>
        <View class="flex-row items-center gap-2">
          <Dropdown
            {...dropdown}
            testID="pref-max-rows"
          accessibilityLabel={t("toolbar.limit_title")}
            items={MAX_ROWS_OPTIONS.map((n) => ({ value: String(n), title: rowsLabel(n) }))}
            value={String(prefs().maxRows)}
            label={rowsLabel(prefs().maxRows)}
            tooltip={t("toolbar.limit_tooltip")}
            onChange={(v) => updatePrefs({ maxRows: Number(v) })}
          />
          <TextField
            testID="pref-max-rows-custom"
            class="h-7"
            style={{ width: 120 }}
            keyboardType="number-pad"
            value={customRows()}
            placeholder={t("toolbar.limit_custom")}
            submitBehavior="submit"
            onChange={({ value }) => {
              customRows.set(value);
              if (customRowsInvalid()) customRowsInvalid.set(false);
            }}
            onSubmit={({ text }) => commitCustomRows(text)}
            onBlur={() => commitCustomRows(customRows())}
          />
        </View>
      </Row>
      <If when={customRowsInvalid()}>
        <ErrorText
          testID="pref-max-rows-invalid"
          size="xs"
          text={t("settings.max_rows_invalid", { max: MAX_ROWS_CEILING.toLocaleString() })}
          class="self-stretch"
        />
      </If>
      <View class="gap-2 rounded-(--radius-lg) bg-raised px-3 py-2.5">
        <SectionLabel>{t("settings.preview")}</SectionLabel>
        <Text class={`${FS.sm} text-foreground ${WEIGHT_CLASS[prefs().fontWeight] ?? "font-normal"}`}>
          {t("settings.preview_text")}
        </Text>
      </View>
    </View>
  );
}

// ---------------------------------------------------------------- 快捷键

const KEYMAP_GROUPS: { id: ActionGroup; key: TranslationKey }[] = [
  { id: "app", key: "keymap.group_app" },
  { id: "editor", key: "keymap.group_editor" },
];

/** 快捷键:按分组列出动作与当前按键,可录制新组合、单项或全部恢复默认;冲突与保留键给出提示,不保存。 */
function KeymapSection() {
  /** 正在录制的动作 */
  const recordingId = signal<string | null>(null);
  const error = signal<string | null>(null);

  function start(id: string) {
    error.set(null);
    recordingId.set(id);
    setRecording(true);
  }
  function stop() {
    recordingId.set(null);
    setRecording(false);
  }
  /** 录制框收到按键:Esc 取消;单独的修饰键继续等;其余校验后保存或提示。 */
  function onKey(a: ActionDef, e: KeyEvent) {
    if (e.repeat) return;
    if (e.key === "Escape" && !e.modifiers.platform && !e.modifiers.control && !e.modifiers.alt) return stop();
    const r = keystrokeOf(e);
    if (!r) return;
    stop();
    if (!r.ok) return error.set(t(r.reason === "modifier" ? "keymap.need_modifier" : "keymap.reserved"));
    const other = conflictOf(a.id, r.keystroke);
    if (other) return error.set(t("keymap.conflict", { key: labelOf(r.keystroke), action: t(other.label) }));
    setShortcut(a.id, r.keystroke);
  }
  // 关掉设置或切走分区时结束录制,恢复快捷键
  cleanup(stop);

  return (
    <View class="gap-3">
      <View class="flex-row items-center gap-3">
        <Hint class="flex-1">{t("keymap.hint")}</Hint>
        <Btn
          testID="keymap-reset-all"
          small
          variant="outline"
          icon="rotate-ccw"
          label={t("keymap.reset_all")}
          disabled={!ACTIONS.some((a) => isOverridden(a.id))}
          onPress={() => {
            error.set(null);
            resetAllShortcuts();
          }}
        />
      </View>
      <If when={error()}>{(text) => <ErrorText testID="keymap-error" text={text()} />}</If>
      <Each of={KEYMAP_GROUPS} key={(g) => g.id}>
        {(g) => (
          <Card title={t(g().key)} class="gap-0">
            <View class="pt-1.5">
              <Each of={ACTIONS.filter((a) => a.group === g().id)} key={(a) => a.id}>
                {(a, index) => (
                  <ShortcutRow
                    action={a()}
                    first={index() === 0}
                    recording={recordingId() === a().id}
                    onRecord={() => start(a().id)}
                    onCancel={stop}
                    onKey={(e) => onKey(a(), e)}
                    onReset={() => {
                      error.set(null);
                      resetShortcut(a().id);
                    }}
                  />
                )}
              </Each>
            </View>
          </Card>
        )}
      </Each>
    </View>
  );
}

function ShortcutRow(props: {
  action: ActionDef;
  first: boolean;
  recording: boolean;
  onRecord: () => void;
  onCancel: () => void;
  onKey: (e: KeyEvent) => void;
  onReset: () => void;
}) {
  const id = () => props.action.id;
  /** testID 里不放 ::(选择器用 : 分隔) */
  const tid = () => id().replace("::", "-");
  const current = () => shortcutOf(id());
  return (
    <View class="h-10 flex-row items-center gap-3" classList={{ "border-t border-border": !props.first }}>
      <Text class={`${FS.sm} min-w-0 flex-1 text-foreground line-clamp-1`}>{t(props.action.label)}</Text>
      <If
        when={props.recording}
        else={
          <View testID={`keymap-key-${tid()}`}>
            <Text
              class={`${FS.sm} ${MONO}`}
              classList={{ "text-foreground": !!current(), "text-fg-faint": !current(), "font-semibold": isOverridden(id()) }}
            >
              {current() ? labelOf(current()) : t("keymap.unbound")}
            </Text>
          </View>
        }
      >
        <KeyRecorder onKey={props.onKey} onCancel={props.onCancel} />
      </If>
      <Btn testID={`keymap-record-${tid()}`} small variant="outline" label={t("keymap.record")} onPress={props.onRecord} />
      {/* 占位保持各行对齐:没改过时隐藏而不移除 */}
      <View classList={{ "opacity-0 pointer-events-none": !isOverridden(id()) }}>
        <IconButton
          testID={`keymap-reset-${tid()}`}
          icon="rotate-ccw"
          size={13}
          tooltip={t("keymap.reset", { key: labelOf(ACTIONS.find((a) => a.id === id())?.default ?? null) })}
          onPress={props.onReset}
        />
      </View>
    </View>
  );
}

/**
 * 录制框:拿到键盘焦点后把按下的组合交给 onKey;失焦即取消。
 * nsh/base 没有现成的快捷键录制控件,这里用可聚焦的 View 听原始按键(onKeyDown),
 * captureKeys="all" 让按键不再触发平台默认行为;录制期间应用快捷键已暂停(setRecording)。
 */
function KeyRecorder(props: { onKey: (e: KeyEvent) => void; onCancel: () => void }) {
  let box: ViewRef | undefined;
  setTimeout(() => box?.focus(), 0);
  return (
    <View
      ref={box}
      testID="keymap-recorder"
      focusable
      captureKeys="all"
      onPress={() => {}}
      onKeyDown={props.onKey}
      onBlur={props.onCancel}
      class="h-6 justify-center rounded-(--radius) border border-primary bg-background px-2"
    >
      <Text class={`${FS.xs} text-primary`}>{t("keymap.recording")}</Text>
    </View>
  );
}

// ---------------------------------------------------------------- 关于与更新

function AboutSection() {
  const s = () => updates.status();
  const check = (label: string) => (
    <Btn testID="check-update" variant="outline" small label={label} onPress={() => void checkUpdatesInline()} />
  );
  return (
    <View class="gap-3">
      <View class="flex-row items-center gap-1">
        <Text class={`${FS.sm} text-muted-foreground`}>{t("settings.current_version")}</Text>
        <Text testID="app-version" class={`${FS.sm} ${MONO} text-foreground`}>
          {updates.version()}
        </Text>
      </View>
      <View class="flex-row items-center gap-3" style={{ minHeight: 30 }}>
        <If when={updates.supported()} else={<Hint>{t("settings.dev_build")}</Hint>}>
          <If when={s().kind === "idle"}>{check(t("settings.check_updates"))}</If>
          <If when={s().kind === "checking"}>
            <Hint>{t("settings.checking")}</Hint>
          </If>
          <If when={s().kind === "upToDate"}>
            <Hint>{t("settings.up_to_date")}</Hint>
            {check(t("settings.check_updates"))}
          </If>
          <If when={(() => { const x = s(); return x.kind === "available" ? x.update : null; })()}>
            {(u) => (
              <>
                <Text class={`${FS.sm} font-semibold text-foreground`}>{t("settings.new_version", { version: u().version })}</Text>
                {/* 跳过的版本仍列在这里:可取消跳过、直接更新,或重新检查 */}
                <If when={u().version === skippedVersion()}>
                  <Text testID="update-skipped" class={`${FS.sm} text-muted-foreground`}>
                    {t("settings.skipped_badge")}
                  </Text>
                  <Btn testID="update-unskip" variant="outline" small label={t("settings.unskip")} onPress={() => unskipVersion()} />
                </If>
                <Btn
                  variant="primary"
                  small
                  label={u().canInstall ? t("settings.update_now") : t("workspace.update_download_page")}
                  onPress={() => requestInstall()}
                />
                <If when={u().version === skippedVersion()}>{check(t("settings.check_updates"))}</If>
              </>
            )}
          </If>
          <If when={(() => { const x = s(); return x.kind === "downloading" ? { pct: x.pct } : null; })()}>
            {(d) => (
              <Hint>
                {d().pct == null ? t("settings.downloading") : t("settings.downloading_pct", { pct: d().pct! })}
              </Hint>
            )}
          </If>
          <If when={s().kind === "installing"}>
            <Hint>{t("settings.installing")}</Hint>
          </If>
          <If when={(() => { const x = s(); return x.kind === "failed" ? x.error : null; })()}>
            {(e) => (
              <>
                <ErrorText text={t("settings.update_failed", { error: e() })} />
                {check(t("settings.retry"))}
              </>
            )}
          </If>
        </If>
      </View>
      <If when={(() => { const x = s(); return updates.supported() && x.kind === "available" ? x.update.notes : null; })()}>
        {(notes) => <Text class={`${FS.sm} text-muted-foreground`}>{notes()}</Text>}
      </If>
    </View>
  );
}
