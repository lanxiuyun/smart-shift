use crate::i18n::Language;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

const CONFIG_FILE: &str = "config.json";
const LEGACY_CONFIG_KEY: &str = "app_config";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppConfig {
    pub poll_interval_ms: u64,
    pub auto_start: bool,
    #[serde(default)]
    pub launch_on_startup: bool,
    pub blacklist: Vec<String>,
    #[serde(default)]
    pub whitelist: Vec<String>,
    pub whitelist_mode: bool,
    #[serde(default)]
    pub language: Language,
    #[serde(default)]
    pub theme: Theme,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 50,
            auto_start: true,
            launch_on_startup: false,
            blacklist: Vec::new(),
            whitelist: Vec::new(),
            whitelist_mode: false,
            language: Language::Zh,
            theme: Theme::Dark,
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.poll_interval_ms < 50 || self.poll_interval_ms > 1000 {
            return Err("poll_interval_ms must be between 50 and 1000".to_string());
        }
        Ok(())
    }

    pub fn is_app_allowed(&self, process_name: &str) -> bool {
        if self.whitelist_mode {
            self.whitelist
                .iter()
                .any(|item| item.eq_ignore_ascii_case(process_name))
        } else {
            !self
                .blacklist
                .iter()
                .any(|item| item.eq_ignore_ascii_case(process_name))
        }
    }
}

pub fn config_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| "LOCALAPPDATA is not available".to_string())?;
    Ok(base.join("smart-shift"))
}

pub fn config_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join(CONFIG_FILE))
}

pub fn load_config() -> AppConfig {
    if let Ok(path) = config_path() {
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                let has_whitelist = value.get("whitelist").is_some();
                if let Ok(mut config) = serde_json::from_value(value) {
                    migrate_legacy_whitelist(&mut config, has_whitelist);
                    return config;
                }
            }
        }
    }

    if let Some(config) = load_legacy_tauri_config() {
        let _ = save_config(&config);
        return config;
    }

    AppConfig::default()
}

pub fn save_config(config: &AppConfig) -> Result<(), String> {
    config.validate()?;
    let dir = config_dir()?;
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create config directory {}: {e}", dir.display()))?;
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    let path = dir.join(CONFIG_FILE);
    fs::write(&path, text)
        .map_err(|e| format!("failed to write config file {}: {e}", path.display()))?;
    Ok(())
}

fn load_legacy_tauri_config() -> Option<AppConfig> {
    let base = std::env::var_os("APPDATA").map(PathBuf::from)?;
    let path = base.join("com.lanxiuyun.smart-shift").join(CONFIG_FILE);
    let text = fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let legacy = value.get(LEGACY_CONFIG_KEY)?.clone();
    let has_whitelist = legacy.get("whitelist").is_some();
    let mut config: AppConfig = serde_json::from_value(legacy).ok()?;
    migrate_legacy_whitelist(&mut config, has_whitelist);
    Some(config)
}

fn migrate_legacy_whitelist(config: &mut AppConfig, has_whitelist: bool) {
    if !has_whitelist && config.whitelist_mode {
        config.whitelist = std::mem::take(&mut config.blacklist);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_without_language_and_theme_defaults_to_chinese_dark() {
        let config: AppConfig = serde_json::from_str(
            r#"{
                "poll_interval_ms": 250,
                "auto_start": true,
                "blacklist": [],
                "whitelist_mode": false
            }"#,
        )
        .expect("config without language should deserialize");

        assert_eq!(config.language, Language::Zh);
        assert_eq!(config.theme, Theme::Dark);
    }

    #[test]
    fn language_round_trips_through_json() {
        let mut config = AppConfig::default();
        config.language = Language::En;

        let json = serde_json::to_string(&config).expect("serialize config");
        assert!(json.contains("\"language\":\"en\""));

        let parsed: AppConfig = serde_json::from_str(&json).expect("deserialize config");
        assert_eq!(parsed.language, Language::En);
    }

    #[test]
    fn blacklist_mode_uses_blacklist_only() {
        let config = AppConfig {
            blacklist: vec!["Wave.exe".to_string()],
            whitelist: vec!["Code.exe".to_string()],
            ..AppConfig::default()
        };

        assert!(!config.is_app_allowed("wave.exe"));
        assert!(config.is_app_allowed("code.exe"));
        assert!(config.is_app_allowed("notepad.exe"));
    }

    #[test]
    fn whitelist_mode_uses_whitelist_only() {
        let config = AppConfig {
            blacklist: vec!["Wave.exe".to_string()],
            whitelist: vec!["Code.exe".to_string()],
            whitelist_mode: true,
            ..AppConfig::default()
        };

        assert!(!config.is_app_allowed("wave.exe"));
        assert!(config.is_app_allowed("code.exe"));
        assert!(!config.is_app_allowed("notepad.exe"));
    }

    #[test]
    fn legacy_whitelist_entries_move_from_shared_list() {
        let mut config = AppConfig {
            blacklist: vec!["Code.exe".to_string()],
            whitelist_mode: true,
            ..AppConfig::default()
        };

        migrate_legacy_whitelist(&mut config, false);

        assert!(config.blacklist.is_empty());
        assert_eq!(config.whitelist, vec!["Code.exe"]);
    }
}
