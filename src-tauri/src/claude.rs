//! Claude Code usage provider.
//!
//! Two sources, both Claude Code itself:
//!
//! - Every few minutes UsageBar starts the user's own `claude` and asks it for
//!   plan usage on its SDK control channel (`get_usage`), the way an Agent SDK
//!   host does. No prompt is sent, so no model runs; Claude Code makes its own
//!   usual usage request with its own login. This also gives the plan name and
//!   the per-model weekly windows.
//! - Optionally, Connect adds UsageBar to Claude Code's status line
//!   (`usagebar --claude-statusline <profile>`), which hands over the 5-hour
//!   and weekly numbers live while Claude Code runs. An existing status line
//!   keeps working: UsageBar passes Claude Code's JSON through to it.
//!
//! UsageBar never reads, uses or renews Claude Code's login, and sends nothing
//! to Anthropic itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{Mutex, RwLock};

use crate::accounts::{self, AccountContext, ActiveSource, Source};
use crate::codex::process::ConnectionState;
use crate::official_cli::ClaudeUsage;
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
/// Spacing between background usage checks: the same cadence the meter has
/// always polled at. Failures back off up to `PROBE_MAX_SECS`.
const PROBE_EVERY_SECS: u64 = crate::registry::MIN_RETRY_SECS;
const PROBE_MAX_SECS: u64 = 60 * 60;
/// A Retry or Connect click may check again this soon.
const PROBE_USER_MIN_SECS: u64 = 30;
/// While the status line reports live, a check this recent is enough for the
/// plan name and the per-model windows it does not carry.
const PROBE_WHILE_LIVE_SECS: u64 = 15 * 60;

/// Shown when no `claude` program is installed. The VS Code (or other editor)
/// extension carries a private copy that UsageBar leaves alone, so people who
/// use Claude only there are pointed at the command line version, which
/// shares their account.
#[cfg(target_os = "windows")]
const NOT_FOUND_MESSAGE: &str = "Claude Code's `claude` command was not found. If you use Claude only in VS Code or another editor, also install the command line version: run `irm https://claude.ai/install.ps1 | iex` in PowerShell, then `claude` once to sign in, and click Retry. It shares your account, so the meter covers all your Claude use";
#[cfg(not(target_os = "windows"))]
const NOT_FOUND_MESSAGE: &str = "Claude Code's `claude` command was not found. If you use Claude only in VS Code or another editor, also install the command line version: run `curl -fsSL https://claude.ai/install.sh | bash` in Terminal, then `claude` once to sign in, and click Retry. It shares your account, so the meter covers all your Claude use";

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
    probe: Arc<Mutex<ProbeState>>,
}

/// The last usage reported by the user's own `claude`, per profile.
#[derive(Default)]
struct ProbeState {
    profile: String,
    last_attempt: u64,
    failures: u32,
    last: Option<ProbeReading>,
    last_error: Option<String>,
}

#[derive(Clone)]
struct ProbeReading {
    at: u64,
    usage: ClaudeUsage,
}

