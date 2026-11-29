//! Google Antigravity usage provider.
//!
//! The desktop app, the IDE, and the `agy` CLI share one account quota, and
//! each serves it on a local language-server port while it is running. UsageBar
//! asks that port first, so a sign-in done in the Antigravity app is enough.
//!
//! When nothing is running, the Antigravity CLI's own status line feeds the
//! meter: `agy` hands its quota to the status line command, and Connect sets
//! that command to UsageBar (`usagebar --antigravity-statusline <profile>`),
//! which saves the quota to a local file. A status line the user already had
//! keeps drawing, run by UsageBar with the same JSON.
//!
//! UsageBar never reads or sends the Antigravity login, and never starts
//! Antigravity itself. A missing tool is not an error.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{Mutex, RwLock};

use crate::accounts::{self, ActiveSource, Source};
use crate::codex::process::ConnectionState;
use crate::provider::{
    finite_f64, now_unix_seconds, parse_reset_timestamp, rate_limits_map, window_snapshot,
    ProviderState,
};
use crate::statusline::{
    modified_millis, read_settings, read_snapshot, statusline_command, statusline_entry,
    write_settings,
};
use crate::tray;

/// First argument that turns UsageBar into the Antigravity CLI's status line.
pub const STATUSLINE_FLAG: &str = "--antigravity-statusline";
const TOOL: &str = "antigravity";
const LOCAL_STATUS_RPC: &str = "exa.language_server_pb.LanguageServerService/GetUserStatus";
const LOCAL_QUOTA_RPC: &str =
    "exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";
const FIVE_HOUR_MINS: f64 = 300.0;
const WEEKLY_MINS: f64 = 10_080.0;
/// `lsof` and PowerShell normally answer in well under a second, but `lsof`
/// can hang on an unreachable network mount. A poll must never wait on it.
const LISTENER_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone)]
pub struct AntigravityManager {
    app: AppHandle,
    state: Arc<RwLock<ProviderState>>,
    refresh_lock: Arc<Mutex<()>>,
    last_local_endpoint: Arc<Mutex<Option<LocalEndpoint>>>,
    /// Modification times of the saved status line quota and settings.json
    /// at the last check, so a new `agy` report refreshes the meter.
    stamp: Arc<Mutex<Option<String>>>,
}

