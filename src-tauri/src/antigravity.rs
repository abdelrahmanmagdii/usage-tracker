//! Google Antigravity usage provider.
//!
//! The desktop app, the IDE and the `agy` CLI share one account quota. Like
//! T3 Code, UsageBar only gets it from `agy` itself, two ways:
//!
//! - `agy usage --json` (Antigravity CLI 1.5.22 and later), Google's
//!   read-only quota command, which starts no conversation. UsageBar runs the
//!   user's own `agy` for it every few minutes while the user is at the
//!   computer, so the meter also follows use in the app and the IDE.
//! - Connect sets UsageBar as the `agy` status line command
//!   (`usagebar --antigravity-statusline <profile>`), so `agy` hands over its
//!   quota each time it redraws while it runs. A status line the user already
//!   had keeps drawing, run by UsageBar with the same JSON.
//!
//! UsageBar never reads or sends the Antigravity login, never talks to the
//! Antigravity app's private local server or reads its access tokens, and
//! never starts the app. A missing tool is not an error.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};
use tokio::sync::{Mutex, RwLock};

use crate::accounts::{self, ActiveSource, Source};
use crate::codex::process::ConnectionState;
use crate::provider::{
    finite_f64, now_unix_seconds, parse_reset_timestamp, rate_limits_map, window_snapshot,
    ProviderState,
};
use crate::registry::Provider;
use crate::statusline::{
    modified_millis, read_settings, read_snapshot, statusline_command, statusline_entry,
    write_settings,
};

/// First argument that turns UsageBar into the Antigravity CLI's status line.
pub const STATUSLINE_FLAG: &str = "--antigravity-statusline";
const TOOL: &str = "antigravity";
const FIVE_HOUR_MINS: f64 = 300.0;
const WEEKLY_MINS: f64 = 10_080.0;
/// `agy usage` pace: the background interval every polled meter shares (each
/// `agy` start unpacks its bundle). Failures back off up to an hour; while
/// the status line reports live, a check every hour is enough.
const PROBE_PACE: crate::official_cli::CheckPace = crate::official_cli::CheckPace {
    every: crate::registry::BACKGROUND_EVERY_SECS,
    max: 60 * 60,
    user_min: 30,
    while_live: 60 * 60,
};

#[derive(Clone)]
pub struct AntigravityManager {
    app: AppHandle,
    state: Arc<RwLock<ProviderState>>,
    refresh_lock: Arc<Mutex<()>>,
    /// Modification times of the saved status line quota and settings.json
    /// at the last check, so a new `agy` report refreshes the meter.
    stamp: Arc<Mutex<Option<String>>>,
    probe: Arc<Mutex<ProbeState>>,
}

/// The last quota the user's own `agy usage` reported, per profile.
#[derive(Default)]
struct ProbeState {
    profile: String,
    last_attempt: u64,
    failures: u32,
    /// When it was read, and its `{ "groups": [...] }`.
    last: Option<(u64, Value)>,
    last_error: Option<String>,
    /// Whether the `agy` at this path (and modification time) has `usage`,
    /// so `agy --version` runs once per install or update.
    has_usage: Option<(PathBuf, Option<SystemTime>, Option<bool>)>,
}

