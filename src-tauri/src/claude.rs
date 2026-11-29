//! Claude Code usage provider.
//!
//! Claude Code hands its own 5-hour and weekly usage (`rate_limits`) to the
//! status line command configured in its `settings.json`. Connecting adds
//! UsageBar's executable there (`usagebar --claude-statusline <profile>`); that
//! process saves the numbers to a local file this meter reads. An existing
//! status line keeps working: UsageBar passes Claude Code's JSON through to it.
//!
//! UsageBar never reads, uses or renews Claude Code's login, and sends nothing
//! to Anthropic. The trade-off is that the meter only moves while Claude Code
//! is running.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{Mutex, RwLock};

use crate::accounts::{self, AccountContext, ActiveSource, Source};
use crate::codex::process::ConnectionState;
use crate::provider::{now_unix_seconds, parse_reset_timestamp, window_snapshot};
use crate::statusline::{
    modified_millis, read_settings, read_snapshot, statusline_command, statusline_entry,
    write_settings,
};
use crate::tray;

/// First argument that turns the UsageBar executable into Claude Code's status
/// line command instead of starting the app.
pub const STATUSLINE_FLAG: &str = "--claude-statusline";
/// Passes Claude Code's JSON through to the user's own status line command.
const TEE_FLAG: &str = "--tee";
const TOOL: &str = "claude";

/// Claude reports the same shape as every other optional provider. The name
/// stays because commands and the demo fixtures refer to it.
pub type ClaudeState = crate::provider::ProviderState;

#[derive(Clone)]
pub struct ClaudeManager {
    app: AppHandle,
    state: Arc<RwLock<ClaudeState>>,
    refresh_lock: Arc<Mutex<()>>,
    /// Modification times of the saved usage and settings.json at the last
    /// check, so a new status line write refreshes the meter within a tick.
    stamp: Arc<Mutex<Option<String>>>,
}