impl AntigravityManager {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(crate::demo::initial_antigravity())),
            refresh_lock: Arc::new(Mutex::new(())),
            last_local_endpoint: Arc::new(Mutex::new(None)),
            stamp: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn snapshot(&self) -> ProviderState {
        self.state.read().await.clone()
    }

    pub async fn should_poll_local_launch(&self) -> bool {
        if crate::demo::enabled() {
            return false;
        }
        if !self
            .app
            .state::<crate::prefs::PrefsStore>()
            .get()
            .is_visible(crate::prefs::PROVIDER_ANTIGRAVITY)
        {
            return false;
        }
        if !matches!(
            accounts::active(&self.app, "antigravity").source,
            Source::Default | Source::AntigravityApp
        ) {
            return false;
        }
        let Some(newest) = logged_endpoints().await.into_iter().next() else {
            return false;
        };
        self.last_local_endpoint.lock().await.as_ref() != Some(&newest)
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
        self.refresh_inner(false).await
    }

    /// User-initiated refresh (Retry / Connect): also adds UsageBar to the
    /// Antigravity CLI's status line when it is not there yet.
    pub async fn refresh_from_user(&self) -> Result<ProviderState, String> {
        self.refresh_inner(true).await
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

    async fn refresh_inner(&self, connect: bool) -> Result<ProviderState, String> {
        if crate::demo::enabled() {
            return Ok(self.snapshot().await);
        }
        if !self
            .app
            .state::<crate::prefs::PrefsStore>()
            .get()
            .is_visible(crate::prefs::PROVIDER_ANTIGRAVITY)
        {
            return Ok(self.snapshot().await);
        }

        let _guard = self.refresh_lock.lock().await;
        let source = accounts::active(&self.app, "antigravity");
        if source.source == Source::Unavailable {
            self.hide_missing(source.problem.clone()).await;
            return Ok(self.snapshot().await);
        }
        let missing = missing_message(&source);
        if matches!(source.source, Source::Default | Source::AntigravityApp) {
            let logged = logged_endpoints().await;
            *self.last_local_endpoint.lock().await = logged.first().cloned();
            if let Some(local) = fetch_local_usage(&logged).await {
                self.publish_local(local, &source).await?;
                return Ok(self.snapshot().await);
            }
            // Only the running app was asked for.
            if source.source == Source::AntigravityApp {
                if self.snapshot().await.updated_at.is_none() {
                    self.hide_missing(Some(missing)).await;
                }
                return Ok(self.snapshot().await);
            }
        }

        // The app is closed: the Antigravity CLI's status line is the only
        // other source.
        let Some(dir) = cli_dir(&source.source).filter(|dir| dir.is_dir()) else {
            if self.snapshot().await.updated_at.is_none() {
                self.hide_missing(Some(missing)).await;
            }
            return Ok(self.snapshot().await);
        };
        let settings = dir.join("settings.json");
        let ours = std::env::current_exe()
            .map_err(|error| format!("UsageBar could not locate its own program: {error}"))
            .and_then(|exe| our_command(&exe, &source.id));
        let linked = ours
            .clone()
            .and_then(|ours| sync_statusline(&settings, &ours, &source.id, connect));
        match linked {
            Ok(true) => {}
            Ok(false) => {
                self.set_connection(
                    ConnectionState::Disconnected,
                    Some(format!(
                        "Click Connect to let the Antigravity CLI pass its quota to UsageBar while the Antigravity app is closed. This sets UsageBar as the agy status line in {}; any status line you already have keeps working.",
                        settings.display()
                    )),
                )
                .await;
                return Ok(self.snapshot().await);
            }
            Err(error) => {
                let manual = ours
                    .map(|ours| {
                        format!(
                            " To connect by hand, add \"statusLine\": {{\"type\": \"command\", \"command\": {}, \"enabled\": true}} to that file.",
                            Value::from(ours)
                        )
                    })
                    .unwrap_or_default();
                let message = format!(
                    "UsageBar could not update {}: {error}.{manual}",
                    settings.display()
                );
                self.set_connection(ConnectionState::Disconnected, Some(message.clone()))
                    .await;
                return Err(message);
            }
        }

        let Some(saved) = crate::statusline::snapshot_path(TOOL, &source.id)
            .and_then(|path| read_snapshot(&path))
        else {
            if self.snapshot().await.updated_at.is_none() {
                self.set_connection(
                    ConnectionState::NotAuthenticated,
                    Some("Connected. Run agy and the meter fills in; while the Antigravity app is open, UsageBar reads the app instead.".into()),
                )
                .await;
            }
            return Ok(self.snapshot().await);
        };
        let saved_at = saved
            .get("savedAt")
            .and_then(Value::as_u64)
            .unwrap_or_else(now_unix_seconds);
        let current = self.snapshot().await;
        // A newer reading from the running app stays until agy reports again.
        if current.connection == ConnectionState::Connected
            && current
                .updated_at
                .is_some_and(|updated| updated >= saved_at)
        {
            return Ok(current);
        }
        let payload = statusline_groups(
            saved.get("quota").unwrap_or(&Value::Null),
            now_unix_seconds() as f64,
        );
        let context = accounts::context_from(
            "antigravity",
            &source,
            saved.get("stable").and_then(Value::as_str),
            saved
                .get("masked")
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
        let plan = saved
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or("Antigravity")
            .to_owned();
        self.publish(&plan, payload, &source, &context, saved_at)
            .await?;
        Ok(self.snapshot().await)
    }

    async fn publish_local(&self, local: LocalUsage, source: &ActiveSource) -> Result<(), String> {
        let context = accounts::context_from(
            "antigravity",
            source,
            local.identity.as_ref().map(|(stable, _)| stable.as_str()),
            local
                .identity
                .as_ref()
                .and_then(|(_, masked)| masked.clone()),
        );
        self.publish(
            &local.plan,
            local.payload,
            source,
            &context,
            now_unix_seconds(),
        )
        .await
    }

    async fn publish(
        &self,
        plan: &str,
        payload: Value,
        source: &ActiveSource,
        context: &accounts::AccountContext,
        updated_at: u64,
    ) -> Result<(), String> {
        let Some(normalized) = normalize_usage(&payload) else {
            let message = "Antigravity did not report any quota windows".to_owned();
            self.set_connection(ConnectionState::Error, Some(message.clone()))
                .await;
            return Err(message);
        };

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
        let _ = self.app.emit("antigravity://state", state);
        tray::refresh_unified_tray(&self.app).await;
    }
}

struct LocalUsage {
    plan: String,
    payload: Value,
    /// Stable id and masked email from the same status answer. Never tier,
    /// port or endpoint: those say nothing about who is signed in.
    identity: Option<(String, Option<String>)>,
}

fn local_identity(status: &Value) -> Option<(String, Option<String>)> {
    let text = |name: &str| {
        status
            .pointer(&format!("/userStatus/{name}"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 320)
    };
    let email = text("email");
    let masked = email.and_then(accounts::mask_email);
    ["userId", "user_id"]
        .iter()
        .find_map(|name| text(name))
        .map(|id| (format!("user:{id}"), masked.clone()))
        .or_else(|| email.map(|email| (format!("email:{}", email.to_ascii_lowercase()), masked)))
}

/// Asks a running Antigravity app, IDE, VS Code extension, or `agy` session
/// for quota. The app login never leaves the machine: the language server is
/// already signed in.
async fn fetch_local_usage(logged: &[LocalEndpoint]) -> Option<LocalUsage> {
    let client = local_http_client();
    if let Some(usage) = probe_endpoints(&client, logged).await {
        return Some(usage);
    }
    let fallback: Vec<_> = local_server_endpoints()
        .await
        .into_iter()
        .filter(|endpoint| !logged.contains(endpoint))
        .collect();
    probe_endpoints(&client, &fallback).await
}

async fn probe_endpoints(
    client: &reqwest::Client,
    endpoints: &[LocalEndpoint],
) -> Option<LocalUsage> {
    for endpoint in endpoints {
        let csrf = match &endpoint.csrf {
            Some(token) => Some(token.clone()),
            None => fetch_local_csrf(client, &endpoint.base).await,
        };
        // The status call only supplies the plan name. A server that answers
        // quota but not status still has a meter to show.
        let status =
            post_local_rpc(client, &endpoint.base, csrf.as_deref(), LOCAL_STATUS_RPC).await;
        let Some(quota) =
            post_local_rpc(client, &endpoint.base, csrf.as_deref(), LOCAL_QUOTA_RPC).await
        else {
            continue;
        };
        if normalize_usage(&quota).is_none() {
            continue;
        }
        let status = status.unwrap_or(Value::Null);
        return Some(LocalUsage {
            plan: plan_from_status(&status),
            identity: local_identity(&status),
            payload: quota,
        });
    }
    None
}

/// Antigravity's gRPC listener uses a short-lived self-signed certificate.
/// This client is used only with hard-coded loopback hosts discovered from a
/// local Antigravity process; the normal Cloud Code client still validates TLS.
/// Only the Windows probe tries HTTPS listeners, so macOS keeps validation on.
///
/// Redirects are never followed: any local process can answer on a probed
/// port, and following its redirect would carry the CSRF header to whatever
/// host it names, with certificate checks off on Windows. Every request also
/// goes through `is_loopback_url` first.
fn local_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(250))
        .timeout(std::time::Duration::from_secs(3))
        .user_agent(concat!("usagebar/", env!("CARGO_PKG_VERSION")))
        .danger_accept_invalid_certs(cfg!(target_os = "windows"))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("local reqwest client construction is infallible with these options")
}