impl AntigravityManager {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(crate::demo::initial_antigravity())),
            refresh_lock: Arc::new(Mutex::new(())),
            stamp: Arc::new(Mutex::new(None)),
            probe: Arc::new(Mutex::new(ProbeState::default())),
        }
    }

    pub async fn snapshot(&self) -> ProviderState {
        self.state.read().await.clone()
    }

    /// Whether `agy` saved new quota (or its settings changed) since the last
    /// check. Only file metadata is read; the first call records a baseline.
    pub async fn statusline_changed(&self) -> bool {
        if crate::demo::enabled() {
            return false;
        }
        let active = accounts::active(&self.app, "antigravity");
        let stamp = [
            crate::statusline::snapshot_path(TOOL, &active.id),
            cli_dir(&active.source).map(|dir| dir.join("settings.json")),
        ]
        .map(|path| path.as_deref().and_then(modified_millis).unwrap_or(0))
        .map(|millis| millis.to_string())
        .join("|");
        let mut last = self.stamp.lock().await;
        let changed = last.as_ref().is_some_and(|previous| *previous != stamp);
        *last = Some(stamp);
        changed
    }

    pub async fn refresh(&self) -> Result<ProviderState, String> {
        self.refresh_inner(false, false).await
    }

    /// User-initiated refresh (Retry / Connect): also adds UsageBar to the
    /// Antigravity CLI's status line when it is not there yet.
    pub async fn refresh_from_user(&self) -> Result<ProviderState, String> {
        self.refresh_inner(true, true).await
    }

    /// Takes UsageBar back out of the Antigravity CLI's status line,
    /// restoring the user's own command if there was one.
    pub async fn disconnect(&self) -> Result<ProviderState, String> {
        {
            let _guard = self.refresh_lock.lock().await;
            let source = accounts::active(&self.app, "antigravity");
            if let Some(dir) = cli_dir(&source.source) {
                remove_statusline(&dir.join("settings.json"), &source.id)?;
            }
        }
        self.refresh().await
    }

    /// Asks `agy` at the user's pace without connecting the status line:
    /// opening the popover, the tray's Refresh, turning the meter on.
    pub async fn refresh_for_user(&self) -> Result<ProviderState, String> {
        self.refresh_inner(false, true).await
    }

    /// `connect` adds UsageBar to the status line; `user` checks at the
    /// user's pace (sooner, and even while they are away).
    async fn refresh_inner(&self, connect: bool, user: bool) -> Result<ProviderState, String> {
        if !crate::meter_core::shown(&self.app, Provider::Antigravity) {
            return Ok(self.snapshot().await);
        }

        let _guard = self.refresh_lock.lock().await;
        let source = accounts::active(&self.app, "antigravity");
        if source.source == Source::Unavailable {
            self.hide_missing(source.problem.clone()).await;
            return Ok(self.snapshot().await);
        }
        let missing = missing_message(&source);
        let dir = cli_dir(&source.source).filter(|dir| dir.is_dir());
        let settings = dir.as_ref().map(|dir| dir.join("settings.json"));
        let linked = settings
            .as_deref()
            .map(|settings| link_statusline(settings, &source.id, connect));
        let saved = crate::statusline::snapshot_path(TOOL, &source.id)
            .and_then(|path| read_snapshot(&path));
        let saved_at = saved
            .as_ref()
            .and_then(|saved| saved.get("savedAt"))
            .and_then(Value::as_u64);
        let now = now_unix_seconds();
        let checked = self.check_usage(&source, now, user, saved_at).await;
        let context = accounts::context_from(
            "antigravity",
            &source,
            saved
                .as_ref()
                .and_then(|saved| saved.get("stable"))
                .and_then(Value::as_str),
            saved
                .as_ref()
                .and_then(|saved| saved.get("masked"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
        let plan = saved
            .as_ref()
            .and_then(|saved| saved.get("plan"))
            .and_then(Value::as_str)
            .unwrap_or("Antigravity")
            .to_owned();
        let link_error = match &linked {
            Some(Err(error)) if connect => Some(format!(
                "UsageBar could not update {}: {error}",
                settings
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default()
            )),
            _ => None,
        };
        let live = saved.as_ref().map(|saved| {
            (
                saved_at.unwrap_or(now),
                statusline_groups(saved.get("quota").unwrap_or(&Value::Null), now as f64),
            )
        });

        let Some((payload, updated_at)) = combine(checked.as_ref(), live) else {
            // Why `agy usage` gave nothing, if it was asked, leads the message.
            let probe_error = self
                .probe
                .lock()
                .await
                .last_error
                .clone()
                .map(|error| format!("{error}. "))
                .unwrap_or_default();
            match linked {
                None => {
                    if self.snapshot().await.updated_at.is_none() {
                        self.hide_missing(Some(missing)).await;
                    }
                    return Ok(self.snapshot().await);
                }
                Some(Ok(true)) => {
                    if self.snapshot().await.updated_at.is_none() {
                        self.set_connection(
                            ConnectionState::NotAuthenticated,
                            Some(format!(
                                "{probe_error}Connected. Run agy and the meter fills in from its status line."
                            )),
                        )
                        .await;
                    }
                    return Ok(self.snapshot().await);
                }
                Some(Ok(false)) => {
                    if self.snapshot().await.updated_at.is_none() {
                        self.set_connection(
                            ConnectionState::Disconnected,
                            Some(format!(
                                "{probe_error}Click Connect to let the Antigravity CLI pass its quota to UsageBar through its status line in {}; any status line you already have keeps working. The meter then moves while agy runs.",
                                settings.as_deref().map(|path| path.display().to_string()).unwrap_or_default()
                            )),
                        )
                        .await;
                    }
                    return Ok(self.snapshot().await);
                }
                Some(Err(error)) => {
                    let message = format!(
                        "UsageBar could not update {}: {error}",
                        settings
                            .as_deref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_default()
                    );
                    if self.snapshot().await.updated_at.is_none() || connect {
                        self.set_connection(ConnectionState::Disconnected, Some(message.clone()))
                            .await;
                    }
                    return if connect {
                        Err(message)
                    } else {
                        Ok(self.snapshot().await)
                    };
                }
            }
        };
        let current = self.snapshot().await;
        // The reading already shown stays until either source reports again.
        if current.connection == ConnectionState::Connected
            && current
                .updated_at
                .is_some_and(|updated| updated >= updated_at)
        {
            return match link_error {
                Some(error) => Err(error),
                None => Ok(current),
            };
        }
        self.publish(&plan, payload, &source, &context, updated_at, now)
            .await?;
        match link_error {
            Some(error) => Err(error),
            None => Ok(self.snapshot().await),
        }
    }

    /// Runs the user's own `agy usage --json` when a check is due, and returns
    /// the newest reading this profile has.
    async fn check_usage(
        &self,
        source: &ActiveSource,
        now: u64,
        user: bool,
        statusline_at: Option<u64>,
    ) -> Option<(u64, Value)> {
        // `agy usage` reads only the sign-in in the home folder, so a pinned
        // CLI folder relies on its status line.
        if source.source != Source::Default {
            return None;
        }
        let mut probe = self.probe.lock().await;
        if probe.profile != source.id {
            *probe = ProbeState {
                profile: source.id.clone(),
                ..ProbeState::default()
            };
        }
        let due = crate::official_cli::check_due(
            &PROBE_PACE,
            probe.last_attempt,
            probe.failures,
            probe.last.as_ref().map(|(at, _)| *at),
            now,
            user,
            statusline_at,
        );
        // Nobody is looking: wait until they are back, or until they open the
        // popover or click Retry.
        if !due || (!user && crate::platform::user_away()) {
            return probe.last.clone();
        }
        probe.last_attempt = now;
        let result = match crate::official_cli::find("agy") {
            None => Err(missing_message(source)),
            Some(exe) => match agy_has_usage(&mut probe, &exe).await {
                Some(false) => Err(format!(
                    "Update the Antigravity CLI to {} or newer with `agy update` so UsageBar can read its quota, then click Retry",
                    crate::official_cli::AGY_USAGE_MIN_VERSION
                )),
                _ => match crate::statusline::app_data_dir() {
                    Some(work) => {
                        crate::official_cli::agy_usage(&exe, &work.join("agy-probe")).await
                    }
                    None => Err("UsageBar's data folder is unavailable".to_owned()),
                },
            },
        };
        match result {
            Ok(groups) => {
                probe.failures = 0;
                probe.last_error = None;
                probe.last = Some((now, groups));
            }
            Err(error) => {
                probe.failures = probe.failures.saturating_add(1);
                probe.last_error = Some(error);
            }
        }
        probe.last.clone()
    }

    async fn publish(
        &self,
        plan: &str,
        payload: Value,
        source: &ActiveSource,
        context: &accounts::AccountContext,
        updated_at: u64,
        now: u64,
    ) -> Result<(), String> {
        let Some(mut normalized) = normalize_usage(&payload) else {
            let message = "Antigravity did not report any quota windows".to_owned();
            self.set_connection(ConnectionState::Error, Some(message.clone()))
                .await;
            return Err(message);
        };
        crate::provider::clear_passed_resets(&mut normalized.rate_limits, now);

        {
            let mut state = self.state.write().await;
            state.connection = ConnectionState::Connected;
            state.diagnostic = None;
            state.account = Some(context.apply(json!({
                "type": "oauth",
                "planType": plan,
            })));
            state.rate_limits = Some(normalized.rate_limits.clone());
            state.updated_at = Some(updated_at);
        }
        if let Some(alerts) = self.app.try_state::<crate::alerts::UsageAlerts>() {
            alerts
                .observe_for(
                    &self.app,
                    "Antigravity",
                    source,
                    context,
                    &normalized.rate_limits,
                )
                .await;
        }
        self.emit_state().await;
        Ok(())
    }

    /// Drop the meter. No running Antigravity session and no usable token.
    async fn hide_missing(&self, diagnostic: Option<String>) {
        {
            let mut state = self.state.write().await;
            crate::provider::conceal_provider(&mut state, diagnostic);
        }
        self.emit_state().await;
    }

    async fn set_connection(&self, connection: ConnectionState, diagnostic: Option<String>) {
        {
            let mut state = self.state.write().await;
            if connection == ConnectionState::CliNotFound {
                crate::provider::conceal_provider(&mut state, diagnostic);
            } else {
                state.connection = connection;
                state.diagnostic = diagnostic;
            }
        }
        self.emit_state().await;
    }

    async fn emit_state(&self) {
        let state = self.snapshot().await;
        crate::meter_core::publish(&self.app, Provider::Antigravity, &state).await;
    }
}

fn missing_message(source: &ActiveSource) -> String {
    match source.source {
        Source::Default => format!(
            "Antigravity quota comes from the agy CLI. Install agy {} or newer and sign in with Google, then click Retry.",
            crate::official_cli::AGY_USAGE_MIN_VERSION
        ),
        _ => format!(
            "No Antigravity CLI folder was found for “{}”.",
            source.label
        ),
    }
}

/// Whether the `agy` at `exe` has the `usage` command. `agy --version` runs
/// once per install or update; `None` when the version cannot be read.
async fn agy_has_usage(probe: &mut ProbeState, exe: &Path) -> Option<bool> {
    let modified = std::fs::metadata(exe).and_then(|meta| meta.modified()).ok();
    if let Some((path, at, known)) = &probe.has_usage {
        if path == exe && *at == modified {
            return *known;
        }
    }
    let known = crate::official_cli::agy_has_usage(exe).await;
    probe.has_usage = Some((exe.to_path_buf(), modified, known));
    known
}

/// The quota groups from the newest of both sources, and when that was read.
/// A check carries every window; a newer status line report goes first, so
/// the windows it carries replace the checked ones.
fn combine(checked: Option<&(u64, Value)>, live: Option<(u64, Value)>) -> Option<(Value, u64)> {
    let groups = |value: &Value| extract_groups(value).cloned().unwrap_or_default();
    match (checked, live) {
        (Some((checked_at, checked)), Some((live_at, live))) => {
            let (first, second) = if live_at > *checked_at {
                (groups(&live), groups(checked))
            } else {
                (groups(checked), groups(&live))
            };
            Some((
                json!({ "groups": first.into_iter().chain(second).collect::<Vec<_>>() }),
                live_at.max(*checked_at),
            ))
        }
        (Some((at, checked)), None) => Some((checked.clone(), *at)),
        (None, Some((at, live))) => Some((live, at)),
        (None, None) => None,
    }
}

/// The Antigravity CLI folder (holding its `settings.json`) for a selection.
fn cli_dir(source: &Source) -> Option<PathBuf> {
    match source {
        Source::Directory(root) => Some(root.clone()),
        Source::Default => Some(
            crate::platform::home_dir()?
                .join(".gemini")
                .join("antigravity-cli"),
        ),
        _ => None,
    }
}

/// `<exe> --antigravity-statusline <profile>`. `agy` splits the command on
/// spaces without honoring quotes on Windows, so the program path must not
/// contain any; Windows gets the short (8.3) form of a path that does.
fn our_command(exe: &Path, profile: &str) -> Result<String, String> {
    let path = crate::statusline::command_path(exe);
    if path.contains(' ') {
        return Err(format!(
            "the Antigravity CLI cannot run a program whose path has spaces ({path})"
        ));
    }
    Ok(format!("{path} {STATUSLINE_FLAG} {profile}"))
}

fn is_ours(command: &str) -> bool {
    command.contains(&format!(" {STATUSLINE_FLAG} "))
}

/// Where the user's own status line command waits while UsageBar runs it.
fn previous_path(profile: &str) -> Option<PathBuf> {
    crate::statusline::valid_profile(profile).then_some(())?;
    Some(crate::statusline::data_dir(TOOL)?.join(format!("{profile}.previous.json")))
}

fn previous_command(profile: &str) -> Option<String> {
    read_snapshot(&previous_path(profile)?)?
        .get("command")?
        .as_str()
        .filter(|command| !command.trim().is_empty())
        .map(str::to_owned)
}

/// Whether UsageBar is the Antigravity CLI's status line after this call. An
/// entry of ours that points at an old program path is repaired; `install`
/// also adds one, keeping a status line the user had to run after ours.
/// Keeps UsageBar's `agy` status line entry pointing at this program
/// (`install` also adds one). Returns whether UsageBar is the status line.
fn link_statusline(settings: &Path, profile: &str, install: bool) -> Result<bool, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("UsageBar could not locate its own program: {error}"))?;
    if let Some(problem) = crate::statusline::install_location_problem(&exe) {
        // Never write a path that is about to disappear.
        let current = read_settings(settings)?;
        return match statusline_command(&current) {
            Some(command) if is_ours(command) => Ok(true),
            _ if install => Err(problem),
            _ => Ok(false),
        };
    }
    let ours = our_command(&exe, profile)?;
    sync_statusline(settings, &ours, profile, install).map_err(|error| {
        format!(
            "{error}. To connect by hand, add \"statusLine\": {{\"type\": \"command\", \"command\": {}, \"enabled\": true}} to that file",
            Value::from(ours)
        )
    })
}

