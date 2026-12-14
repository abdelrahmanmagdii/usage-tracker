use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Which window a provider's menu-bar meter follows. `auto` tracks whichever
/// window is most used; otherwise this is a window id from `tray::TrayWindow`
/// (e.g. `session:primary`, `weekly-scoped-fable:secondary`).
pub const TRAY_WINDOW_AUTO: &str = "auto";

pub const PROVIDER_CODEX: &str = "codex";
pub const PROVIDER_CLAUDE: &str = "claude";
pub const PROVIDER_CURSOR: &str = "cursor";
pub const PROVIDER_OPENCODE: &str = "opencode";
pub const PROVIDER_DEVIN: &str = "devin";
pub const PROVIDER_ANTIGRAVITY: &str = "antigravity";

fn bool_true() -> bool {
    true
}

fn auto_window() -> String {
    TRAY_WINDOW_AUTO.to_owned()
}

/// Percent-used levels that fire a usage alert. Two keep the notification
/// story legible (a warning, then a last call); the cap stops a typo'd list
/// from turning into alert spam.
pub const MAX_ALERT_THRESHOLDS: usize = 4;

fn default_alert_thresholds() -> Vec<u32> {
    vec![80, 95]
}

fn is_default_alert_thresholds(value: &[u32]) -> bool {
    value == default_alert_thresholds()
}

/// Validates and normalizes user-supplied thresholds for storage: every
/// value must be a percent, the list must not be empty or past the cap, and
/// the stored form is deduped and ascending.
pub fn normalize_alert_thresholds(input: &[u32]) -> Result<Vec<u32>, String> {
    if input.is_empty() {
        return Err("At least one alert threshold is required.".to_owned());
    }
    if input.iter().any(|t| !(1..=100).contains(t)) {
        return Err("Alert thresholds must be whole percents between 1 and 100.".to_owned());
    }
    if input.len() > MAX_ALERT_THRESHOLDS {
        return Err(format!("At most {MAX_ALERT_THRESHOLDS} alert thresholds."));
    }
    let mut out = input.to_vec();
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_auto(value: &str) -> bool {
    value == TRAY_WINDOW_AUTO
}

/// Per-tool preference: whether the meter is shown, and which quota window
/// its menu-bar title follows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct ProviderPref {
    /// When false the tool is omitted from the popover and menu bar, and its
    /// backend is not polled.
    #[serde(default = "bool_true", skip_serializing_if = "is_true")]
    pub visible: bool,
    #[serde(default = "auto_window", skip_serializing_if = "is_auto")]
    pub tray_window: String,
}