/// Whether `url` names this machine. The local client relaxes TLS on
/// Windows, so it must refuse anything else even if a bug builds such a URL.
fn is_loopback_url(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalEndpoint {
    base: String,
    csrf: Option<String>,
}

async fn fetch_local_csrf(client: &reqwest::Client, base: &str) -> Option<String> {
    if !is_loopback_url(base) {
        return None;
    }
    let response = client
        .get(base)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    let text = response.text().await.ok()?;
    let token = text.split("csrfToken\":\"").nth(1)?.split('"').next()?;
    (!token.is_empty()).then(|| token.to_owned())
}

async fn post_local_rpc(
    client: &reqwest::Client,
    base: &str,
    csrf: Option<&str>,
    rpc: &str,
) -> Option<Value> {
    let url = format!("{base}/{rpc}");
    if !is_loopback_url(&url) {
        return None;
    }
    let mut request = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&json!({}))
        .timeout(std::time::Duration::from_secs(3));
    if let Some(token) = csrf {
        request = request.header("x-codeium-csrf-token", token);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

fn plan_from_status(value: &Value) -> String {
    value
        .pointer("/userStatus/userTier/name")
        .or_else(|| value.pointer("/userStatus/userTier/description"))
        .or_else(|| value.pointer("/userStatus/planStatus/planInfo/planName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Antigravity")
        .to_owned()
}

/// Newest first. Reading daemon hub metadata and launch logs is blocking file
/// I/O, so it runs off the async worker threads.
async fn logged_endpoints() -> Vec<LocalEndpoint> {
    tokio::task::spawn_blocking(collect_logged_endpoints)
        .await
        .unwrap_or_default()
}

fn collect_logged_endpoints() -> Vec<LocalEndpoint> {
    #[cfg(not(target_os = "windows"))]
    return daemon_hub_endpoints();
    #[cfg(target_os = "windows")]
    {
        let mut endpoints = daemon_hub_endpoints();
        for endpoint in windows_logged_endpoints() {
            if !endpoints.contains(&endpoint) {
                endpoints.push(endpoint);
            }
        }
        endpoints
    }
}

/// Newer `agy` / Antigravity extension builds (v1.5+) write each running hub's
/// loopback ports and CSRF token to `~/.gemini/antigravity/daemon/hub_*.json`
/// instead of logging `--csrf_token` or exposing it on the loopback HTML page.
fn daemon_hub_endpoints() -> Vec<LocalEndpoint> {
    let Some(home) = crate::platform::home_dir() else {
        return Vec::new();
    };
    daemon_hub_endpoints_in(&home.join(".gemini/antigravity/daemon"))
}

fn daemon_hub_endpoints_in(daemon_dir: &std::path::Path) -> Vec<LocalEndpoint> {
    let Ok(entries) = std::fs::read_dir(daemon_dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("hub_") && name.ends_with(".json"))
                && path.is_file()
        })
        .collect();
    files.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    });
    files.reverse();

    let mut endpoints = Vec::new();
    for path in files.into_iter().take(12) {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Some(endpoint) = parse_daemon_hub(&text) else {
            continue;
        };
        if !endpoints.contains(&endpoint) {
            endpoints.push(endpoint);
        }
    }
    endpoints
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn parse_daemon_hub(text: &str) -> Option<LocalEndpoint> {
    let value: Value = serde_json::from_str(text).ok()?;
    let csrf = value
        .get("csrfToken")
        .or_else(|| value.get("csrf_token"))
        .and_then(Value::as_str)
        .and_then(non_empty)?;
    let http_port = value
        .get("httpPort")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0);
    let https_port = value
        .get("httpsPort")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0);
    let base = match (http_port, https_port) {
        (Some(port), _) => format!("http://127.0.0.1:{port}"),
        (None, Some(port)) => format!("https://127.0.0.1:{port}"),
        (None, None) => return None,
    };
    Some(LocalEndpoint {
        base,
        csrf: Some(csrf),
    })
}