impl ClaudeManager {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(crate::demo::initial_claude())),
            refresh_lock: Arc::new(Mutex::new(())),
            stamp: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn snapshot(&self) -> ClaudeState {
        self.state.read().await.clone()
    }

    /// Whether Claude Code saved new usage (or the settings changed) since the
    /// last check. Only file metadata is read. The first call records a
    /// baseline and reports no change.
    pub async fn source_changed(&self) -> bool {
        if crate::demo::enabled() {
            return false;
        }
        let active = accounts::active(&self.app, "claude");
        let stamp = [
            crate::statusline::snapshot_path(TOOL, &active.id),
            config_dir(&active.source).map(|dir| dir.join("settings.json")),
        ]
        .map(|path| path.as_deref().and_then(modified_millis).unwrap_or(0))
        .map(|millis| millis.to_string())
        .join("|");
        let mut last = self.stamp.lock().await;
        let changed = last.as_ref().is_some_and(|previous| *previous != stamp);
        *last = Some(stamp);
        changed
    }

    pub async fn refresh(&self) -> Result<ClaudeState, String> {
        self.refresh_inner(false).await
    }

    /// User-initiated refresh (Retry / Connect): also adds UsageBar to Claude
    /// Code's status line when it is not there yet.
    pub async fn refresh_from_user(&self) -> Result<ClaudeState, String> {
        self.refresh_inner(true).await
    }

    /// Takes UsageBar back out of Claude Code's status line, restoring the
    /// user's own command if there was one.
    pub async fn disconnect(&self) -> Result<ClaudeState, String> {
        {
            let _guard = self.refresh_lock.lock().await;
            let source = accounts::active(&self.app, "claude");
            if let Some(dir) = config_dir(&source.source) {
                remove_statusline(&dir.join("settings.json"))?;
            }
        }
        self.refresh().await
    }

    async fn refresh_inner(&self, connect: bool) -> Result<ClaudeState, String> {
        if crate::demo::enabled()
            || !self
                .app
                .state::<crate::prefs::PrefsStore>()
                .get()
                .is_visible(crate::prefs::PROVIDER_CLAUDE)
        {
            return Ok(self.snapshot().await);
        }
        let _guard = self.refresh_lock.lock().await;
        let source = accounts::active(&self.app, "claude");
        let Some(dir) = config_dir(&source.source).filter(|dir| dir.is_dir()) else {
            let message = source
                .problem
                .clone()
                .unwrap_or_else(|| missing_message(&source));
            self.set_connection(ConnectionState::CliNotFound, Some(message))
                .await;
            return Ok(self.snapshot().await);
        };
        let settings = dir.join("settings.json");
        let ours = match std::env::current_exe() {
            Ok(exe) => our_command(&exe, &source.id),
            Err(error) => {
                let message = format!("UsageBar could not locate its own program: {error}");
                self.set_connection(ConnectionState::Error, Some(message.clone()))
                    .await;
                return Err(message);
            }
        };
        let linked = match sync_statusline(&settings, &ours, connect) {
            Ok(linked) => linked,
            Err(error) => {
                let message = format!(
                    "UsageBar could not update {}: {error}. To connect by hand, add \"statusLine\": {{\"type\": \"command\", \"command\": {}}} to that file.",
                    settings.display(),
                    Value::from(ours)
                );
                self.set_connection(ConnectionState::Disconnected, Some(message.clone()))
                    .await;
                return Err(message);
            }
        };
        if !linked {
            self.set_connection(
                ConnectionState::Disconnected,
                Some(format!(
                    "Click Connect to let Claude Code pass its usage to UsageBar. This adds UsageBar to Claude Code's status line in {}; any status line you already have keeps working.",
                    settings.display()
                )),
            )
            .await;
            return Ok(self.snapshot().await);
        }

        let saved = crate::statusline::snapshot_path(TOOL, &source.id)
            .and_then(|path| read_snapshot(&path));
        let Some(saved) = saved else {
            self.set_connection(
                ConnectionState::NotAuthenticated,
                Some("Connected. Send a message in Claude Code and the meter fills in. Claude Code reports usage for Pro, Max and Ultra plans.".into()),
            )
            .await;
            return Ok(self.snapshot().await);
        };
        let now = now_unix_seconds();
        let rate_limits = normalize_statusline(saved.get("quota").unwrap_or(&Value::Null), now);
        let context = AccountContext {
            scope_id: Some(accounts::scope_id("claude", &source.id, "statusline")),
            source_label: source.label.clone(),
            masked_identity: None,
        };
        {
            let mut state = self.state.write().await;
            state.connection = ConnectionState::Connected;
            state.diagnostic = None;
            state.account = Some(context.apply(json!({ "type": "statusline" })));
            state.rate_limits = Some(rate_limits.clone());
            state.updated_at = saved.get("savedAt").and_then(Value::as_u64).or(Some(now));
        }
        if let Some(alerts) = self.app.try_state::<crate::alerts::UsageAlerts>() {
            alerts
                .observe_for(&self.app, "Claude Code", &source, &context, &rate_limits)
                .await;
        }
        self.emit_state().await;
        Ok(self.snapshot().await)
    }

    async fn set_connection(&self, connection: ConnectionState, diagnostic: Option<String>) {
        {
            let mut state = self.state.write().await;
            state.connection = connection;
            state.diagnostic = diagnostic;
            if connection != ConnectionState::Error {
                state.account = None;
                state.rate_limits = None;
                state.updated_at = None;
            }
        }
        self.emit_state().await;
    }

    async fn emit_state(&self) {
        let state = self.snapshot().await;
        let _ = self.app.emit("claude://state", state);
        self.update_tray().await;
    }

    pub async fn update_tray(&self) {
        // Every provider shares one menu-bar item; the coordinator reads all.
        tray::refresh_unified_tray(&self.app).await;
    }
}