impl ClaudeManager {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(crate::demo::initial_claude())),
            refresh_lock: Arc::new(Mutex::new(())),
            stamp: Arc::new(Mutex::new(None)),
            probe: Arc::new(Mutex::new(ProbeState::default())),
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
        let linked = link_statusline(&settings, &source.id, connect);

        let now = now_unix_seconds();
        let statusline = crate::statusline::snapshot_path(TOOL, &source.id)
            .and_then(|path| read_snapshot(&path))
            .and_then(|saved| {
                let at = saved.get("savedAt").and_then(Value::as_u64)?;
                Some((at, saved.get("quota").cloned().unwrap_or(Value::Null)))
            });
        let probe = self
            .check_usage(
                &source,
                &dir,
                now,
                connect,
                statusline.as_ref().map(|(at, _)| *at),
            )
            .await;

        let Some((rate_limits, updated_at)) = combine(probe.as_ref(), statusline.as_ref(), now)
        else {
            let probe_error = self.probe.lock().await.last_error.clone();
            let (connection, message) = match &linked {
                Err(error) => (
                    ConnectionState::Disconnected,
                    format!("UsageBar could not update {}: {error}", settings.display()),
                ),
                // Only the command line runs status lines, so without it
                // Connect could never fill the meter: say what is missing.
                Ok(_) if probe_error.as_deref() == Some(NOT_FOUND_MESSAGE) => (
                    ConnectionState::Disconnected,
                    format!("{NOT_FOUND_MESSAGE}."),
                ),
                Ok(true) => (
                    ConnectionState::NotAuthenticated,
                    "Connected. Send a message in Claude Code and the meter fills in. Claude Code reports usage for Pro, Max and Ultra plans.".to_owned(),
                ),
                Ok(false) => (
                    ConnectionState::Disconnected,
                    format!(
                        "{}Click Connect to let Claude Code pass its usage to UsageBar through its status line in {}; any status line you already have keeps working.",
                        probe_error.map(|error| format!("{error}. ")).unwrap_or_default(),
                        settings.display()
                    ),
                ),
            };
            self.set_connection(connection, Some(message.clone())).await;
            return match linked {
                Err(_) if connect => Err(message),
                _ => Ok(self.snapshot().await),
            };
        };

        let context = AccountContext {
            scope_id: Some(accounts::scope_id("claude", &source.id, "statusline")),
            source_label: source.label.clone(),
            // Claude Code names the signed-in account when asked for usage;
            // only a masked form is kept, as for Antigravity.
            masked_identity: probe
                .as_ref()
                .and_then(|reading| reading.usage.email.as_deref())
                .and_then(accounts::mask_email),
        };
        let plan = probe
            .as_ref()
            .and_then(|reading| reading.usage.plan.clone());
        {
            let mut state = self.state.write().await;
            state.connection = ConnectionState::Connected;
            state.diagnostic = None;
            state.account = Some(context.apply(json!({ "type": "oauth", "planType": plan })));
            state.rate_limits = Some(rate_limits.clone());
            state.updated_at = Some(updated_at);
        }
        if let Some(alerts) = self.app.try_state::<crate::alerts::UsageAlerts>() {
            alerts
                .observe_for(&self.app, "Claude Code", &source, &context, &rate_limits)
                .await;
        }
        self.emit_state().await;
        match linked {
            // The meter works, but the Connect click itself did not: say why.
            Err(error) if connect => Err(format!(
                "UsageBar could not update {}: {error}",
                settings.display()
            )),
            _ => Ok(self.snapshot().await),
        }
    }

    /// Asks the user's own `claude` for usage when a check is due, and returns
    /// the newest reading this profile has.
    async fn check_usage(
        &self,
        source: &ActiveSource,
        dir: &Path,
        now: u64,
        user: bool,
        statusline_at: Option<u64>,
    ) -> Option<ProbeReading> {
        let mut probe = self.probe.lock().await;
        if probe.profile != source.id {
            *probe = ProbeState {
                profile: source.id.clone(),
                ..ProbeState::default()
            };
        }
        // Nobody is looking: wait until they are back (the next tick after
        // that checks), or until they open the popover or click Retry.
        if !probe_due(&probe, now, user, statusline_at) || (!user && crate::platform::user_away()) {
            return probe.last.clone();
        }
        probe.last_attempt = now;
        let result = match crate::official_cli::find("claude") {
            None => Err(NOT_FOUND_MESSAGE.to_owned()),
            Some(exe) => {
                // A pinned profile folder is its own config root; the default
                // one is left to Claude Code, whose Keychain entry depends on it.
                let config = matches!(source.source, Source::ClaudeFile(_)).then_some(dir);
                match crate::statusline::app_data_dir() {
                    Some(work) => {
                        crate::official_cli::claude_usage(&exe, config, &work.join("claude-probe"))
                            .await
                    }
                    None => Err("UsageBar's data folder is unavailable".to_owned()),
                }
            }
        };
        match result {
            Ok(usage) => {
                probe.failures = 0;
                probe.last_error = None;
                probe.last = Some(ProbeReading { at: now, usage });
            }
            Err(error) => {
                probe.failures = probe.failures.saturating_add(1);
                probe.last_error = Some(error);
            }
        }
        probe.last.clone()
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

/// `<exe> --claude-statusline <profile>`, written so Git Bash, sh, zsh and
/// PowerShell all run it: Windows paths use their space-free short form, and a
/// path that still has spaces (short names turned off) is quoted for the
/// shells that accept it.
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

/// Keeps UsageBar's status line entry pointing at this program (`install`
/// also adds one). Returns whether UsageBar is the status line afterwards.
fn link_statusline(settings: &Path, profile: &str, install: bool) -> Result<bool, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("UsageBar could not locate its own program: {error}"))?;
    let ours = our_command(&exe, profile);
    if let Some(problem) = crate::statusline::install_location_problem(&exe) {
        // Never write a path that is about to disappear. An entry that is
        // already there stays as it is.
        let current = read_settings(settings)?;
        return match statusline_command(&current) {
            Some(command) if is_ours(command) => Ok(true),
            _ if install => Err(problem),
            _ => Ok(false),
        };
    }
    sync_statusline(settings, &ours, install).map_err(|error| {
        format!(
            "{error}. To connect by hand, add \"statusLine\": {{\"type\": \"command\", \"command\": {}}} to that file",
            Value::from(ours)
        )
    })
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