/// Runs a listener-discovery command without blocking an async worker, and
/// gives up (killing the child) if it does not answer in time.
async fn run_scan(mut command: tokio::process::Command) -> Option<std::process::Output> {
    command
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(LISTENER_SCAN_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()
}

#[cfg(not(target_os = "windows"))]
async fn local_server_endpoints() -> Vec<LocalEndpoint> {
    // Use the system binary rather than whatever `lsof` is first on PATH.
    let lsof = ["/usr/sbin/lsof", "/usr/bin/lsof"]
        .into_iter()
        .find(|path| std::path::Path::new(path).is_file())
        .unwrap_or("lsof");
    let mut command = tokio::process::Command::new(lsof);
    command.args(["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"]);
    let Some(output) = run_scan(command).await else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_lsof_bases(&text)
        .into_iter()
        .map(|base| LocalEndpoint { base, csrf: None })
        .collect()
}

#[cfg(target_os = "windows")]
async fn local_server_endpoints() -> Vec<LocalEndpoint> {
    let ports = windows_listener_ports().await;
    let mut endpoints = Vec::new();

    // Keep compatibility with the standalone app and older IDE builds that
    // expose the token from their loopback root. Newer IDE and VS Code
    // extension builds are handled above from their private launch logs. HTTPS
    // is tried before HTTP because Antigravity labels its primary RPC listener
    // as HTTPS.
    for port in ports {
        for scheme in ["https", "http"] {
            let endpoint = LocalEndpoint {
                base: format!("{scheme}://127.0.0.1:{port}"),
                csrf: None,
            };
            if !endpoints.contains(&endpoint) {
                endpoints.push(endpoint);
            }
        }
    }
    endpoints
}

#[cfg(target_os = "windows")]
async fn windows_listener_ports() -> Vec<u16> {
    // Query listener ownership locally without exposing process arguments.
    let mut command = tokio::process::Command::new("powershell.exe");
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "$ids = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -match '^(language_server.*|antigravity|agy)$' } | Select-Object -ExpandProperty Id); if ($ids.Count -gt 0) { Get-NetTCPConnection -State Listen -ErrorAction SilentlyContinue | Where-Object { $ids -contains $_.OwningProcess } | Select-Object -ExpandProperty LocalPort -Unique }"])
        // CREATE_NO_WINDOW: no console flashes up on every poll.
        .creation_flags(0x08000000);
    let Some(output) = run_scan(command).await else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u16>().ok())
        .filter(|port| *port != 0)
        .collect()
}

