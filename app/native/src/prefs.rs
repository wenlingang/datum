//! 界面偏好(主题、语言、字体、行数上限等),落盘到配置目录的 ui_prefs.json。
//! 形状与 GPUI 版一致,升级后沿用原文件;读失败一律回退默认值。

use crate::runtime::state;
use nsh_core::JsonValue;
use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 单次查询/取数返回的最大行数的默认值与上限。
const DEFAULT_MAX_ROWS: u32 = 1000;
const MAX_ROWS_CEILING: u32 = 1_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PrefsData {
    /// "light" | "dark" | "system"
    theme: String,
    /// "system" | "zhCn" | "zhTw" | "en"
    language: String,
    font_family: String,
    font_size: u32,
    font_weight: u16,
    max_rows: u32,
    ai_input_height: f32,
    /// 用户改过的快捷键:动作名(`datum::NewQuery`)→ 按键(`mod+t`),null 为解绑;没改过的不记。
    keymap: BTreeMap<String, Option<String>>,
    /// 用户选择跳过的版本号(只屏蔽这一个版本的提示);None 为没有跳过。
    skipped_update: Option<String>,
    /// 导出 / 复制 CSV 时防止表格软件执行公式(以 = + - @ 开头的文本前加单引号);默认关闭
    csv_formula_guard: bool,
}

impl Default for PrefsData {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            language: "system".into(),
            font_family: ".SystemUIFont".into(),
            font_size: 13,
            font_weight: 400,
            max_rows: DEFAULT_MAX_ROWS,
            ai_input_height: 44.,
            keymap: BTreeMap::new(),
            skipped_update: None,
            csv_formula_guard: false,
        }
    }
}

fn path() -> std::path::PathBuf {
    state().config_dir.join("ui_prefs.json")
}

/// 界面偏好的读写。
#[module]
pub struct Prefs;

#[module]
impl Prefs {
    /// 读取偏好(缺省项用默认值)。
    pub fn load() -> JsonValue {
        let mut p = std::fs::read(path())
            .ok()
            .and_then(|b| serde_json::from_slice::<PrefsData>(&b).ok())
            .unwrap_or_default();
        if !(1..=MAX_ROWS_CEILING).contains(&p.max_rows) {
            p.max_rows = DEFAULT_MAX_ROWS;
        }
        datum_core::grid::set_csv_formula_guard(p.csv_formula_guard);
        serde_json::to_value(p).unwrap_or(JsonValue::Null)
    }

    /// 保存偏好(失败静默:偏好丢了不值得打扰用户)。
    pub fn save(prefs: JsonValue) {
        let Ok(p) = serde_json::from_value::<PrefsData>(prefs) else {
            return;
        };
        datum_core::grid::set_csv_formula_guard(p.csv_formula_guard);
        if let Ok(json) = serde_json::to_vec_pretty(&p) {
            let file = path();
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(file, json);
        }
    }

    /// 设置 core 报错文案的语言(`en` / `zh-CN` / `zh-TW`)。
    pub fn set_core_locale(locale: String) {
        rust_i18n::set_locale(&locale);
    }

    /// 应用版本号:取 app/nsh.json 的 "version"(发版版本号的唯一来源,编译时嵌入)。
    /// 原生 crate 自己的版本号(Cargo.toml)不随发版变,不能用。
    pub fn app_version() -> String {
        nsh_json_version(include_str!("../../nsh.json")).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
    }
}

fn nsh_json_version(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    v.get("version")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod version_tests {
    #[test]
    fn version_comes_from_nsh_json() {
        let want = super::nsh_json_version(include_str!("../../nsh.json")).unwrap();
        assert_eq!(super::Prefs::app_version(), want);
        assert_ne!(want, env!("CARGO_PKG_VERSION"), "nsh.json 才是发版版本号");
    }
}

#[cfg(test)]
mod tests {
    use super::PrefsData;

    #[test]
    fn prefs_skipped_update_round_trips_and_defaults() {
        // 旧文件没有这个字段:读出来是 None
        let old: PrefsData = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert_eq!(old.skipped_update, None);
        // 写入再读回;JSON 键名是 skippedUpdate
        let mut p = PrefsData::default();
        p.skipped_update = Some("0.2.9".into());
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["skippedUpdate"], "0.2.9");
        let back: PrefsData = serde_json::from_value(json).unwrap();
        assert_eq!(back.skipped_update.as_deref(), Some("0.2.9"));
    }
}