fn sync_statusline(path: &Path, ours: &str, profile: &str, install: bool) -> Result<bool, String> {
    let mut settings = read_settings(path)?;
    let current = statusline_command(&settings).map(str::to_owned);
    match current.as_deref() {
        Some(command) if command == ours => return Ok(true),
        Some(command)
            if !install && crate::statusline::other_copy_alive(command, ours, STATUSLINE_FLAG) =>
        {
            return Ok(true)
        }
        Some(command) if is_ours(command) => {}
        _ if !install => return Ok(false),
        Some(command) if !command.trim().is_empty() => {
            let path = previous_path(profile).ok_or("UsageBar's data folder is unavailable")?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            crate::statusline::write_atomically(
                &path,
                json!({ "command": command }).to_string().as_bytes(),
            )
            .map_err(|error| error.to_string())?;
        }
        _ => {}
    }
    let line = statusline_entry(&mut settings)?;
    line["type"] = json!("command");
    line["command"] = json!(ours);
    if install {
        line["enabled"] = json!(true);
    }
    write_settings(path, &settings)?;
    Ok(true)
}

/// Restores the status line UsageBar replaced, or removes the one it added.
fn remove_statusline(path: &Path, profile: &str) -> Result<(), String> {
    let mut settings = read_settings(path)?;
    if !statusline_command(&settings).is_some_and(is_ours) {
        return Ok(());
    }
    match previous_command(profile) {
        Some(previous) => settings["statusLine"]["command"] = json!(previous),
        None => {
            if let Some(root) = settings.as_object_mut() {
                root.remove("statusLine");
            }
        }
    }
    write_settings(path, &settings)?;
    if let Some(path) = previous_path(profile) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// Entry point when the Antigravity CLI runs UsageBar as its status line.
/// Saves only the quota, plan and a hashed account id (never the email), then
/// draws the user's own status line if UsageBar replaced one.
pub fn statusline_main(args: &[String]) -> i32 {
    use std::io::Write;
    let input = crate::statusline::read_stdin();
    let parsed: Option<Value> = serde_json::from_slice(&input).ok();
    let profile = args
        .first()
        .map(String::as_str)
        .filter(|profile| crate::statusline::valid_profile(profile));
    if let (Some(profile), Some(value)) = (profile, &parsed) {
        let quota = value.get("quota").filter(|quota| quota.is_object());
        let path = crate::statusline::snapshot_path(TOOL, profile);
        if let (Some(path), Some(quota)) = (path, quota) {
            let _ = crate::statusline::save_snapshot(
                &path,
                quota,
                snapshot_extra(value),
                now_unix_seconds(),
            );
        }
    }
    if let Some(previous) = profile.and_then(previous_command) {
        return run_previous(&previous, &input);
    }
    let mut out = std::io::stdout();
    if let Some(value) = &parsed {
        let _ = writeln!(out, "{}", status_text(value));
    }
    let _ = out.flush();
    0
}

fn snapshot_extra(value: &Value) -> Map<String, Value> {
    let mut extra = Map::new();
    if let Some(plan) = value.get("plan_tier").and_then(Value::as_str) {
        extra.insert("plan".into(), json!(plan));
    }
    if let Some(email) = value.get("email").and_then(Value::as_str) {
        extra.insert(
            "stable".into(),
            json!(accounts::credential_stable(
                &email.trim().to_ascii_lowercase()
            )),
        );
        if let Some(masked) = accounts::mask_email(email) {
            extra.insert("masked".into(), json!(masked));
        }
    }
    extra
}

/// Runs the user's own status line with the same JSON. Its output goes
/// straight to `agy`, and its exit code is ours.
fn run_previous(command: &str, input: &[u8]) -> i32 {
    use std::io::Write;
    use std::process::{Command, Stdio};
    #[cfg(target_os = "windows")]
    let mut child = {
        use std::os::windows::process::CommandExt;
        let mut child = Command::new("cmd");
        child.arg("/C").raw_arg(command).creation_flags(0x0800_0000);
        child
    };
    #[cfg(not(target_os = "windows"))]
    let mut child = {
        let mut child = Command::new("sh");
        child.arg("-c").arg(command);
        child
    };
    let Ok(mut child) = child.stdin(Stdio::piped()).spawn() else {
        return 1;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child
        .wait()
        .ok()
        .and_then(|status| status.code())
        .unwrap_or(1)
}

/// The status line shown when the user had none of their own.
fn status_text(value: &Value) -> String {
    let mut parts: Vec<String> = value
        .pointer("/model/display_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .into_iter()
        .collect();
    for (key, label) in [("gemini-5h", "5h"), ("gemini-weekly", "week")] {
        if let Some(remaining) = value
            .pointer(&format!("/quota/{key}/remaining_fraction"))
            .and_then(Value::as_f64)
        {
            parts.push(format!("{label} {:.0}%", (1.0 - remaining) * 100.0));
        }
    }
    parts.join(" · ")
}

/// Turns the saved status line quota (`{"gemini-5h": {remaining_fraction,
/// reset_time}, ...}`) into the quota-summary shape `normalize_usage` reads,
/// so both sources produce the same windows. A window whose reset time has
/// passed reads as unused.
fn statusline_groups(quota: &Value, now: f64) -> Value {
    let groups: Vec<Value> = quota
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, bucket)| bucket.is_object())
        .map(|(key, bucket)| {
            let mut bucket = if bucket_reset(bucket).is_some_and(|reset| reset <= now) {
                json!({ "remaining_fraction": 1.0 })
            } else {
                bucket.clone()
            };
            bucket["bucketId"] = json!(key);
            json!({ "displayName": key, "buckets": [bucket] })
        })
        .collect();
    json!({ "groups": groups })
}

struct NormalizedUsage {
    rate_limits: Value,
}

fn normalize_usage(raw: &Value) -> Option<NormalizedUsage> {
    let groups = extract_groups(raw)?;
    let mut entries = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for group in groups {
        let group_meta = classify_group(group);
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            if bucket_disabled(bucket) {
                continue;
            }
            let Some(period) = bucket_period(bucket) else {
                continue;
            };
            let Some(remaining) =
                remaining_fraction(bucket).or_else(|| spent_bucket(bucket).then_some(0.0))
            else {
                continue;
            };
            let (id, limit_name, window_label, duration, kind) = slot_for(&group_meta, period);
            if !seen.insert(id.clone()) {
                continue;
            }
            let used = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
            let resets_at = bucket_reset(bucket);
            entries.push(limit_entry(
                &id,
                &window_label,
                &limit_name,
                kind,
                used,
                duration,
                resets_at,
            ));
        }
    }
    if entries.is_empty() {
        return None;
    }
    Some(NormalizedUsage {
        rate_limits: rate_limits_map(entries),
    })
}