/// Antigravity IDE 2.5+ and the VS Code Antigravity extension protect local
/// RPC listeners with a CSRF token. Both record that token and the paired HTTP
/// port in their private per-session launch logs under `%APPDATA%`. Reading
/// these is equivalent to reading the token from the old loopback landing
/// page, and it never leaves this process.
#[cfg(target_os = "windows")]
fn windows_logged_endpoints() -> Vec<LocalEndpoint> {
    let Some(app_data) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    let mut logs = collect_windows_launch_logs(std::path::Path::new(&app_data));
    logs.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    });
    logs.reverse();

    let mut endpoints = Vec::new();
    for path in logs.into_iter().take(12) {
        let Some(text) = read_launch_log(&path) else {
            continue;
        };
        let Some(endpoint) = parse_language_server_log(&text) else {
            continue;
        };
        if !endpoints.contains(&endpoint) {
            endpoints.push(endpoint);
        }
    }
    endpoints
}

/// Launch logs keep growing for as long as the session runs. The launch
/// arguments sit near the top and a restarted server appends new ones near
/// the end, so a long log is read as its head and tail only. Bytes that are
/// not UTF-8 (a path in the ANSI code page) no longer discard the whole log.
#[cfg(any(target_os = "windows", test))]
fn read_launch_log(path: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const PART: u64 = 2 * 1024 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut bytes = Vec::new();
    if length <= 2 * PART {
        file.read_to_end(&mut bytes).ok()?;
    } else {
        (&mut file).take(PART).read_to_end(&mut bytes).ok()?;
        bytes.push(b'\n');
        file.seek(SeekFrom::Start(length - PART)).ok()?;
        file.take(PART).read_to_end(&mut bytes).ok()?;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(any(target_os = "windows", test))]
fn collect_windows_launch_logs(app_data: &std::path::Path) -> Vec<std::path::PathBuf> {
    const HOSTS: [&str; 5] = [
        "Antigravity IDE",
        "Code",
        "Code - Insiders",
        "Cursor",
        "VSCodium",
    ];
    let mut logs = Vec::new();
    for host in HOSTS {
        let Ok(sessions) = std::fs::read_dir(app_data.join(host).join("logs")) else {
            continue;
        };
        for session in sessions.filter_map(Result::ok) {
            let session_path = session.path();
            let ls_main = session_path.join("ls-main.log");
            if ls_main.is_file() {
                logs.push(ls_main);
            }
            let Ok(entries) = std::fs::read_dir(&session_path) else {
                continue;
            };
            for window in entries.filter_map(Result::ok) {
                if !window.file_name().to_string_lossy().starts_with("window") {
                    continue;
                }
                let Ok(exthost_entries) = std::fs::read_dir(window.path().join("exthost")) else {
                    continue;
                };
                for output_dir in exthost_entries.filter_map(Result::ok) {
                    let dir_name = output_dir.file_name();
                    let dir_name = dir_name.to_string_lossy();
                    if !dir_name.starts_with("output_logging_") && !dir_name.starts_with("google.")
                    {
                        continue;
                    }
                    let Ok(files) = std::fs::read_dir(output_dir.path()) else {
                        continue;
                    };
                    for file in files.filter_map(Result::ok) {
                        let path = file.path();
                        if is_antigravity_extension_log(&path) && path.is_file() {
                            logs.push(path);
                        }
                    }
                }
            }
        }
    }
    logs
}

#[cfg(any(target_os = "windows", test))]
fn is_antigravity_extension_log(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "antigravity.log" || lower.ends_with("-antigravity.log")
}

#[cfg(any(target_os = "windows", test))]
fn parse_language_server_log(text: &str) -> Option<LocalEndpoint> {
    let csrf = text.lines().rev().find_map(parse_log_csrf)?;
    let port = text.lines().rev().find_map(parse_log_http_port)?;
    Some(LocalEndpoint {
        base: format!("http://127.0.0.1:{port}"),
        csrf: Some(csrf),
    })
}

#[cfg(any(target_os = "windows", test))]
fn parse_log_csrf(line: &str) -> Option<String> {
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        if word == "--csrf_token" {
            return words
                .next()
                .filter(|token| !token.is_empty())
                .map(str::to_owned);
        }
        if let Some(token) = word.strip_prefix("--csrf_token=") {
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        }
    }
    None
}

#[cfg(any(target_os = "windows", test))]
fn parse_log_http_port(line: &str) -> Option<u16> {
    if let Some((_, rest)) = line.split_once("listening on random port at ") {
        if rest.contains(" for HTTP") && !rest.contains(" for HTTPS") {
            return rest.split_whitespace().next()?.parse::<u16>().ok();
        }
    }
    if let Some((_, rest)) = line.split_once("Server at http://127.0.0.1:") {
        if rest.contains(" is READY") {
            return rest.split_whitespace().next()?.parse::<u16>().ok();
        }
    }
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        if word == "--hub-port" {
            return words.next()?.parse::<u16>().ok();
        }
        if let Some(port) = word.strip_prefix("--hub-port=") {
            return port.parse::<u16>().ok();
        }
    }
    None
}