fn missing_message(source: &ActiveSource) -> String {
    match source.source {
        Source::Default => "No Claude Code setup was found on this computer".to_owned(),
        _ => format!(
            "No Claude Code setup was found for “{}”. Switch profile or run Claude Code there.",
            source.label
        ),
    }
}

/// The Claude config folder this selection belongs to. A pinned profile folder
/// is its own config root; everything else follows the default root.
fn config_dir(source: &Source) -> Option<PathBuf> {
    match source {
        Source::ClaudeFile(path) => path.parent().map(Path::to_path_buf),
        Source::Unavailable => None,
        _ => claude_config_dir(),
    }
}

fn claude_config_dir() -> Option<PathBuf> {
    if let Some(directory) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(directory));
    }
    Some(crate::platform::home_dir()?.join(".claude"))
}

/// `<exe> --claude-statusline <profile>`, written so Git Bash, sh and zsh all
/// run it. Forward slashes keep Git Bash from eating Windows backslashes.
// shortcut: a quoted path is a string, not a command, in PowerShell (used by
// Claude Code on Windows only when Git Bash is missing); upgrade to a
// space-free short path if that combination shows up.
fn our_command(exe: &Path, profile: &str) -> String {
    let path = crate::statusline::command_path(exe);
    let path = if path.contains(' ') {
        format!("\"{path}\"")
    } else {
        path
    };
    format!("{path} {STATUSLINE_FLAG} {profile}")
}

/// UsageBar first, then the user's own command, which receives the same JSON.
fn compose(ours: &str, previous: Option<&str>) -> String {
    match previous {
        Some(previous) => format!("{ours} {TEE_FLAG} | {previous}"),
        None => ours.to_owned(),
    }
}

/// The user's own command inside one of ours, if any.
fn previous_command(command: &str) -> Option<&str> {
    command
        .split_once(&format!(" {TEE_FLAG} | "))
        .map(|(_, previous)| previous)
        .filter(|previous| !previous.trim().is_empty())
}

fn is_ours(command: &str) -> bool {
    command.contains(&format!(" {STATUSLINE_FLAG} "))
}

/// Whether UsageBar is Claude Code's status line after this call. An entry of
/// ours that points at an old program path (the app moved or was reinstalled)
/// is repaired; `install` also adds one when there is none.
fn sync_statusline(path: &Path, ours: &str, install: bool) -> Result<bool, String> {
    let mut settings = read_settings(path)?;
    let current = statusline_command(&settings).map(str::to_owned);
    let wanted = match current.as_deref() {
        // Another UsageBar copy (a dev build, say) that still exists keeps its
        // entry, or two copies would rewrite the file back and forth.
        Some(command)
            if !install && crate::statusline::other_copy_alive(command, ours, STATUSLINE_FLAG) =>
        {
            return Ok(true)
        }
        Some(command) if is_ours(command) => compose(ours, previous_command(command)),
        _ if !install => return Ok(false),
        Some(command) if !command.trim().is_empty() => compose(ours, Some(command)),
        _ => ours.to_owned(),
    };
    if current.as_deref() == Some(wanted.as_str()) {
        return Ok(true);
    }
    let line = statusline_entry(&mut settings)?;
    line["type"] = json!("command");
    line["command"] = json!(wanted);
    write_settings(path, &settings)?;
    Ok(true)
}

/// Restores the status line UsageBar wrapped, or removes the one it added.
fn remove_statusline(path: &Path) -> Result<(), String> {
    let mut settings = read_settings(path)?;
    let Some(command) = statusline_command(&settings).filter(|command| is_ours(command)) else {
        return Ok(());
    };
    match previous_command(command).map(str::to_owned) {
        Some(previous) => settings["statusLine"]["command"] = json!(previous),
        None => {
            if let Some(root) = settings.as_object_mut() {
                root.remove("statusLine");
            }
        }
    }
    write_settings(path, &settings)
}