impl Default for ProviderPref {
    fn default() -> Self {
        Self {
            visible: true,
            tray_window: auto_window(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct AppPrefs {
    /// Local notifications at 80%/95% used and when a window resets.
    pub usage_alerts: bool,
    /// "Runs out before it resets at this pace" warnings. Nested under
    /// `usage_alerts`: they only fire while that master switch is on too.
    /// On by default, since it is the one usage alert that arrives while
    /// there is still time to slow down; written only when turned off, so
    /// files from before this field existed load with it on.
    #[serde(default = "bool_true", skip_serializing_if = "is_true")]
    pub pace_alerts: bool,
    /// Notifications for resets announced by Tibo (independent of usage alerts).
    #[serde(default = "bool_true")]
    pub reset_alerts: bool,
    /// One-row quota cards in the popover instead of the roomy default.
    #[serde(default)]
    pub dense_layout: bool,
    /// Compact layout: every visible tool under one menu-bar icon (the default,
    /// which resists macOS hiding it on crowded bars). Extended (false) gives
    /// each visible tool its own icon.
    pub combined_tray: bool,
    /// First-run walkthrough has been completed or skipped.
    pub onboarding_complete: bool,
    /// Percent-used levels that trigger a usage alert (stored ascending).
    /// Missing on files written before this field existed — defaults apply.
    #[serde(
        default = "default_alert_thresholds",
        skip_serializing_if = "is_default_alert_thresholds"
    )]
    pub usage_alert_thresholds: Vec<u32>,
    /// Sparse map of per-tool overrides. Missing keys mean visible + auto.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderPref>,
}

impl Default for AppPrefs {
    fn default() -> Self {
        Self {
            usage_alerts: true,
            pace_alerts: true,
            reset_alerts: true,
            dense_layout: false,
            combined_tray: true,
            onboarding_complete: false,
            usage_alert_thresholds: default_alert_thresholds(),
            providers: BTreeMap::new(),
        }
    }
}

/// Tools marked `offByDefault` in `providers.json` are off until turned on in
/// Settings: every tool whose quota read uses an unofficial endpoint (Cursor,
/// with the API key the user saves), and Devin, whose read starts the user's
/// own CLI.
fn default_pref(id: &str) -> ProviderPref {
    ProviderPref {
        visible: !crate::access::opt_in(id),
        ..ProviderPref::default()
    }
}

impl AppPrefs {
    pub fn provider(&self, id: &str) -> ProviderPref {
        self.providers
            .get(id)
            .cloned()
            .unwrap_or_else(|| default_pref(id))
    }

    pub fn is_visible(&self, id: &str) -> bool {
        self.provider(id).visible
    }

    pub fn tray_window(&self, id: &str) -> String {
        self.provider(id).tray_window
    }

    pub fn set_visible(&mut self, id: &str, visible: bool) {
        self.entry(id).visible = visible;
        self.prune_default(id);
    }

    pub fn set_tray_window(&mut self, id: &str, window: String) {
        self.entry(id).tray_window = window;
        self.prune_default(id);
    }

    /// A missing entry starts from the tool's own default, not
    /// `ProviderPref::default()`: that one is visible, so storing any other
    /// field for an opt-in tool would switch it on.
    fn entry(&mut self, id: &str) -> &mut ProviderPref {
        self.providers
            .entry(id.to_owned())
            .or_insert_with(|| default_pref(id))
    }

    /// Thresholds as the alert engine wants them: descending, so a jump that
    /// clears two levels fires only the higher one. Out-of-range or empty
    /// stored values (hand-edited prefs) fall back to the defaults.
    pub fn alert_thresholds(&self) -> Vec<f64> {
        match normalize_alert_thresholds(&self.usage_alert_thresholds) {
            Ok(list) => list.into_iter().rev().map(f64::from).collect(),
            Err(_) => vec![95.0, 80.0],
        }
    }

    fn prune_default(&mut self, id: &str) {
        if self
            .providers
            .get(id)
            .is_some_and(|pref| *pref == default_pref(id))
        {
            self.providers.remove(id);
        }
    }
}

pub struct PrefsStore {
    path: PathBuf,
    state: Mutex<AppPrefs>,
}

impl PrefsStore {
    pub fn load(path: PathBuf) -> Self {
        let state = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| parse_prefs(&raw))
            .unwrap_or_default();
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    pub fn get(&self) -> AppPrefs {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Applies `mutate` to a copy, writes it, and only then makes it the live
    /// state, so a failed write leaves memory and disk in agreement.
    pub fn update(&self, mutate: impl FnOnce(&mut AppPrefs)) -> Result<AppPrefs, String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut candidate = state.clone();
        mutate(&mut candidate);
        // The file is written before the lock is released. Two settings
        // changed at once (the tray menu and the settings panel run on
        // different threads) otherwise raced: the older snapshot could land
        // on disk last and drop the newer change at the next launch, and both
        // writers shared one temporary file. The file is a few hundred bytes.
        let bytes = serde_json::to_vec_pretty(&candidate)
            .map_err(|error| format!("Could not save preferences: {error}"))?;
        write_atomically(&self.path, &bytes)
            .map_err(|error| format!("Could not save preferences: {error}"))?;
        *state = candidate.clone();
        Ok(candidate)
    }
}

/// Writes `bytes` next to `path` and renames the copy into place, so a crash
/// or power loss mid-write leaves the previous file intact instead of a
/// truncated one that fails to parse and silently resets every preference.
pub(crate) fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    {
        let mut file = fs::File::create(&temporary)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

fn parse_prefs(raw: &str) -> Option<AppPrefs> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let mut prefs: AppPrefs = serde_json::from_value(value.clone()).ok()?;
    migrate_legacy_tray_windows(&mut prefs, &value);
    Some(prefs)
}

/// Builds written before the per-provider map stored `codexTrayWindow` /
/// `claudeTrayWindow` as top-level keys. Copy them in only when the map has
/// not already customized that tool.
fn migrate_legacy_tray_windows(prefs: &mut AppPrefs, raw: &Value) {
    for (id, key) in [
        (PROVIDER_CODEX, "codexTrayWindow"),
        (PROVIDER_CLAUDE, "claudeTrayWindow"),
    ] {
        if prefs.providers.contains_key(id) {
            continue;
        }
        let Some(window) = raw.get(key).and_then(Value::as_str) else {
            continue;
        };
        if window.is_empty() || window == TRAY_WINDOW_AUTO {
            continue;
        }
        prefs.set_tray_window(id, window.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_compact_layout_with_alerts_on() {
        let prefs = AppPrefs::default();
        assert!(prefs.combined_tray);
        assert!(prefs.usage_alerts);
        assert!(prefs.pace_alerts);
        assert!(prefs.reset_alerts);
        assert!(!prefs.dense_layout);
        assert!(prefs.is_visible(PROVIDER_CODEX));
        assert!(prefs.is_visible(PROVIDER_CLAUDE));
        assert!(prefs.is_visible(PROVIDER_OPENCODE));
        assert!(!prefs.is_visible(PROVIDER_CURSOR));
        assert_eq!(prefs.tray_window(PROVIDER_CODEX), TRAY_WINDOW_AUTO);
        assert!(!prefs.onboarding_complete);
    }

    #[test]
    fn unknown_and_missing_keys_fall_back_to_defaults() {
        // Preference files written by older builds (including the retired
        // compactTray key) must still load.
        let prefs: AppPrefs =
            serde_json::from_str(r#"{"compactTray":true,"claudeIncludeScoped":false}"#).unwrap();
        assert!(prefs.combined_tray);
        assert!(prefs.usage_alerts);
        assert_eq!(prefs.tray_window(PROVIDER_CLAUDE), TRAY_WINDOW_AUTO);
    }

    #[test]
    fn migrates_legacy_tray_window_fields() {
        let prefs = parse_prefs(
            r#"{"codexTrayWindow":"codex:primary","claudeTrayWindow":"session:primary"}"#,
        )
        .expect("prefs");
        assert_eq!(prefs.tray_window(PROVIDER_CODEX), "codex:primary");
        assert_eq!(prefs.tray_window(PROVIDER_CLAUDE), "session:primary");
        assert!(prefs.is_visible(PROVIDER_CODEX));
    }

    #[test]
    fn hiding_a_provider_round_trips() {
        let mut prefs = AppPrefs::default();
        prefs.set_visible(PROVIDER_OPENCODE, false);
        assert!(!prefs.is_visible(PROVIDER_OPENCODE));
        assert!(prefs.is_visible(PROVIDER_CODEX));
        let encoded = serde_json::to_string(&prefs).unwrap();
        assert!(encoded.contains("opencode"));
        assert!(!encoded.contains("codex"));
        let reloaded: AppPrefs = serde_json::from_str(&encoded).unwrap();
        assert!(!reloaded.is_visible(PROVIDER_OPENCODE));
        assert!(reloaded.is_visible(PROVIDER_CLAUDE));
    }

    #[test]
    fn opt_in_tools_stay_off_until_turned_on() {
        let mut prefs = AppPrefs::default();
        assert!(!prefs.is_visible(PROVIDER_CURSOR));
        assert!(!prefs.is_visible(PROVIDER_DEVIN));
        prefs.set_visible(PROVIDER_DEVIN, true);
        let encoded = serde_json::to_string(&prefs).unwrap();
        assert!(encoded.contains("devin"));
        let mut reloaded: AppPrefs = serde_json::from_str(&encoded).unwrap();
        assert!(reloaded.is_visible(PROVIDER_DEVIN));
        reloaded.set_visible(PROVIDER_DEVIN, false);
        assert!(!serde_json::to_string(&reloaded).unwrap().contains("devin"));
    }

    #[test]
    fn a_file_with_the_retired_gemini_meter_still_loads() {
        // Builds that still had the Gemini CLI meter stored its switch and
        // menu-bar window like any other tool's.
        let prefs = parse_prefs(
            r#"{"combinedTray":false,"providers":{"gemini":{"trayWindow":"gemini-pro:primary"},"opencode":{"visible":false}}}"#,
        )
        .expect("prefs");
        assert!(!prefs.combined_tray);
        assert!(!prefs.is_visible(PROVIDER_OPENCODE));
        assert!(prefs.is_visible(PROVIDER_CODEX));
        assert!(!prefs.is_visible(PROVIDER_CURSOR));
    }

    #[test]
    fn choosing_a_tray_window_leaves_an_opt_in_tool_off() {
        let mut prefs = AppPrefs::default();
        prefs.set_tray_window(PROVIDER_CURSOR, "requests:primary".to_owned());
        assert!(!prefs.is_visible(PROVIDER_CURSOR));
        assert_eq!(prefs.tray_window(PROVIDER_CURSOR), "requests:primary");
        let reloaded: AppPrefs =
            serde_json::from_str(&serde_json::to_string(&prefs).unwrap()).unwrap();
        assert!(!reloaded.is_visible(PROVIDER_CURSOR));

        // Back to auto, the entry equals the default again and is dropped.
        prefs.set_tray_window(PROVIDER_CURSOR, TRAY_WINDOW_AUTO.to_owned());
        assert!(!prefs.providers.contains_key(PROVIDER_CURSOR));

        // A default-on tool keeps its default too.
        prefs.set_tray_window(PROVIDER_OPENCODE, "rolling:primary".to_owned());
        assert!(prefs.is_visible(PROVIDER_OPENCODE));
    }

    #[test]
    fn alert_thresholds_default_normalize_and_fall_back() {
        let mut prefs = AppPrefs::default();
        assert_eq!(prefs.alert_thresholds(), vec![95.0, 80.0]);
        // Stored ascending; the engine reads them descending.
        prefs.usage_alert_thresholds = vec![60, 90];
        assert_eq!(prefs.alert_thresholds(), vec![90.0, 60.0]);
        // Hand-edited garbage (out of range, empty) falls back to defaults.
        prefs.usage_alert_thresholds = vec![0, 250];
        assert_eq!(prefs.alert_thresholds(), vec![95.0, 80.0]);
        prefs.usage_alert_thresholds = vec![];
        assert_eq!(prefs.alert_thresholds(), vec![95.0, 80.0]);
    }

    #[test]
    fn alert_thresholds_validation() {
        assert_eq!(
            normalize_alert_thresholds(&[95, 80, 80]).unwrap(),
            vec![80, 95]
        );
        assert!(normalize_alert_thresholds(&[]).is_err());
        assert!(normalize_alert_thresholds(&[0]).is_err());
        assert!(normalize_alert_thresholds(&[101]).is_err());
        assert!(normalize_alert_thresholds(&[1, 2, 3, 4, 5]).is_err());
        // An old prefs file without the key still parses.
        let prefs: AppPrefs = serde_json::from_str(r#"{"usageAlerts":true}"#).unwrap();
        assert_eq!(prefs.usage_alert_thresholds, vec![80, 95]);
    }

    #[test]
    fn pace_alerts_default_on_and_are_written_only_when_off() {
        // A file from before the key existed (and every older shape) keeps
        // pace alerts on.
        let prefs: AppPrefs = serde_json::from_str(r#"{"usageAlerts":true}"#).unwrap();
        assert!(prefs.pace_alerts);
        let encoded = serde_json::to_string(&AppPrefs::default()).unwrap();
        assert!(!encoded.contains("paceAlerts"));

        let off = AppPrefs {
            pace_alerts: false,
            ..AppPrefs::default()
        };
        let encoded = serde_json::to_string(&off).unwrap();
        assert!(encoded.contains(r#""paceAlerts":false"#));
        let reloaded = parse_prefs(&encoded).expect("prefs");
        assert!(!reloaded.pace_alerts);
        assert_eq!(reloaded, off);
    }

    #[test]
    fn update_persists_and_reloads() {
        let path = std::env::temp_dir().join(format!("usagebar-prefs-{}.json", std::process::id()));
        let store = PrefsStore::load(path.clone());
        store.update(|prefs| prefs.combined_tray = false).unwrap();
        let reloaded = PrefsStore::load(path.clone());
        assert!(!reloaded.get().combined_tray);
        assert!(reloaded.get().usage_alerts);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn concurrent_updates_leave_the_latest_state_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "usagebar-prefs-concurrent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("preferences.json");
        let store = std::sync::Arc::new(PrefsStore::load(path.clone()));
        let threads: Vec<_> = (0..8)
            .map(|thread| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for round in 0..25 {
                        store
                            .update(|prefs| {
                                prefs.set_tray_window(
                                    &format!("tool-{thread}"),
                                    format!("w{round}"),
                                );
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        // Whatever order the writers ran in, the file matches memory: every
        // thread's last choice survives a reload.
        let saved = parse_prefs(&fs::read_to_string(&path).unwrap()).expect("valid prefs");
        assert_eq!(saved, store.get());
        for thread in 0..8 {
            assert_eq!(saved.tray_window(&format!("tool-{thread}")), "w24");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn saving_replaces_the_file_whole_and_leaves_no_temporary_copy() {
        let dir = std::env::temp_dir().join(format!(
            "usagebar-prefs-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        // The config directory does not exist yet on a first launch.
        let path = dir.join("nested").join("preferences.json");
        let store = PrefsStore::load(path.clone());
        store.update(|prefs| prefs.dense_layout = true).unwrap();
        store
            .update(|prefs| prefs.onboarding_complete = true)
            .unwrap();

        let saved = parse_prefs(&fs::read_to_string(&path).unwrap()).expect("valid prefs");
        assert!(saved.dense_layout);
        assert!(saved.onboarding_complete);
        assert!(!dir.join("nested").join("preferences.json.tmp").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_save_keeps_the_previous_state() {
        let dir = std::env::temp_dir().join(format!(
            "usagebar-prefs-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("not-a-directory");
        fs::write(&blocker, b"file").unwrap();
        let store = PrefsStore::load(blocker.join("preferences.json"));
        assert!(!store.get().dense_layout);
        assert!(store.update(|prefs| prefs.dense_layout = true).is_err());
        assert!(!store.get().dense_layout);
        let _ = fs::remove_dir_all(dir);
    }
}