// lsof parsing serves macOS (and tests); Windows scans with PowerShell.
#[cfg(any(not(target_os = "windows"), test))]
fn parse_lsof_bases(output: &str) -> Vec<String> {
    let mut language_server = Vec::new();
    let mut other = Vec::new();
    let mut current = ProcessKind::Other;
    for line in output.lines() {
        let Some(rest) = line.get(1..) else {
            continue;
        };
        match line.as_bytes().first() {
            Some(b'p') => current = ProcessKind::Other,
            Some(b'c') => current = process_kind(rest),
            Some(b'n') => {
                let Some(base) = loopback_base(rest) else {
                    continue;
                };
                let bucket = match current {
                    ProcessKind::LanguageServer => &mut language_server,
                    ProcessKind::Antigravity => &mut other,
                    ProcessKind::Other => continue,
                };
                if !bucket.contains(&base) {
                    bucket.push(base);
                }
            }
            _ => {}
        }
    }
    language_server.append(&mut other);
    language_server
}

#[cfg(any(not(target_os = "windows"), test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessKind {
    LanguageServer,
    Antigravity,
    Other,
}

#[cfg(any(not(target_os = "windows"), test))]
fn process_kind(command: &str) -> ProcessKind {
    let command = command.trim().to_ascii_lowercase();
    if command.contains("language_server") {
        ProcessKind::LanguageServer
    } else if command == "agy" || command == "antigravity" {
        ProcessKind::Antigravity
    } else {
        ProcessKind::Other
    }
}

#[cfg(any(not(target_os = "windows"), test))]
fn loopback_base(address: &str) -> Option<String> {
    let (host, port) = split_host_port(address)?;
    let port: u16 = port.parse().ok()?;
    let host = host.trim_matches(|character| character == '[' || character == ']');
    let loopback = host.is_empty()
        || host == "*"
        || host == "127.0.0.1"
        || host == "::1"
        || host.eq_ignore_ascii_case("localhost");
    loopback.then(|| format!("http://127.0.0.1:{port}"))
}

#[cfg(any(not(target_os = "windows"), test))]
fn split_host_port(address: &str) -> Option<(&str, &str)> {
    if let Some(rest) = address.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        return Some((host, port));
    }
    let (host, port) = address.rsplit_once(':')?;
    Some((host, port))
}