fn extract_groups(raw: &Value) -> Option<&Vec<Value>> {
    raw.get("groups")
        .and_then(Value::as_array)
        .or_else(|| {
            raw.get("response")
                .and_then(|value| value.get("groups"))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            raw.get("summary")
                .and_then(|value| value.get("groups"))
                .and_then(Value::as_array)
        })
}

struct GroupMeta {
    id: String,
    name: String,
}

fn classify_group(group: &Value) -> GroupMeta {
    let bucket_hint = group
        .get("buckets")
        .and_then(Value::as_array)
        .and_then(|buckets| buckets.first())
        .and_then(|bucket| {
            bucket
                .get("bucketId")
                .or_else(|| bucket.get("id"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default();
    let display = group
        .get("displayName")
        .or_else(|| group.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let haystack = format!("{bucket_hint} {display}").to_ascii_lowercase();
    if haystack.contains("argon") {
        return GroupMeta {
            id: "argon".into(),
            name: "Gemini 4 Argon".into(),
        };
    }
    if haystack.contains("gemini") {
        return GroupMeta {
            id: "gemini".into(),
            name: "Gemini".into(),
        };
    }
    if haystack.contains("claude") || haystack.contains("gpt") || haystack.contains("3p") {
        return GroupMeta {
            id: "3p".into(),
            name: "Claude and GPT".into(),
        };
    }
    let slug = display
        .split_whitespace()
        .next()
        .unwrap_or("models")
        .to_ascii_lowercase();
    GroupMeta {
        id: slug,
        name: if display.is_empty() {
            "Antigravity".into()
        } else {
            display.to_owned()
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    FiveHour,
    Weekly,
}

fn bucket_period(bucket: &Value) -> Option<Period> {
    let haystack = [
        bucket.get("bucketId").and_then(Value::as_str),
        bucket.get("id").and_then(Value::as_str),
        bucket.get("displayName").and_then(Value::as_str),
        bucket.get("name").and_then(Value::as_str),
        bucket.get("window").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();
    if haystack.contains("week") || haystack.contains("7d") {
        return Some(Period::Weekly);
    }
    if haystack.contains("5h")
        || haystack.contains("5-hour")
        || haystack.contains("five hour")
        || haystack.contains("session")
        || haystack.contains("hour")
    {
        return Some(Period::FiveHour);
    }
    None
}

fn bucket_disabled(bucket: &Value) -> bool {
    match bucket.get("disabled") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            matches!(text.trim().to_ascii_lowercase().as_str(), "true" | "1")
        }
        _ => false,
    }
}

fn remaining_fraction(bucket: &Value) -> Option<f64> {
    for key in ["remainingFraction", "remaining_fraction"] {
        if let Some(value) = finite_f64(bucket.get(key)).filter(valid_fraction) {
            return Some(value);
        }
    }
    let remaining = bucket.get("remaining")?;
    if let Some(value) = finite_f64(remaining.get("remainingFraction"))
        .or_else(|| finite_f64(remaining.get("remaining_fraction")))
        .filter(valid_fraction)
    {
        return Some(value);
    }
    if remaining.get("case").and_then(Value::as_str) == Some("remainingFraction") {
        return finite_f64(remaining.get("value")).filter(valid_fraction);
    }
    None
}

/// Google's JSON mapping leaves out fields equal to zero, so a spent bucket
/// can arrive with its reset time and no remaining fraction at all. A bucket
/// that resets is a real quota; skipping it hid the window at 100%.
fn spent_bucket(bucket: &Value) -> bool {
    ["remainingFraction", "remaining_fraction", "remaining"]
        .iter()
        .all(|key| bucket.get(*key).is_none())
        && bucket_reset(bucket).is_some()
}

fn bucket_reset(bucket: &Value) -> Option<f64> {
    parse_reset_timestamp(
        bucket
            .get("resetTime")
            .or_else(|| bucket.get("reset_time"))
            .or_else(|| bucket.get("resetAt"))
            .or_else(|| bucket.get("reset_at")),
    )
}

fn valid_fraction(value: &f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(value)
}

fn slot_for(group: &GroupMeta, period: Period) -> (String, String, String, f64, &'static str) {
    match period {
        Period::FiveHour => (
            format!("{}-5h", group.id),
            group.name.clone(),
            format!("{} 5-hour", group.name),
            FIVE_HOUR_MINS,
            "primary",
        ),
        Period::Weekly => (
            format!("{}-weekly", group.id),
            group.name.clone(),
            format!("{} weekly", group.name),
            WEEKLY_MINS,
            "secondary",
        ),
    }
}

fn limit_entry(
    id: &str,
    window_label: &str,
    limit_name: &str,
    kind: &str,
    used: f64,
    duration: f64,
    resets_at: Option<f64>,
) -> (String, Value) {
    let mut snapshot = Map::new();
    snapshot.insert("limitId".into(), Value::from(id));
    snapshot.insert("windowLabel".into(), Value::from(window_label));
    snapshot.insert("limitName".into(), Value::from(limit_name));
    if used >= 100.0 {
        snapshot.insert("rateLimitReachedType".into(), Value::from("limit_reached"));
    }
    snapshot.insert(
        kind.into(),
        window_snapshot(used, Some(duration), resets_at),
    );
    (id.to_owned(), Value::Object(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_gemini_and_third_party_windows() {
        let payload = json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "buckets": [
                        {
                            "bucketId": "gemini-weekly",
                            "window": "weekly",
                            "resetTime": "2026-08-29T12:08:59Z",
                            "remainingFraction": 0.583
                        },
                        {
                            "bucketId": "gemini-5h",
                            "window": "5h",
                            "resetTime": "2026-08-27T15:45:28Z",
                            "remainingFraction": 0.853
                        }
                    ]
                },
                {
                    "displayName": "Claude and GPT models",
                    "buckets": [
                        {
                            "bucketId": "3p-weekly",
                            "displayName": "Weekly Limit Remaining",
                            "remainingFraction": 0.886
                        },
                        {
                            "bucketId": "3p-5h",
                            "window": "5h",
                            "remainingFraction": 1.0
                        }
                    ]
                },
                {
                    "displayName": "Gemini 4 Argon",
                    "buckets": [
                        {
                            "bucketId": "gemini-argon-wtu-weekly",
                            "displayName": "Gemini 4 Argon Weekly Limit",
                            "window": "weekly",
                            "remainingFraction": 0.9
                        }
                    ]
                }
            ]
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let by_id = normalized
            .rate_limits
            .get("rateLimitsByLimitId")
            .and_then(Value::as_object)
            .expect("map");
        assert_eq!(by_id.len(), 5);
        let gemini_5h = by_id["gemini-5h"]
            .pointer("/primary/usedPercent")
            .and_then(Value::as_f64)
            .expect("gemini 5h");
        assert!((gemini_5h - 14.7).abs() < 0.05);
        assert_eq!(
            by_id["gemini-5h"].pointer("/primary/windowDurationMins"),
            Some(&json!(300.0))
        );
        let gemini_weekly = by_id["gemini-weekly"]
            .pointer("/secondary/usedPercent")
            .and_then(Value::as_f64)
            .expect("gemini weekly");
        assert!((gemini_weekly - 41.7).abs() < 0.05);
        assert_eq!(
            by_id["gemini-weekly"].get("windowLabel"),
            Some(&json!("Gemini weekly"))
        );
        assert_eq!(
            by_id["3p-5h"].pointer("/primary/usedPercent"),
            Some(&json!(0.0))
        );
        assert_eq!(
            by_id["3p-weekly"].get("limitName"),
            Some(&json!("Claude and GPT"))
        );
        let argon_weekly = by_id["argon-weekly"]
            .pointer("/secondary/usedPercent")
            .and_then(Value::as_f64)
            .expect("argon weekly");
        assert!((argon_weekly - 10.0).abs() < 0.05);
        assert_eq!(
            by_id["argon-weekly"].get("limitName"),
            Some(&json!("Gemini 4 Argon"))
        );
        let windows = crate::tray::collect_windows(Some(&normalized.rate_limits));
        let labels: Vec<&str> = windows.iter().map(|window| window.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Claude and GPT 5-hour",
                "Gemini 5-hour",
                "Claude and GPT weekly",
                "Gemini 4 Argon weekly",
                "Gemini weekly"
            ]
        );
    }

    #[test]
    fn reads_nested_groups_and_remaining_shapes() {
        let payload = json!({
            "response": {
                "groups": [
                    {
                        "name": "Gemini",
                        "buckets": [
                            {
                                "id": "gemini-5h",
                                "remaining": { "case": "remainingFraction", "value": 0.4 },
                                "reset_time": "2026-08-27T15:45:28Z"
                            },
                            {
                                "bucketId": "weekly-pool",
                                "window": "7d",
                                "remaining": { "remaining_fraction": 0.25 }
                            }
                        ]
                    }
                ]
            }
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let by_id = normalized
            .rate_limits
            .get("rateLimitsByLimitId")
            .and_then(Value::as_object)
            .expect("map");
        assert_eq!(
            by_id["gemini-5h"].pointer("/primary/usedPercent"),
            Some(&json!(60.0))
        );
        assert_eq!(
            by_id["gemini-weekly"].pointer("/secondary/usedPercent"),
            Some(&json!(75.0))
        );
    }

    #[test]
    fn skips_disabled_buckets_and_rejects_empty_payloads() {
        let payload = json!({
            "summary": {
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {
                                "bucketId": "gemini-5h",
                                "window": "5h",
                                "disabled": true,
                                "remainingFraction": 0.1
                            }
                        ]
                    }
                ]
            }
        });
        assert!(normalize_usage(&payload).is_none());
        assert!(normalize_usage(&json!({})).is_none());
        assert!(normalize_usage(&json!({ "groups": [] })).is_none());
    }

    #[test]
    fn marks_a_fully_spent_window() {
        let payload = json!({
            "groups": [{
                "displayName": "Gemini Models",
                "buckets": [{
                    "bucketId": "gemini-weekly",
                    "window": "weekly",
                    "remainingFraction": 0.0
                }]
            }]
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let weekly = &normalized.rate_limits["rateLimitsByLimitId"]["gemini-weekly"];
        assert_eq!(
            weekly.pointer("/secondary/usedPercent"),
            Some(&json!(100.0))
        );
        assert_eq!(
            weekly.get("rateLimitReachedType"),
            Some(&json!("limit_reached"))
        );
    }

    #[test]
    fn a_spent_bucket_without_a_fraction_is_full() {
        let payload = json!({
            "groups": [{
                "displayName": "Gemini Models",
                "buckets": [
                    { "bucketId": "gemini-weekly", "window": "weekly", "resetTime": "2026-08-29T12:08:59Z" },
                    { "bucketId": "gemini-5h", "window": "5h" }
                ]
            }]
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let by_id = normalized.rate_limits["rateLimitsByLimitId"]
            .as_object()
            .expect("map");
        assert_eq!(by_id.len(), 1);
        assert_eq!(
            by_id["gemini-weekly"].pointer("/secondary/usedPercent"),
            Some(&json!(100.0))
        );
        assert_eq!(
            by_id["gemini-weekly"].get("rateLimitReachedType"),
            Some(&json!("limit_reached"))
        );
    }

    #[test]
    fn status_line_quota_maps_to_the_same_windows_as_the_app() {
        let quota = json!({
            "gemini-5h": { "remaining_fraction": 0.75, "reset_time": "2099-01-01T00:00:00Z", "reset_in_seconds": 10 },
            "gemini-weekly": { "remaining_fraction": 0.2, "reset_time": "2099-01-02T00:00:00Z" },
            "3p-5h": { "remaining_fraction": 0.0, "reset_time": "2000-01-01T00:00:00Z" },
            "3p-weekly": "garbage"
        });
        let limits = normalize_usage(&statusline_groups(&quota, 1_800_000_000.0))
            .unwrap()
            .rate_limits;
        let by_id = &limits["rateLimitsByLimitId"];
        assert_eq!(by_id["gemini-5h"]["primary"]["usedPercent"], 25.0);
        assert_eq!(by_id["gemini-weekly"]["secondary"]["usedPercent"], 80.0);
        assert_eq!(by_id["gemini-weekly"]["limitName"], "Gemini");
        // A reset window reads as unused, and garbage is skipped.
        assert_eq!(by_id["3p-5h"]["primary"]["usedPercent"], 0.0);
        assert!(by_id["3p-5h"]["primary"].get("resetsAt").is_none());
        assert!(by_id.get("3p-weekly").is_none());
    }

    #[test]
    fn the_status_line_keeps_quota_and_a_hashed_account_only() {
        let value = json!({ "plan_tier": "Google AI Pro", "email": "Dana@Example.com" });
        let extra = snapshot_extra(&value);
        assert_eq!(extra["plan"], "Google AI Pro");
        assert_eq!(extra["masked"], "D***@Example.com");
        assert!(!extra["stable"].as_str().unwrap().contains("example"));
        assert_eq!(
            status_text(&json!({
                "model": { "display_name": "Gemini 3" },
                "quota": { "gemini-5h": { "remaining_fraction": 0.75 } }
            })),
            "Gemini 3 · 5h 25%"
        );
    }

    #[test]
    fn the_command_never_needs_quotes() {
        assert_eq!(
            our_command(Path::new("/opt/usagebar"), "default").unwrap(),
            "/opt/usagebar --antigravity-statusline default"
        );
        #[cfg(not(target_os = "windows"))]
        assert!(our_command(Path::new("/a b/usagebar"), "default").is_err());
    }

    #[test]
    fn connecting_keeps_the_users_status_line_and_disconnecting_restores_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        // A profile id no real install uses, so the sidecar never collides.
        let profile = format!("test-{}", std::process::id());
        let ours = format!("/opt/usagebar --antigravity-statusline {profile}");
        let original = r#"{"theme":"dark","statusLine":{"type":"command","command":"node ~/line.js","enabled":false}}"#;
        std::fs::write(&path, original).unwrap();

        assert!(!sync_statusline(&path, &ours, &profile, false).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        assert!(sync_statusline(&path, &ours, &profile, true).unwrap());
        let settings = read_settings(&path).unwrap();
        assert_eq!(statusline_command(&settings), Some(ours.as_str()));
        assert_eq!(settings["statusLine"]["enabled"], true);
        assert_eq!(settings["theme"], "dark");
        assert_eq!(
            previous_command(&profile).as_deref(),
            Some("node ~/line.js")
        );

        // A moved app is repaired without forgetting the user's command.
        let moved = format!("/new/usagebar --antigravity-statusline {profile}");
        assert!(sync_statusline(&path, &moved, &profile, false).unwrap());
        assert_eq!(
            statusline_command(&read_settings(&path).unwrap()),
            Some(moved.as_str())
        );
        assert_eq!(
            previous_command(&profile).as_deref(),
            Some("node ~/line.js")
        );

        remove_statusline(&path, &profile).unwrap();
        let settings = read_settings(&path).unwrap();
        assert_eq!(statusline_command(&settings), Some("node ~/line.js"));
        assert!(previous_command(&profile).is_none());

        // Without a status line of their own, disconnecting removes ours.
        std::fs::write(&path, "{}").unwrap();
        assert!(sync_statusline(&path, &ours, &profile, true).unwrap());
        remove_statusline(&path, &profile).unwrap();
        assert_eq!(read_settings(&path).unwrap(), json!({}));
    }

    #[test]
    fn the_cli_folder_follows_the_selection() {
        let root = PathBuf::from("profiles").join("agy");
        assert_eq!(cli_dir(&Source::Directory(root.clone())), Some(root));
        assert_eq!(cli_dir(&Source::Unavailable), None);
    }

    /// What `agy usage --json` reported, as `check_usage` keeps it.
    fn checked_groups() -> Value {
        crate::official_cli::tests::agy_usage_output()["command"]["data"].clone()
    }

    #[test]
    fn agy_usage_output_gives_every_window() {
        let normalized = normalize_usage(&checked_groups()).expect("windows");
        let by_id = normalized.rate_limits["rateLimitsByLimitId"]
            .as_object()
            .expect("map");
        assert_eq!(by_id.len(), 3);
        let weekly = by_id["gemini-weekly"]
            .pointer("/secondary/usedPercent")
            .and_then(Value::as_f64)
            .unwrap();
        assert!((weekly - 56.7).abs() < 0.05);
        assert_eq!(
            by_id["gemini-5h"].get("rateLimitReachedType"),
            Some(&json!("limit_reached"))
        );
        // An untouched bucket reports a 1970 reset: unused, with no countdown.
        assert_eq!(
            by_id["3p-5h"].pointer("/primary/usedPercent"),
            Some(&json!(0.0))
        );
        assert_eq!(by_id["3p-5h"].pointer("/primary/resetsAt"), None);
    }

    #[test]
    fn a_newer_status_line_report_replaces_only_its_own_windows() {
        let checked = (100, checked_groups());
        let quota = json!({ "gemini-5h": { "remaining_fraction": 0.25, "reset_time": "2099-01-01T00:00:00Z" } });
        let live = (200, statusline_groups(&quota, 150.0));
        let (payload, at) = combine(Some(&checked), Some(live.clone())).unwrap();
        assert_eq!(at, 200);
        let limits = normalize_usage(&payload).unwrap().rate_limits;
        let by_id = limits["rateLimitsByLimitId"].as_object().unwrap();
        assert_eq!(by_id.len(), 3);
        assert_eq!(
            by_id["gemini-5h"].pointer("/primary/usedPercent"),
            Some(&json!(75.0))
        );

        // An older status line report does not undo a newer check.
        let (payload, at) = combine(Some(&(300, checked_groups())), Some(live)).unwrap();
        assert_eq!(at, 300);
        let limits = normalize_usage(&payload).unwrap().rate_limits;
        assert_eq!(
            limits.pointer("/rateLimitsByLimitId/gemini-5h/primary/usedPercent"),
            Some(&json!(100.0))
        );
        assert!(combine(None, None).is_none());
    }

    #[test]
    fn a_checked_window_past_its_reset_reads_as_unused() {
        let mut limits = normalize_usage(&checked_groups()).unwrap().rate_limits;
        // 2026-12-03: the 5-hour window reset the day before.
        crate::provider::clear_passed_resets(&mut limits, 1_796_300_000);
        let by_id = limits["rateLimitsByLimitId"].as_object().unwrap();
        assert_eq!(
            by_id["gemini-5h"].pointer("/primary/usedPercent"),
            Some(&json!(0.0))
        );
        assert_eq!(by_id["gemini-5h"].get("rateLimitReachedType"), None);
        assert!(by_id["gemini-weekly"].pointer("/secondary/usedPercent") != Some(&json!(0.0)));
    }
}