/// Entry point when Claude Code runs UsageBar as its status line command.
/// Never fails: a broken status line would be worse than a stale meter.
pub fn statusline_main(args: &[String]) -> i32 {
    use std::io::Write;
    let input = crate::statusline::read_stdin();
    let parsed: Option<Value> = serde_json::from_slice(&input).ok();
    let mut out = std::io::stdout();
    if args.iter().any(|arg| arg == TEE_FLAG) {
        let _ = out.write_all(&input);
    } else if let Some(value) = &parsed {
        let _ = writeln!(out, "{}", status_text(value));
    }
    let _ = out.flush();
    let limits = parsed
        .as_ref()
        .and_then(|value| value.get("rate_limits"))
        .filter(|limits| limits.is_object());
    let path = args
        .first()
        .and_then(|profile| crate::statusline::snapshot_path(TOOL, profile));
    if let (Some(path), Some(limits)) = (path, limits) {
        let _ = crate::statusline::save_snapshot(&path, limits, Map::new(), now_unix_seconds());
    }
    0
}

/// The status line shown when the user had none of their own.
fn status_text(value: &Value) -> String {
    let mut parts: Vec<String> = value
        .pointer("/model/display_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .into_iter()
        .collect();
    for (key, label) in [("five_hour", "5h"), ("seven_day", "week")] {
        if let Some(used) = value
            .pointer(&format!("/rate_limits/{key}/used_percentage"))
            .and_then(Value::as_f64)
        {
            parts.push(format!("{label} {used:.0}%"));
        }
    }
    parts.join(" · ")
}

/// Reshapes the saved `rate_limits` into the `rateLimitsByLimitId` structure
/// the Codex App Server emits, so the tray and the renderer reuse one
/// pipeline. A window whose reset time has passed reads as unused.
fn normalize_statusline(limits: &Value, now: u64) -> Value {
    let mut by_id = Map::new();
    for (key, id, kind, minutes) in [
        ("five_hour", "five-hour", "primary", 300.0),
        ("seven_day", "seven-day", "secondary", 10_080.0),
    ] {
        let Some(window) = limits.get(key) else {
            continue;
        };
        let Some(used) = window.get("used_percentage").and_then(Value::as_f64) else {
            continue;
        };
        let resets_at = parse_reset_timestamp(window.get("resets_at"));
        let (used, resets_at) = match resets_at {
            Some(reset) if reset <= now as f64 => (0.0, None),
            _ => (used, resets_at),
        };
        let mut snapshot = Map::new();
        snapshot.insert("limitId".into(), Value::from(id));
        if used >= 100.0 {
            snapshot.insert("rateLimitReachedType".into(), Value::from("limit_reached"));
        }
        snapshot.insert(kind.into(), window_snapshot(used, Some(minutes), resets_at));
        by_id.insert(id.into(), Value::Object(snapshot));
    }
    json!({ "rateLimitsByLimitId": Value::Object(by_id) })
}

/// Opening the popover re-reads the saved usage, which costs one local read.
pub fn refresh_on_open(app: &AppHandle) {
    let Some(manager) = app
        .try_state::<ClaudeManager>()
        .map(|state| state.inner().clone())
    else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let _ = manager.refresh().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: &str = "C:/Users/a b/usagebar.exe --claude-statusline default";

    #[test]
    fn the_command_survives_git_bash() {
        assert_eq!(
            our_command(
                Path::new(r"C:\Program Files\UsageBar\usagebar.exe"),
                "default"
            ),
            "\"C:/Program Files/UsageBar/usagebar.exe\" --claude-statusline default"
        );
        assert_eq!(
            our_command(
                Path::new("/Applications/UsageBar.app/Contents/MacOS/usagebar"),
                "custom-1"
            ),
            "/Applications/UsageBar.app/Contents/MacOS/usagebar --claude-statusline custom-1"
        );
    }

    #[test]
    fn connecting_wraps_an_existing_status_line_and_disconnecting_restores_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let original = r#"{"model":"opus","statusLine":{"type":"command","command":"~/.claude/line.sh","padding":2}}"#;
        std::fs::write(&path, original).unwrap();

        // Background polls never install.
        assert!(!sync_statusline(&path, OURS, false).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        assert!(sync_statusline(&path, OURS, true).unwrap());
        let settings = read_settings(&path).unwrap();
        assert_eq!(
            statusline_command(&settings),
            Some(format!("{OURS} --tee | ~/.claude/line.sh").as_str())
        );
        assert_eq!(settings["statusLine"]["padding"], 2);
        assert_eq!(settings["model"], "opus");
        assert_eq!(
            std::fs::read_to_string(path.with_extension("json.usagebar-backup")).unwrap(),
            original
        );

        // A moved app is repaired without wrapping twice.
        let moved = "/new/usagebar --claude-statusline default";
        assert!(sync_statusline(&path, moved, false).unwrap());
        assert_eq!(
            statusline_command(&read_settings(&path).unwrap()),
            Some(format!("{moved} --tee | ~/.claude/line.sh").as_str())
        );

        // A second copy that still exists (a dev build) is left alone by polls.
        let other = tmp.path().join("usagebar.exe");
        std::fs::write(&other, "").unwrap();
        let other_command = our_command(&other, "default");
        assert!(sync_statusline(&path, &other_command, true).unwrap());
        assert!(sync_statusline(&path, OURS, false).unwrap());
        assert!(statusline_command(&read_settings(&path).unwrap())
            .unwrap()
            .starts_with(&other_command));

        remove_statusline(&path).unwrap();
        let settings = read_settings(&path).unwrap();
        assert_eq!(statusline_command(&settings), Some("~/.claude/line.sh"));
        assert_eq!(settings["statusLine"]["padding"], 2);
    }

    #[test]
    fn connecting_without_a_status_line_adds_and_then_removes_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        assert!(sync_statusline(&path, OURS, true).unwrap());
        assert_eq!(
            read_settings(&path).unwrap(),
            json!({ "statusLine": { "type": "command", "command": OURS } })
        );
        remove_statusline(&path).unwrap();
        assert_eq!(read_settings(&path).unwrap(), json!({}));
    }

    #[test]
    fn unreadable_settings_are_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        std::fs::write(&path, "{ // comment\n}").unwrap();
        assert!(sync_statusline(&path, OURS, true).is_err());
        assert!(remove_statusline(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ // comment\n}");
    }

    #[test]
    fn a_reset_window_reads_as_unused() {
        let quota = json!({
            "five_hour": { "used_percentage": 23.5, "resets_at": 1_000 },
            "seven_day": { "used_percentage": 100.0, "resets_at": 9_000 }
        });
        let limits = normalize_statusline(&quota, 2_000);
        let five = &limits["rateLimitsByLimitId"]["five-hour"];
        assert_eq!(five["primary"]["usedPercent"], 0.0);
        assert!(five["primary"].get("resetsAt").is_none());
        let week = &limits["rateLimitsByLimitId"]["seven-day"];
        assert_eq!(week["secondary"]["usedPercent"], 100.0);
        assert_eq!(week["secondary"]["windowDurationMins"], 10_080.0);
        assert_eq!(week["rateLimitReachedType"], "limit_reached");
    }

    #[test]
    fn the_default_status_text_names_the_model_and_both_windows() {
        let value = json!({
            "model": { "display_name": "Opus" },
            "rate_limits": { "five_hour": { "used_percentage": 23.5 }, "seven_day": { "used_percentage": 41.2 } }
        });
        assert_eq!(status_text(&value), "Opus · 5h 24% · week 41%");
        assert_eq!(status_text(&json!({})), "");
    }

    #[test]
    fn a_pinned_profile_uses_its_own_config_folder() {
        let file = PathBuf::from("profiles")
            .join("work")
            .join(".credentials.json");
        assert_eq!(
            config_dir(&Source::ClaudeFile(file)),
            Some(PathBuf::from("profiles").join("work"))
        );
        assert_eq!(config_dir(&Source::Unavailable), None);
    }
}