fn missing_message(source: &ActiveSource) -> String {
    match source.source {
        Source::Default => "No Antigravity app or CLI was found on this computer".to_owned(),
        Source::AntigravityApp => {
            "The Antigravity app is not running. Open it to read its quota.".to_owned()
        }
        _ => format!(
            "No Antigravity CLI folder was found for “{}”.",
            source.label
        ),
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
    let path = crate::statusline::command_path(&short_path(exe));
    if path.contains(' ') {
        return Err(format!(
            "the Antigravity CLI cannot run a program whose path has spaces ({path})"
        ));
    }
    Ok(format!("{path} {STATUSLINE_FLAG} {profile}"))
}

#[cfg(target_os = "windows")]
fn short_path(path: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buffer` holds `buffer.len()` u16s.
    let len = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if len == 0 || len as usize >= buffer.len() {
        return path.to_path_buf();
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len as usize]))
}

#[cfg(not(target_os = "windows"))]
fn short_path(path: &Path) -> PathBuf {
    path.to_path_buf()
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
    fn local_ports_prefer_the_language_server_and_skip_other_apps() {
        let output = "\
p100
cGoogle Chrome
n127.0.0.1:9222
p200
cAntigravity
n127.0.0.1:53111
n192.168.1.8:53112
p300
clanguage_server
n127.0.0.1:43123
n[::1]:43124
";
        assert_eq!(
            parse_lsof_bases(output),
            vec![
                "http://127.0.0.1:43123".to_owned(),
                "http://127.0.0.1:43124".to_owned(),
                "http://127.0.0.1:53111".to_owned(),
            ]
        );
    }

    #[test]
    fn reads_the_current_http_port_and_csrf_from_an_ide_launch_log() {
        let log = r#"
2026-10-20 [info] [LS Main] Args: --csrf_token secret-value --extension_server_port 53570
server.go:561] Language server listening on random port at 53572 for HTTPS (gRPC)
server.go:569] Language server listening on random port at 53573 for HTTP
"#;
        assert_eq!(
            parse_language_server_log(log),
            Some(LocalEndpoint {
                base: "http://127.0.0.1:53573".to_owned(),
                csrf: Some("secret-value".to_owned()),
            })
        );
    }

    #[test]
    fn reads_the_hub_port_and_csrf_from_a_vscode_extension_log() {
        let log = r#"
[INSTALL] Installed binary is valid (actual version 1.4.5 >= target 1.4.5). Skipping download.
[LAUNCH] Spawning C:\Users\Asus\.gemini\bin\agy.exe (v1.4.5) --hub --hub-port=54551 --app_data_dir=antigravity --csrf_token=9e14ea38-658b-4c1d-bd00-a0be303eadea --add-dir=d:\VS Code\AI_Usage_Meter
[LAUNCH] Server at http://127.0.0.1:54551 is READY after 3 attempt(s).
"#;
        assert_eq!(
            parse_language_server_log(log),
            Some(LocalEndpoint {
                base: "http://127.0.0.1:54551".to_owned(),
                csrf: Some("9e14ea38-658b-4c1d-bd00-a0be303eadea".to_owned()),
            })
        );
    }

    #[test]
    fn reads_daemon_hub_metadata_files() {
        let payload = r#"{"pid":66920,"httpsPort":57704,"httpPort":57698,"lsVersion":"2.34.0","csrfToken":"token-abc"}"#;
        assert_eq!(
            parse_daemon_hub(payload),
            Some(LocalEndpoint {
                base: "http://127.0.0.1:57698".to_owned(),
                csrf: Some("token-abc".to_owned()),
            })
        );
        let https_only = r#"{"httpsPort":57704,"httpPort":0,"csrfToken":"token-https"}"#;
        assert_eq!(
            parse_daemon_hub(https_only),
            Some(LocalEndpoint {
                base: "https://127.0.0.1:57704".to_owned(),
                csrf: Some("token-https".to_owned()),
            })
        );
        assert_eq!(
            parse_daemon_hub(r#"{"httpPort":57698,"csrfToken":""}"#),
            None
        );

        let temp = std::env::temp_dir().join(format!("usagebar-hub-daemon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("daemon dir");
        std::fs::write(temp.join("hub_57698.json"), payload).expect("write hub");
        std::fs::write(temp.join("other.json"), payload).expect("write ignored");
        let found = daemon_hub_endpoints_in(&temp);
        assert_eq!(
            found,
            vec![LocalEndpoint {
                base: "http://127.0.0.1:57698".to_owned(),
                csrf: Some("token-abc".to_owned()),
            }]
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn collects_launch_logs_from_vscode_and_antigravity_ide() {
        let temp =
            std::env::temp_dir().join(format!("usagebar-antigravity-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let ide_dir = temp.join("Antigravity IDE/logs/20261022T100000");
        let vscode_dir =
            temp.join("Code/logs/20261022T104121/window1/exthost/output_logging_20261022T105348");
        std::fs::create_dir_all(&ide_dir).expect("ide dir");
        std::fs::create_dir_all(&vscode_dir).expect("vscode dir");
        let ide_log = ide_dir.join("ls-main.log");
        let vscode_log = vscode_dir.join("2-Antigravity.log");
        let ignored_log = vscode_dir.join("1-Antigravity LS.log");
        std::fs::write(&ide_log, "ide").expect("write ide");
        std::fs::write(&vscode_log, "vscode").expect("write vscode");
        std::fs::write(&ignored_log, "ignored").expect("write ignored");

        let found = collect_windows_launch_logs(&temp);
        assert!(found.contains(&ide_log));
        assert!(found.contains(&vscode_log));
        assert!(!found.contains(&ignored_log));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn ignores_incomplete_ide_launch_logs() {
        assert_eq!(
            parse_language_server_log("Language server listening on random port at 53573 for HTTP"),
            None
        );
        assert_eq!(
            parse_language_server_log("Args: --csrf_token secret-value"),
            None
        );
    }

    #[test]
    fn plan_name_comes_from_the_local_status() {
        let status = json!({
            "userStatus": { "userTier": { "name": "Google AI Pro" } }
        });
        assert_eq!(plan_from_status(&status), "Google AI Pro");
        assert_eq!(plan_from_status(&json!({})), "Antigravity");
    }

    #[test]
    fn the_local_client_only_talks_to_this_machine() {
        for url in [
            "http://127.0.0.1:53573/exa.language_server_pb.LanguageServerService/GetUserStatus",
            "https://127.0.0.1:53572",
            "http://localhost:1234",
            "http://[::1]:1234/rpc",
            "http://127.8.9.10:80",
        ] {
            assert!(is_loopback_url(url), "{url} is loopback");
        }
        for url in [
            "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
            "http://192.168.1.8:53112",
            "http://127.0.0.1.evil.example:80",
            "http://localhost.evil.example",
            "http://0.0.0.0:1234",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(!is_loopback_url(url), "{url} is not loopback");
        }
    }

    /// Accept one connection, record its request head, and answer `response`.
    fn serve_once(
        listener: std::net::TcpListener,
        response: String,
    ) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .expect("timeout");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            stream.write_all(response.as_bytes()).expect("respond");
            String::from_utf8_lossy(&request).into_owned()
        })
    }

    #[test]
    fn a_local_port_cannot_redirect_the_csrf_token_elsewhere() {
        let target = std::net::TcpListener::bind("127.0.0.1:0").expect("bind target");
        target.set_nonblocking(true).expect("nonblocking");
        let target_port = target.local_addr().expect("addr").port();
        let probed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probed");
        let base = format!(
            "http://127.0.0.1:{}",
            probed.local_addr().expect("addr").port()
        );
        let server = serve_once(
            probed,
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
        let answer = tauri::async_runtime::block_on(async {
            post_local_rpc(
                &local_http_client(),
                &base,
                Some("secret-csrf"),
                LOCAL_QUOTA_RPC,
            )
            .await
        });
        let request = server.join().expect("server");
        assert!(request.contains("x-codeium-csrf-token: secret-csrf"));
        assert!(answer.is_none());
        // The redirect target never heard from us.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(target.accept().is_err());
    }

    #[test]
    fn reads_quota_from_a_local_server_even_without_a_status_answer() {
        let quota = r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.75}]}]}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("addr").port()
        );
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut paths = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .expect("timeout");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let response = if head.contains("GetUserStatus") {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{quota}",
                        quota.len()
                    )
                };
                stream.write_all(response.as_bytes()).expect("respond");
                paths.push(head.lines().next().unwrap_or_default().to_owned());
            }
            paths
        });
        let endpoint = LocalEndpoint {
            base,
            csrf: Some("csrf".into()),
        };
        let usage = tauri::async_runtime::block_on(async {
            probe_endpoints(&local_http_client(), &[endpoint]).await
        })
        .expect("local usage");
        server.join().expect("server");
        assert_eq!(usage.plan, "Antigravity");
        assert!(normalize_usage(&usage.payload).is_some());
    }

    #[test]
    fn a_long_launch_log_is_read_as_head_and_tail() {
        let path = std::env::temp_dir().join(format!(
            "usagebar-antigravity-long-log-{}.log",
            std::process::id()
        ));
        let mut text = String::from("Args: --csrf_token first-token\n");
        text.push_str("Language server listening on random port at 50001 for HTTP\n");
        let filler = "x".repeat(1023) + "\n";
        for _ in 0..(5 * 1024) {
            text.push_str(&filler);
        }
        text.push_str("Args: --csrf_token restarted-token\n");
        text.push_str("Language server listening on random port at 50002 for HTTP\n");
        let mut bytes = text.into_bytes();
        // A path in the ANSI code page is not UTF-8 and must not drop the log.
        bytes.extend_from_slice(b"C:\\Users\\J\xf6rg\n");
        std::fs::write(&path, &bytes).expect("write");

        let read = read_launch_log(&path).expect("log");
        assert!(read.len() < bytes.len());
        assert_eq!(
            parse_language_server_log(&read),
            Some(LocalEndpoint {
                base: "http://127.0.0.1:50002".to_owned(),
                csrf: Some("restarted-token".to_owned()),
            })
        );
        std::fs::write(
            &path,
            b"Args: --csrf_token t\nServer at http://127.0.0.1:50003 is READY\n\xff",
        )
        .expect("write");
        assert_eq!(
            parse_language_server_log(&read_launch_log(&path).expect("short log")),
            Some(LocalEndpoint {
                base: "http://127.0.0.1:50003".to_owned(),
                csrf: Some("t".to_owned()),
            })
        );
        let _ = std::fs::remove_file(&path);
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
    fn local_identity_comes_from_the_user_status_only() {
        let status = json!({ "userStatus": { "userId": "u-9", "email": "Dana@Example.com", "userTier": { "name": "Pro" } } });
        let (stable, masked) = local_identity(&status).unwrap();
        assert_eq!(stable, "user:u-9");
        assert_eq!(masked.as_deref(), Some("D***@Example.com"));
        let email_only = json!({ "userStatus": { "email": "Dana@Example.com" } });
        assert_eq!(
            local_identity(&email_only).unwrap().0,
            "email:dana@example.com"
        );
        // A tier or a port says nothing about who is signed in.
        assert!(
            local_identity(&json!({ "userStatus": { "userTier": { "name": "Pro" } } })).is_none()
        );
        assert!(local_identity(&Value::Null).is_none());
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
        assert_eq!(cli_dir(&Source::AntigravityApp), None);
        assert_eq!(cli_dir(&Source::Unavailable), None);
    }
}