/// Whether a usage check is due: the steady cadence (backing off after
/// failures), sooner on a click, and rarer while the status line reports live.
fn probe_due(probe: &ProbeState, now: u64, user: bool, statusline_at: Option<u64>) -> bool {
    let spacing = if user {
        PROBE_USER_MIN_SECS
    } else if probe.failures == 0 {
        PROBE_EVERY_SECS
    } else {
        PROBE_EVERY_SECS
            .saturating_mul(1 << probe.failures.min(4))
            .min(PROBE_MAX_SECS)
    };
    if probe.last_attempt != 0 && now.saturating_sub(probe.last_attempt) < spacing {
        return false;
    }
    let live =
        statusline_at.is_some_and(|at| now.saturating_sub(at) < crate::registry::STALE_AFTER_SECS);
    let recent = probe
        .last
        .as_ref()
        .is_some_and(|reading| now.saturating_sub(reading.at) < PROBE_WHILE_LIVE_SECS);
    user || !(live && recent)
}

/// The meter's windows from the newest of both sources, and when they were
/// read. The checked reading carries every window; a newer status line report
/// replaces its 5-hour and weekly numbers.
fn combine(
    probe: Option<&ProbeReading>,
    statusline: Option<&(u64, Value)>,
    now: u64,
) -> Option<(Value, u64)> {
    let checked = probe.map(|reading| (normalize_usage(&reading.usage.rate_limits), reading.at));
    let live = statusline.map(|(at, quota)| (normalize_statusline(quota, now), *at));
    let (mut limits, updated_at) = match (checked, live) {
        (Some((mut checked, checked_at)), Some((live, live_at))) if live_at > checked_at => {
            if let (Some(into), Some(from)) = (
                checked
                    .get_mut("rateLimitsByLimitId")
                    .and_then(Value::as_object_mut),
                live.get("rateLimitsByLimitId").and_then(Value::as_object),
            ) {
                into.extend(from.clone());
            }
            (checked, live_at)
        }
        (Some(checked), _) => checked,
        (None, Some(live)) => live,
        (None, None) => return None,
    };
    clear_passed_resets(&mut limits, now);
    Some((limits, updated_at))
}

/// A window whose reset time has passed reads as unused until the next report.
fn clear_passed_resets(limits: &mut Value, now: u64) {
    let Some(by_id) = limits
        .get_mut("rateLimitsByLimitId")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for entry in by_id.values_mut() {
        let mut reset = false;
        for kind in ["primary", "secondary"] {
            let Some(window) = entry.get_mut(kind).and_then(Value::as_object_mut) else {
                continue;
            };
            if window
                .get("resetsAt")
                .and_then(Value::as_f64)
                .is_some_and(|at| at <= now as f64)
            {
                window.insert("usedPercent".into(), json!(0.0));
                window.remove("resetsAt");
                reset = true;
            }
        }
        if reset {
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("rateLimitReachedType");
            }
        }
    }
}

/// Reshapes the status line's `rate_limits` into the `rateLimitsByLimitId`
/// structure the Codex App Server emits, with the same window ids as a usage
/// check, so the tray's saved window choice and the alerts follow either one.
fn normalize_statusline(limits: &Value, now: u64) -> Value {
    let mut by_id = Map::new();
    for (key, id, kind, minutes, name) in [
        ("five_hour", "session", "primary", 300.0, None),
        (
            "seven_day",
            "weekly-all",
            "secondary",
            10_080.0,
            Some("All models"),
        ),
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
        if let Some(name) = name {
            snapshot.insert("limitName".into(), Value::from(name));
        }
        if used >= 100.0 {
            snapshot.insert("rateLimitReachedType".into(), Value::from("limit_reached"));
        }
        snapshot.insert(kind.into(), window_snapshot(used, Some(minutes), resets_at));
        by_id.insert(id.into(), Value::Object(snapshot));
    }
    json!({ "rateLimitsByLimitId": Value::Object(by_id) })
}

/// Reshapes Claude Code's usage report (the `rate_limits` of `get_usage`, the
/// same payload as Claude's usage endpoint) into the `rateLimitsByLimitId`
/// structure the Codex App Server emits, so the tray and the renderer reuse
/// one pipeline.
fn normalize_usage(raw: &Value) -> Value {
    let mut by_id = Map::new();
    // The `limits` entries and the legacy `five_hour`/`seven_day` objects
    // describe the same windows, and either side can report `resets_at: null`
    // on its own. Carrying the legacy timestamp across avoids showing "reset
    // time unavailable" when the other half of the payload knows the answer.
    let session_fallback = parse_reset_timestamp(raw.pointer("/five_hour/resets_at"));
    let weekly_fallback = parse_reset_timestamp(raw.pointer("/seven_day/resets_at"));
    if let Some(limits) = raw.get("limits").and_then(Value::as_array) {
        for limit in limits {
            let Some(entry) = normalize_limit_entry(limit, session_fallback, weekly_fallback)
            else {
                continue;
            };
            by_id.insert(entry.0, entry.1);
        }
    }
    if by_id.is_empty() {
        for (key, id, kind, duration, name) in [
            ("five_hour", "session", "primary", 300.0, None),
            (
                "seven_day",
                "weekly-all",
                "secondary",
                10_080.0,
                Some("All models"),
            ),
        ] {
            let Some(window) = raw.get(key) else { continue };
            let Some(used) = window.get("utilization").and_then(Value::as_f64) else {
                continue;
            };
            let mut snapshot = Map::new();
            snapshot.insert("limitId".into(), Value::from(id));
            if let Some(name) = name {
                snapshot.insert("limitName".into(), Value::from(name));
            }
            snapshot.insert(
                kind.into(),
                window_snapshot(
                    used,
                    Some(duration),
                    parse_reset_timestamp(window.get("resets_at")),
                ),
            );
            by_id.insert(id.into(), Value::Object(snapshot));
        }
    }
    json!({ "rateLimitsByLimitId": Value::Object(by_id) })
}

fn normalize_limit_entry(
    limit: &Value,
    session_fallback: Option<f64>,
    weekly_fallback: Option<f64>,
) -> Option<(String, Value)> {
    let used = limit
        .get("percent")
        .and_then(Value::as_f64)
        .or_else(|| limit.get("utilization").and_then(Value::as_f64))?;
    let kind = limit.get("kind").and_then(Value::as_str).unwrap_or("limit");
    let group = limit.get("group").and_then(Value::as_str).unwrap_or(kind);
    let scope_name = limit
        .pointer("/scope/model/display_name")
        .or_else(|| limit.pointer("/scope/surface/display_name"))
        .and_then(Value::as_str);

    let duration = if group == "session" || kind == "session" {
        Some(300.0)
    } else if group.contains("weekly") || kind.contains("weekly") {
        Some(10_080.0)
    } else if group.contains("daily") || kind.contains("daily") {
        Some(1_440.0)
    } else {
        None
    };
    let window_kind = if duration == Some(300.0) {
        "primary"
    } else {
        "secondary"
    };

    let mut id = kind.replace('_', "-");
    if let Some(name) = scope_name {
        id = format!("{id}-{}", name.to_lowercase().replace(' ', "-"));
    }
    // Scoped windows show the scope itself as the tile heading ("Fable"), so
    // the sub-line describes the window instead of repeating the model name.
    let limit_name = if scope_name.is_some() {
        duration.map(|duration| match duration {
            10_080.0 => "Weekly limit".to_owned(),
            1_440.0 => "Daily limit".to_owned(),
            _ => "Model limit".to_owned(),
        })
    } else {
        (kind == "weekly_all").then(|| "All models".to_owned())
    };

    // "critical" means nearly out, not out: only an explicitly exceeded
    // severity (or a full window) counts as reached, so a 92% window is not
    // mislabeled "Limit reached".
    let severity = limit.get("severity").and_then(Value::as_str);
    let reached = used >= 100.0
        || severity.is_some_and(|severity| {
            matches!(severity, "exceeded" | "reached" | "exhausted" | "blocked")
        });

    let mut snapshot = Map::new();
    snapshot.insert("limitId".into(), Value::from(id.clone()));
    if let Some(name) = scope_name {
        snapshot.insert("windowLabel".into(), Value::from(name));
    }
    if let Some(name) = limit_name {
        snapshot.insert("limitName".into(), Value::from(name));
    }
    if reached {
        snapshot.insert(
            "rateLimitReachedType".into(),
            Value::from(severity.unwrap_or("limit_reached")),
        );
    }
    let resets_at = parse_reset_timestamp(limit.get("resets_at")).or(if duration == Some(300.0) {
        session_fallback
    } else if duration == Some(10_080.0) {
        weekly_fallback
    } else {
        None
    });
    let mut window = window_snapshot(used, duration, resets_at);
    if let Some(name) = scope_name {
        // Model-scoped windows are marked so the tray can treat them as
        // optional, and labeled so the menu-bar picker and tooltip can name
        // which window the number belongs to.
        if let Value::Object(map) = &mut window {
            map.insert("excludeFromTray".into(), Value::Bool(true));
            map.insert("windowLabel".into(), Value::from(name));
        }
    }
    snapshot.insert(window_kind.into(), window);
    Some((id, Value::Object(snapshot)))
}

/// Opening the popover re-reads the saved usage, and asks Claude Code again
/// only when a check is due.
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
        let five = &limits["rateLimitsByLimitId"]["session"];
        assert_eq!(five["primary"]["usedPercent"], 0.0);
        assert!(five["primary"].get("resetsAt").is_none());
        let week = &limits["rateLimitsByLimitId"]["weekly-all"];
        assert_eq!(week["secondary"]["usedPercent"], 100.0);
        assert_eq!(week["secondary"]["windowDurationMins"], 10_080.0);
        assert_eq!(week["rateLimitReachedType"], "limit_reached");
        assert_eq!(week["limitName"], "All models");
    }

    /// The `get_usage` answer from Claude Code 2.1.321, trimmed.
    fn checked_usage() -> Value {
        json!({
            "five_hour": { "utilization": 17, "resets_at": "2026-11-30T23:20:00.163808+00:00" },
            "seven_day": { "utilization": 24, "resets_at": "2026-12-05T16:00:00.163839+00:00" },
            "seven_day_opus": null,
            "limits": [
                { "kind": "session", "group": "session", "percent": 17, "severity": "normal",
                  "resets_at": "2026-11-30T23:20:00.163808+00:00", "scope": null, "is_active": false },
                { "kind": "weekly_all", "group": "weekly", "percent": 24, "severity": "normal",
                  "resets_at": "2026-12-05T16:00:00.163839+00:00", "scope": null, "is_active": false },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 25, "severity": "normal",
                  "resets_at": "2026-12-05T16:00:00.164100+00:00",
                  "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
                  "is_active": true }
            ]
        })
    }

    fn reading(at: u64) -> ProbeReading {
        ProbeReading {
            at,
            usage: ClaudeUsage {
                rate_limits: checked_usage(),
                plan: Some("pro".into()),
                email: Some("a@b.c".into()),
            },
        }
    }

    const NOV_18: u64 = 1_795_000_000; // 2026-11-18, before every reset above

    #[test]
    fn a_usage_check_keeps_the_window_ids_the_tray_remembers() {
        let normalized = normalize_usage(&checked_usage());
        let by_id = normalized["rateLimitsByLimitId"].as_object().unwrap();
        assert_eq!(
            by_id.keys().collect::<Vec<_>>(),
            ["session", "weekly-all", "weekly-scoped-fable"]
        );
        assert_eq!(by_id["session"]["primary"]["usedPercent"], 17.0);
        assert_eq!(by_id["weekly-scoped-fable"]["windowLabel"], "Fable");
        assert_eq!(
            by_id["weekly-scoped-fable"]["secondary"]["excludeFromTray"],
            true
        );

        // The same ids come from the status line, so either source updates
        // the window the user picked for the menu bar.
        let live = normalize_statusline(
            &json!({ "five_hour": { "used_percentage": 20.0 }, "seven_day": { "used_percentage": 30.0 } }),
            NOV_18,
        );
        let live_ids: Vec<_> = live["rateLimitsByLimitId"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(live_ids, ["session", "weekly-all"]);
    }

    #[test]
    fn severity_marks_reached_limits_but_critical_is_not_reached() {
        let payload = json!({ "limits": [
            { "kind": "session", "group": "session", "percent": 100, "severity": "exceeded", "resets_at": null },
            { "kind": "weekly_scoped", "group": "weekly", "percent": 92, "severity": "critical",
              "resets_at": null, "scope": { "model": { "display_name": "Fable" } } }
        ] });
        let normalized = normalize_usage(&payload);
        assert_eq!(
            normalized.pointer("/rateLimitsByLimitId/session/rateLimitReachedType"),
            Some(&json!("exceeded"))
        );
        assert_eq!(
            normalized.pointer("/rateLimitsByLimitId/weekly-scoped-fable/rateLimitReachedType"),
            None
        );
    }

    #[test]
    fn a_null_window_reset_falls_back_to_the_legacy_timestamp() {
        let payload = json!({
            "five_hour": { "utilization": 8.0, "resets_at": "2026-08-16T07:59:59.515922+00:00" },
            "seven_day": { "utilization": 57.0, "resets_at": "2026-08-16T22:59:59.515938+00:00" },
            "limits": [
                { "kind": "session", "group": "session", "percent": 8, "resets_at": null },
                { "kind": "weekly_all", "group": "weekly", "percent": 57, "resets_at": null }
            ]
        });
        let normalized = normalize_usage(&payload);
        assert_eq!(
            normalized.pointer("/rateLimitsByLimitId/session/primary/resetsAt"),
            Some(&json!(1_786_867_199.0))
        );
        assert_eq!(
            normalized.pointer("/rateLimitsByLimitId/weekly-all/secondary/resetsAt"),
            Some(&json!(1_786_921_199.0))
        );
    }

    #[test]
    fn a_newer_status_line_report_overrides_only_its_own_windows() {
        let live = (
            NOV_18 + 60,
            json!({ "five_hour": { "used_percentage": 40.0 }, "seven_day": { "used_percentage": 30.0 } }),
        );
        let (limits, at) = combine(Some(&reading(NOV_18)), Some(&live), NOV_18 + 90).unwrap();
        assert_eq!(at, NOV_18 + 60);
        let by_id = limits["rateLimitsByLimitId"].as_object().unwrap();
        assert_eq!(by_id["session"]["primary"]["usedPercent"], 40.0);
        assert_eq!(by_id["weekly-all"]["secondary"]["usedPercent"], 30.0);
        assert_eq!(
            by_id["weekly-scoped-fable"]["secondary"]["usedPercent"],
            25.0
        );

        // An older status line report loses to a newer check.
        let stale = (NOV_18 - 60, live.1.clone());
        let (limits, at) = combine(Some(&reading(NOV_18)), Some(&stale), NOV_18 + 90).unwrap();
        assert_eq!(at, NOV_18);
        assert_eq!(
            limits["rateLimitsByLimitId"]["session"]["primary"]["usedPercent"],
            17.0
        );

        assert!(combine(None, None, NOV_18).is_none());
    }

    #[test]
    fn a_checked_window_past_its_reset_reads_as_unused() {
        let after_session_reset = 1_796_090_000; // 2026-12-01 01:53 UTC, past the 5-hour reset
        let (limits, _) = combine(Some(&reading(NOV_18)), None, after_session_reset).unwrap();
        let session = &limits["rateLimitsByLimitId"]["session"];
        assert_eq!(session["primary"]["usedPercent"], 0.0);
        assert!(session["primary"].get("resetsAt").is_none());
        assert_eq!(
            limits["rateLimitsByLimitId"]["weekly-all"]["secondary"]["usedPercent"],
            24.0
        );
    }

    #[test]
    fn usage_checks_keep_the_old_polling_pace() {
        let mut probe = ProbeState::default();
        // The first refresh checks.
        assert!(probe_due(&probe, NOV_18, false, None));
        probe.last_attempt = NOV_18;
        probe.last = Some(reading(NOV_18));
        assert!(!probe_due(&probe, NOV_18 + 60, false, None));
        assert!(probe_due(&probe, NOV_18 + PROBE_EVERY_SECS, false, None));
        // A click may check again sooner, but not on every click.
        assert!(!probe_due(&probe, NOV_18 + 10, true, None));
        assert!(probe_due(&probe, NOV_18 + PROBE_USER_MIN_SECS, true, None));
        // While the status line reports live, a recent check is enough.
        let live = Some(NOV_18 + PROBE_EVERY_SECS - 5);
        assert!(!probe_due(&probe, NOV_18 + PROBE_EVERY_SECS, false, live));
        // Failures back off, up to an hour.
        probe.failures = 10;
        assert!(!probe_due(&probe, NOV_18 + 30 * 60, false, None));
        assert!(probe_due(&probe, NOV_18 + PROBE_MAX_SECS, false, None));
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
