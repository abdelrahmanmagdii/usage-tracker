#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{oneshot, Mutex, RwLock},
    time::{timeout, Duration},
};

use super::coalesce::RefreshCoalescer;
use super::protocol::{route_line, unsupported_request_reply, RoutedMessage};
use crate::accounts::{self, ActiveSource, Source};

/// How long a rate-limit notification waits before refreshing, so the rest of
/// a burst lands first and one refresh covers all of it. Short enough that
/// the meter still follows a turn as it finishes.
const NOTIFICATION_DEBOUNCE: Duration = Duration::from_millis(300);
/// Longest a `codex --version` probe (direct or through a login shell) may
/// take. A login profile that waits on something used to hold `start`, and
/// with it every later reconnect, forever.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// The App Server runs only for a check: it stays up this long after the
/// last one, and this long after the popover closes, then exits.
const WARM_SECS: u64 = 60;
/// How often an idle App Server is looked at for shutting down.
const IDLE_CHECK: Duration = Duration::from_secs(10);
/// How long a closed App Server gets to exit on its own (and take any
/// process it started with it) before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Starting,
    Connected,
    Disconnected,
    CliNotFound,
    NotAuthenticated,
    Error,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexState {
    pub connection: ConnectionState,
    pub diagnostic: Option<String>,
    pub account: Option<Value>,
    pub rate_limits: Option<Value>,
    pub usage: Option<Value>,
    pub updated_at: Option<u64>,
}

impl Default for CodexState {
    fn default() -> Self {
        Self {
            connection: ConnectionState::Starting,
            diagnostic: None,
            account: None,
            rate_limits: None,
            usage: None,
            updated_at: None,
        }
    }
}

type PendingResponse = oneshot::Sender<Result<Value, String>>;

#[derive(Clone)]
pub struct CodexManager {
    app: AppHandle,
    state: Arc<RwLock<CodexState>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Arc<Mutex<Option<Child>>>,
    pending: Arc<Mutex<HashMap<u64, PendingResponse>>>,
    next_id: Arc<AtomicU64>,
    start_lock: Arc<Mutex<()>>,
    refresh_lock: Arc<Mutex<()>>,
    shutting_down: Arc<AtomicBool>,
    /// Bumped whenever an App Server process is spawned or stopped. Each
    /// stdout reader remembers the generation it was started for, so a
    /// reader for a process that was already replaced cannot tear down the
    /// pipes of its successor when its own pipe finally closes.
    generation: Arc<AtomicU64>,
    /// Folds bursts of rate-limit notifications into one refresh at a time.
    notified_refresh: Arc<RefreshCoalescer>,
    /// Unix seconds until which a running App Server is kept.
    warm_until: Arc<AtomicU64>,
    /// Whether a task is watching the App Server to stop it once idle.
    idle_watch: Arc<AtomicBool>,
}

impl CodexManager {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(crate::demo::initial_codex())),
            stdin: Arc::new(Mutex::new(None)),
            child: Arc::new(Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            start_lock: Arc::new(Mutex::new(())),
            refresh_lock: Arc::new(Mutex::new(())),
            shutting_down: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            notified_refresh: Arc::new(RefreshCoalescer::default()),
            warm_until: Arc::new(AtomicU64::new(0)),
            idle_watch: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn running(&self) -> bool {
        self.stdin.lock().await.is_some()
    }

    fn popover_visible(&self) -> bool {
        self.app
            .get_webview_window("main")
            .and_then(|window| window.is_visible().ok())
            .unwrap_or(false)
    }

    /// Keeps the App Server for `WARM_SECS` more, and makes sure something
    /// stops it after that. While the popover is open it stays up, so the
    /// numbers it pushes (`account/rateLimits/updated`) arrive at once.
    fn keep_warm(&self) {
        self.warm_until
            .store(now_unix_seconds() + WARM_SECS, Ordering::SeqCst);
        if self.idle_watch.swap(true, Ordering::SeqCst) {
            return;
        }
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(IDLE_CHECK).await;
                if manager.shutting_down.load(Ordering::Relaxed) {
                    manager.idle_watch.store(false, Ordering::SeqCst);
                    return;
                }
                if manager.popover_visible() {
                    manager
                        .warm_until
                        .store(now_unix_seconds() + WARM_SECS, Ordering::SeqCst);
                    continue;
                }
                if now_unix_seconds() < manager.warm_until.load(Ordering::SeqCst) {
                    continue;
                }
                // The same order `start` takes them in, so a check in flight
                // finishes before its server goes.
                let _start = manager.start_lock.lock().await;
                let _refresh = manager.refresh_lock.lock().await;
                if now_unix_seconds() < manager.warm_until.load(Ordering::SeqCst) {
                    continue;
                }
                // The numbers stay on screen; the next check starts it again.
                manager.stop_child().await;
                // Cleared under the locks: a check that starts a server after
                // this arms a new watch.
                manager.idle_watch.store(false, Ordering::SeqCst);
                return;
            }
        });
    }

    pub async fn snapshot(&self) -> CodexState {
        self.state.read().await.clone()
    }

    pub async fn start(&self) -> Result<CodexState, String> {
        // Sample snapshot only. Demo mode must not spawn the Codex CLI.
        if crate::demo::enabled() {
            return Ok(self.snapshot().await);
        }
        let _guard = self.start_lock.lock().await;
        // Quitting: nothing may start a server that would outlive the app.
        if self.shutting_down.load(Ordering::Relaxed) {
            return Ok(self.snapshot().await);
        }
        let running = self.running().await;
        if running && self.snapshot().await.connection == ConnectionState::Connected {
            return Ok(self.snapshot().await);
        }
        // An App Server that is still running (say, signed out) is reused
        // without flashing "Connecting…". If it stopped answering, it is
        // replaced below: the next watchdog tick would otherwise reach the
        // same hung pipe and leave the meter stuck on the old state.
        if running {
            match self.refresh_data().await {
                Ok(state) => return Ok(state),
                Err(_) => self.stop_child().await,
            }
        }
        let profile = match codex_profile(&accounts::active(&self.app, "codex")) {
            Ok(profile) => profile,
            Err(message) => {
                self.signed_out(message).await;
                return Ok(self.snapshot().await);
            }
        };
        // A server started for a routine check leaves the last numbers (or
        // the signed-out note) on screen instead of "Connecting…".
        if !matches!(
            self.snapshot().await.connection,
            ConnectionState::Connected | ConnectionState::NotAuthenticated
        ) {
            self.set_connection(ConnectionState::Starting, None).await;
        }

        let cli = match find_codex_cli().await {
            Ok(cli) => cli,
            Err(message) => {
                self.set_connection(ConnectionState::CliNotFound, Some(message))
                    .await;
                return Ok(self.snapshot().await);
            }
        };

        let mut command = match cli {
            CodexExecutable::Direct(path) => {
                let mut command = Command::new(path);
                if profile.is_some() {
                    command.args(["-c", AUTH_STORE_FILE]);
                }
                command.arg("app-server").arg("--stdio");
                command
            }
            #[cfg(target_os = "macos")]
            CodexExecutable::LoginShell(shell) => {
                let mut command = Command::new(&shell);
                match &profile {
                    Some(root) => {
                        command
                            .args(["-lc", login_shell_profile_exec(&shell), "sh"])
                            .arg(root);
                    }
                    None => {
                        command.args(["-lc", LOGIN_SHELL_EXEC]);
                    }
                }
                command
            }
        };
        // Only this child sees the profile, and a custom profile never
        // inherits an API key that would override its saved login.
        if let Some(root) = &profile {
            command.env("CODEX_HOME", root);
            for name in PROFILE_ENV_REMOVED {
                command.env_remove(name);
            }
        }
        #[cfg(target_os = "windows")]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A spawn failure used to return straight out of here, leaving the
        // state on "Starting" with no diagnostic until the next attempt.
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let message = format!("Codex App Server could not be started: {error}");
                self.set_connection(ConnectionState::Error, Some(message.clone()))
                    .await;
                return Err(message);
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            // Dropping the child kills it (kill_on_drop).
            let message = "Codex App Server pipes were unavailable".to_owned();
            self.set_connection(ConnectionState::Error, Some(message.clone()))
                .await;
            return Err(message);
        };
        // The generation, the pipe and the child change together under the
        // stdin lock; `stop_child` and `handle_disconnect` take the same lock,
        // so neither can act on a half-installed process.
        let generation = {
            let mut slot = self.stdin.lock().await;
            let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            *slot = Some(stdin);
            *self.child.lock().await = Some(child);
            generation
        };
        self.keep_warm();

        self.spawn_stdout_reader(stdout, generation);
        self.spawn_stderr_reader(stderr);

        let initialize = json!({
            "clientInfo": {
                "name": "usagebar",
                "title": "UsageBar",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "experimentalApi": true,
                "requestAttestation": false
            }
        });
        if let Err(error) = self.request("initialize", Some(initialize)).await {
            self.fail_start(format!("Codex App Server initialization failed: {error}"))
                .await;
            return Err(error);
        }
        // Like a failed initialize: without this, the half-started process
        // stayed up and the state stayed on "Starting".
        if let Err(error) = self.notify("initialized", None).await {
            self.fail_start(format!("Codex App Server initialization failed: {error}"))
                .await;
            return Err(error);
        }

        match self.refresh_data().await {
            Ok(state) => Ok(state),
            Err(error) => {
                self.fail_start(error.clone()).await;
                Err(error)
            }
        }
    }

    pub async fn refresh_or_start(&self) -> Result<CodexState, String> {
        if crate::demo::enabled() {
            return Ok(self.snapshot().await);
        }
        // A stopped (idle) server is simply started again; only one that is
        // running and fails is treated as hung.
        if self.running().await && self.snapshot().await.connection == ConnectionState::Connected {
            let generation = self.generation.load(Ordering::SeqCst);
            match self.refresh_data().await {
                Ok(state) => Ok(state),
                Err(error) => {
                    // A request that fails while "connected" usually means the
                    // app-server hung (commonly after system sleep). Retrying
                    // over the same pipe never recovers, so restart the child.
                    //
                    // Two callers can fail on the same hung server at once.
                    // Only the server this request ran on is stopped, under
                    // the start lock: the slower caller must not kill the
                    // replacement the faster one just started.
                    {
                        let _guard = self.start_lock.lock().await;
                        if self.generation.load(Ordering::SeqCst) == generation {
                            self.stop_child().await;
                            self.set_connection(ConnectionState::Disconnected, Some(error))
                                .await;
                        }
                    }
                    self.start().await
                }
            }
        } else {
            self.start().await
        }
    }

    pub async fn refresh_data(&self) -> Result<CodexState, String> {
        if crate::demo::enabled() {
            return Ok(self.snapshot().await);
        }
        let _guard = self.refresh_lock.lock().await;
        let source = accounts::active(&self.app, "codex");
        if let Err(message) = codex_profile(&source) {
            self.stop_child().await;
            self.signed_out(message).await;
            return Ok(self.snapshot().await);
        }
        self.keep_warm();
        let account = self
            .request("account/read", Some(json!({ "refreshToken": false })))
            .await?;
        if account.get("account").is_none_or(Value::is_null) {
            self.signed_out("Codex is not signed in".into()).await;
            return Ok(self.snapshot().await);
        }
        let context = codex_context(&source, &account);

        let (rate_limits, usage) = tokio::join!(
            self.request("account/rateLimits/read", None),
            self.request("account/usage/read", None)
        );
        let rate_limits = rate_limits?;
        let usage = usage.ok();
        {
            let mut state = self.state.write().await;
            let previous_scope = account_scope(state.account.as_ref());
            state.connection = ConnectionState::Connected;
            state.diagnostic = None;
            state.account = sanitize_account(&account, &context);
            state.rate_limits = Some(rate_limits.clone());
            // Last account's usage never stands in for this account's.
            if usage.is_some() || context.scope_id.is_none() || previous_scope != context.scope_id {
                state.usage = usage;
            }
            state.updated_at = Some(now_unix_seconds());
        }
        if let Some(alerts) = self.app.try_state::<crate::alerts::UsageAlerts>() {
            alerts
                .observe_for(&self.app, "Codex", &source, &context, &rate_limits)
                .await;
        }
        self.emit_state().await;
        Ok(self.snapshot().await)
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        let mut message = Map::new();
        message.insert("id".into(), Value::from(id));
        message.insert("method".into(), Value::from(method));
        if let Some(params) = params {
            message.insert("params".into(), params);
        }
        if let Err(error) = self.write_json(Value::Object(message)).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        match timeout(Duration::from_secs(15), receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("{method} response channel closed")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!("{method} timed out"))
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut message = Map::new();
        message.insert("method".into(), Value::from(method));
        if let Some(params) = params {
            message.insert("params".into(), params);
        }
        self.write_json(Value::Object(message)).await
    }

    async fn write_json(&self, value: Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        let pipe = stdin.as_mut().ok_or("Codex App Server is not running")?;
        pipe.write_all(&bytes)
            .await
            .map_err(|error| error.to_string())?;
        pipe.flush().await.map_err(|error| error.to_string())
    }

    fn spawn_stdout_reader(&self, stdout: tokio::process::ChildStdout, generation: u64) {
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => match route_line(&line) {
                        Ok(RoutedMessage::Response { id, result }) => {
                            if let Some(sender) = manager.pending.lock().await.remove(&id) {
                                let _ = sender.send(result);
                            }
                        }
                        Ok(RoutedMessage::Notification { method, .. })
                            if method == "account/rateLimits/updated"
                                || method == "account/updated" =>
                        {
                            manager.refresh_after_notification();
                        }
                        Ok(RoutedMessage::Request { id, method }) => {
                            // Answered off the reader: a write that waits on a
                            // full stdin pipe must not stop this loop from
                            // draining the stdout the server is blocked on.
                            let reply_manager = manager.clone();
                            tauri::async_runtime::spawn(async move {
                                let _ = reply_manager
                                    .write_json(unsupported_request_reply(id, &method))
                                    .await;
                            });
                        }
                        Ok(RoutedMessage::Notification { .. } | RoutedMessage::Unexpected) => {}
                        Err(_error) => {
                            #[cfg(debug_assertions)]
                            eprintln!("Codex App Server sent malformed JSON: {_error}");
                        }
                    },
                    Ok(None) => break,
                    Err(_error) => {
                        #[cfg(debug_assertions)]
                        eprintln!("Codex App Server stdout failed: {_error}");
                        break;
                    }
                }
            }
            manager
                .handle_disconnect(generation, "Codex App Server exited unexpectedly")
                .await;
        });
    }

    /// Refreshes after the App Server reported new numbers. Codex sends these
    /// in bursts during heavy use; see `coalesce` for how they are folded.
    fn refresh_after_notification(&self) {
        if !self.notified_refresh.signal() {
            return;
        }
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            manager
                .notified_refresh
                .drain(NOTIFICATION_DEBOUNCE, || async {
                    let _ = manager.refresh_data().await;
                })
                .await;
        });
    }

    fn spawn_stderr_reader(&self, stderr: tokio::process::ChildStderr) {
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(_line)) = lines.next_line().await {
                #[cfg(debug_assertions)]
                eprintln!("codex app-server: {_line}");
            }
        });
    }

    async fn handle_disconnect(&self, generation: u64, message: &str) {
        // Everything happens under the stdin lock, which `start` holds while
        // installing a new process. Checking the generation first and taking
        // the lock afterwards left a gap in which a replacement could start,
        // only to have its pipe cleared, its initialize request failed and
        // its state overwritten with "Disconnected" by this stale reader.
        let mut stdin = self.stdin.lock().await;
        // A reader for a process that `stop_child` already replaced: its
        // requests were failed there, and the pipes now belong to a newer
        // process.
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        *stdin = None;
        self.fail_pending(message).await;
        if self.shutting_down.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut state = self.state.write().await;
            state.connection = ConnectionState::Disconnected;
            state.diagnostic = Some(message.to_owned());
        }
        drop(stdin);
        self.emit_state().await;
    }

    async fn fail_start(&self, message: String) {
        self.set_connection(ConnectionState::Error, Some(message))
            .await;
        self.stop_child().await;
    }

    /// Not signed in (or the chosen profile is unusable): the former account
    /// and its numbers go with it.
    async fn signed_out(&self, message: String) {
        {
            let mut state = self.state.write().await;
            state.connection = ConnectionState::NotAuthenticated;
            state.diagnostic = Some(message);
            state.account = None;
            state.rate_limits = None;
            state.usage = None;
            state.updated_at = None;
        }
        self.emit_state().await;
    }

    async fn set_connection(&self, connection: ConnectionState, diagnostic: Option<String>) {
        {
            let mut state = self.state.write().await;
            state.connection = connection;
            state.diagnostic = diagnostic;
            if connection == ConnectionState::CliNotFound {
                state.account = None;
                state.rate_limits = None;
                state.usage = None;
                state.updated_at = None;
            }
        }
        self.emit_state().await;
    }

    async fn emit_state(&self) {
        let state = self.snapshot().await;
        let _ = self.app.emit("codex://state", state);
        self.update_tray().await;
    }

    pub async fn update_tray(&self) {
        // Both providers share one menu-bar item now, so the tray is repainted
        // from a single coordinator that reads both managers' state.
        crate::tray::refresh_unified_tray(&self.app).await;
    }

    pub(crate) async fn stop_child(&self) {
        // Retire the current generation first, so its reader ignores the
        // pipe closing below instead of racing the next `start`. The child is
        // taken under the same stdin lock as the generation bump, so a
        // `start` that slips in afterwards keeps its own process instead of
        // having it killed here.
        let child = {
            let mut stdin = self.stdin.lock().await;
            self.generation.fetch_add(1, Ordering::SeqCst);
            *stdin = None;
            self.fail_pending("Codex App Server was restarted").await;
            self.child.lock().await.take()
        };
        // Its input is closed above, which ends the App Server (and a
        // launcher such as npm's `codex` takes its own child with it); one
        // that lingers is killed.
        if let Some(mut child) = child {
            if timeout(EXIT_GRACE, child.wait()).await.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    }

    async fn fail_pending(&self, message: &str) {
        let pending = std::mem::take(&mut *self.pending.lock().await);
        for (_, sender) in pending {
            let _ = sender.send(Err(message.to_owned()));
        }
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        self.stop_child().await;
    }
}

enum CodexExecutable {
    Direct(PathBuf),
    /// Run through this login shell, which puts `codex` on PATH.
    #[cfg(target_os = "macos")]
    LoginShell(PathBuf),
}

/// Login shells known to accept `-lc <script>` and to run the three scripts
/// below unchanged. All three were checked with `codex` reachable only through
/// the shell's own login profile (`.zprofile`, `.bash_profile`,
/// `config.fish`). Anything else (tcsh takes `-l` only on its own, nushell has
/// no `command -v`) keeps the zsh lookup UsageBar always made.
#[cfg(any(target_os = "macos", test))]
const LOGIN_SHELLS: [&str; 3] = ["zsh", "bash", "fish"];
/// macOS's default login shell, and the fallback for an unset or unusable
/// `$SHELL`.
#[cfg(any(target_os = "macos", test))]
const DEFAULT_LOGIN_SHELL: &str = "/bin/zsh";
#[cfg(any(target_os = "macos", test))]
const LOGIN_SHELL_LOOKUP: &str = "command -v codex";
#[cfg(any(target_os = "macos", test))]
const LOGIN_SHELL_VERSION: &str = "codex --version >/dev/null 2>&1";
#[cfg(any(target_os = "macos", test))]
const LOGIN_SHELL_EXEC: &str = "exec codex app-server --stdio";
const AUTH_STORE_FILE: &str = "cli_auth_credentials_store=\"file\"";
const PROFILE_ENV_REMOVED: [&str; 3] = ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"];
/// The profile folder arrives as the last argument, never inside the script,
/// and is exported after the login profile ran so a `CODEX_HOME` set there
/// cannot win.
#[cfg(any(target_os = "macos", test))]
const LOGIN_SHELL_PROFILE_EXEC: &str = "CODEX_HOME=\"$1\"; export CODEX_HOME; unset OPENAI_API_KEY CODEX_API_KEY CODEX_ACCESS_TOKEN; exec codex -c 'cli_auth_credentials_store=\"file\"' app-server --stdio";
#[cfg(any(target_os = "macos", test))]
const LOGIN_SHELL_PROFILE_EXEC_FISH: &str = "set -gx CODEX_HOME \"$argv[-1]\"; set -e OPENAI_API_KEY CODEX_API_KEY CODEX_ACCESS_TOKEN; exec codex -c 'cli_auth_credentials_store=\"file\"' app-server --stdio";

#[cfg(any(target_os = "macos", test))]
fn login_shell_profile_exec(shell: &Path) -> &'static str {
    if shell.file_name().and_then(|name| name.to_str()) == Some("fish") {
        LOGIN_SHELL_PROFILE_EXEC_FISH
    } else {
        LOGIN_SHELL_PROFILE_EXEC
    }
}

/// The folder a custom profile points at, after a metadata-only check that it
/// still holds `auth.json`. `Ok(None)` is the default CLI login. The file's
/// contents are never read.
fn codex_profile(source: &ActiveSource) -> Result<Option<PathBuf>, String> {
    match &source.source {
        Source::Default => Ok(None),
        Source::Directory(root) => {
            let signed_in = std::fs::metadata(accounts::marker_path(root, "auth.json"))
                .is_ok_and(|metadata| metadata.is_file());
            if signed_in {
                Ok(Some(root.clone()))
            } else {
                Err(format!(
                    "The Codex profile “{}” has no saved login. Sign in to it with Codex, or choose another profile.",
                    source.label
                ))
            }
        }
        _ => Err(source
            .problem
            .clone()
            .unwrap_or_else(|| "The selected Codex profile is unavailable.".into())),
    }
}

fn account_scope(account: Option<&Value>) -> Option<String> {
    account?.get("scopeId")?.as_str().map(str::to_owned)
}

/// A stable id (or email) and a masked email from `account/read`. Read before
/// the account is sanitized, since sanitizing drops both.
fn codex_context(source: &ActiveSource, result: &Value) -> accounts::AccountContext {
    let account = result.get("account");
    let text = |key: &str| {
        account
            .and_then(|account| account.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 320)
    };
    let email = text("email");
    let stable = ["id", "accountId", "account_id", "userId", "user_id"]
        .iter()
        .find_map(|key| text(key))
        .map(|id| format!("id:{id}"))
        .or_else(|| email.map(|email| format!("email:{}", email.to_ascii_lowercase())));
    accounts::context_from(
        "codex",
        source,
        stable.as_deref(),
        email.and_then(accounts::mask_email),
    )
}

/// The shell whose login profile is asked to find `codex`: the user's own
/// `$SHELL` when it is a supported shell given as an absolute path to an
/// executable file, otherwise `/bin/zsh`. A bash or fish user's PATH lives in
/// that shell's profile, which zsh never reads.
#[cfg(any(target_os = "macos", test))]
fn pick_login_shell(
    shell_env: Option<&std::ffi::OsStr>,
    is_executable: impl Fn(&Path) -> bool,
) -> PathBuf {
    shell_env
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| LOGIN_SHELLS.contains(&name))
        })
        .filter(|path| is_executable(path))
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_LOGIN_SHELL))
}

#[cfg(any(target_os = "macos", all(unix, test)))]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Runs a probe with no terminal attached and reports whether it succeeded
/// within `PROBE_TIMEOUT`. A probe that overruns is killed (kill_on_drop).
async fn probe_succeeds(mut command: Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    matches!(
        timeout(PROBE_TIMEOUT, child.wait()).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn find_codex_cli() -> Result<CodexExecutable, String> {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut candidates = vec![
        std::env::var_os("USAGEBAR_CODEX_PATH").map(PathBuf::from),
        which::which("codex").ok(),
        Some(PathBuf::from("/opt/homebrew/bin/codex")),
        Some(PathBuf::from("/usr/local/bin/codex")),
    ];
    #[cfg(target_os = "windows")]
    {
        if let Some(home) = crate::platform::home_dir() {
            candidates.push(Some(home.join(".local/bin/codex.exe")));
            candidates.push(Some(home.join(".cargo/bin/codex.exe")));
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            candidates.push(Some(PathBuf::from(appdata).join("npm/codex.cmd")));
        }
    }
    for candidate in candidates.into_iter().flatten() {
        if !candidate.exists() {
            continue;
        }
        let mut probe = Command::new(&candidate);
        #[cfg(target_os = "windows")]
        probe.creation_flags(0x08000000);
        probe.arg("--version");
        if probe_succeeds(probe).await {
            return Ok(CodexExecutable::Direct(candidate));
        }
    }
    #[cfg(target_os = "macos")]
    {
        // Apps opened from Finder get launchd's minimal PATH, so a `codex`
        // installed through nvm, asdf or a custom prefix is only reachable
        // through the user's login profile.
        let shell = pick_login_shell(std::env::var_os("SHELL").as_deref(), is_executable_file);
        let mut lookup = Command::new(&shell);
        lookup.args(["-lc", LOGIN_SHELL_LOOKUP]);
        let mut version = Command::new(&shell);
        version.args(["-lc", LOGIN_SHELL_VERSION]);
        if probe_succeeds(lookup).await && probe_succeeds(version).await {
            return Ok(CodexExecutable::LoginShell(shell));
        }
    }
    Err("The official `codex` command could not be executed. Install or repair the Codex CLI, then reconnect.".into())
}

fn sanitize_account(result: &Value, context: &accounts::AccountContext) -> Option<Value> {
    let account = result.get("account")?;
    Some(context.apply(json!({
        "type": account.get("type").cloned().unwrap_or(Value::Null),
        "planType": account.get("planType").cloned().unwrap_or(Value::Null)
    })))
}

fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn pick(shell: Option<&str>, executable: bool) -> PathBuf {
        pick_login_shell(shell.map(OsStr::new), |_| executable)
    }

    #[cfg(unix)]
    #[test]
    fn the_users_own_login_shell_is_used_when_it_is_usable() {
        assert_eq!(pick(Some("/bin/bash"), true), PathBuf::from("/bin/bash"));
        assert_eq!(
            pick(Some("/opt/homebrew/bin/fish"), true),
            PathBuf::from("/opt/homebrew/bin/fish")
        );
        assert_eq!(pick(Some("/bin/zsh"), true), PathBuf::from("/bin/zsh"));
    }

    #[test]
    fn an_unusable_login_shell_falls_back_to_zsh() {
        let zsh = PathBuf::from(DEFAULT_LOGIN_SHELL);
        // Unset, empty, or relative: nothing safe to run.
        assert_eq!(pick(None, true), zsh);
        assert_eq!(pick(Some(""), true), zsh);
        assert_eq!(pick(Some("fish"), true), zsh);
        // Missing or not executable.
        assert_eq!(pick(Some("/usr/local/bin/fish"), false), zsh);
        // Shells that do not take `-lc` or `command -v` as written.
        assert_eq!(pick(Some("/bin/tcsh"), true), zsh);
        assert_eq!(pick(Some("/opt/homebrew/bin/nu"), true), zsh);
        // Only the file name counts, not a directory that happens to match.
        assert_eq!(pick(Some("/opt/bash/bin/elvish"), true), zsh);
    }

    #[cfg(unix)]
    #[test]
    fn only_executable_files_count_as_a_shell() {
        assert!(is_executable_file(Path::new("/bin/sh")));
        let dir = std::env::temp_dir().join(format!("usagebar-shell-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let plain = dir.join("fish");
        std::fs::write(&plain, "").expect("plain file");
        assert!(!is_executable_file(&plain));
        assert!(!is_executable_file(&dir));
        assert!(!is_executable_file(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs the three login-shell scripts through every supported shell that
    /// is installed, with a stand-in `codex` reachable only through that
    /// shell's login profile, the way a Finder-launched app meets it.
    #[cfg(unix)]
    #[test]
    fn login_shell_scripts_work_in_every_supported_shell() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let root = std::env::temp_dir().join(format!("usagebar-login-{}", std::process::id()));
        let home = root.join("home");
        let bin = root.join("bin");
        std::fs::create_dir_all(home.join(".config/fish")).expect("home");
        std::fs::create_dir_all(&bin).expect("bin");
        let codex = bin.join("codex");
        std::fs::write(
            &codex,
            "#!/bin/sh\n\
             [ \"$1\" = --version ] && { echo codex-cli 0.0.0; exit 0; }\n\
             [ \"$1 $2\" = 'app-server --stdio' ] && { read -r line; echo \"got:$line\"; exit 0; }\n\
             exit 3\n",
        )
        .expect("stand-in codex");
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let bin = bin.display();
        let posix_profile = format!("export PATH=\"{bin}:$PATH\"\n");
        std::fs::write(home.join(".zprofile"), &posix_profile).expect("zprofile");
        std::fs::write(home.join(".bash_profile"), &posix_profile).expect("bash_profile");
        std::fs::write(
            home.join(".config/fish/config.fish"),
            format!("set -gx PATH {bin} $PATH\n"),
        )
        .expect("config.fish");

        let login = |shell: &Path, script: &str| {
            let mut command = Command::new(shell);
            command
                .args(["-lc", script])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            command
        };

        let mut tried = 0;
        for name in LOGIN_SHELLS {
            let Ok(shell) = which::which(name) else {
                continue;
            };
            tried += 1;
            let status = |script| login(&shell, script).status().expect("shell runs");
            assert!(status(LOGIN_SHELL_LOOKUP).success(), "{name}: lookup");
            assert!(status(LOGIN_SHELL_VERSION).success(), "{name}: version");

            let mut server = login(&shell, LOGIN_SHELL_EXEC).spawn().expect("spawn");
            server
                .stdin
                .take()
                .expect("stdin")
                .write_all(b"{\"id\":1}\n")
                .expect("write");
            let output = server.wait_with_output().expect("app server");
            assert!(output.status.success(), "{name}: exec");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("got:{\"id\":1}"),
                "{name}: stdin and stdout reach codex"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        // Every Mac and Linux machine has bash, so a silent pass is impossible.
        assert!(tried > 0, "no supported shell was installed");
    }

    fn source(kind: Source) -> ActiveSource {
        ActiveSource {
            id: "custom-1".into(),
            label: "Work".into(),
            source: kind,
            problem: None,
        }
    }

    #[test]
    fn a_custom_profile_needs_auth_json_and_never_falls_back() {
        let dir =
            std::env::temp_dir().join(format!("usagebar-codex-profile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let profile = source(Source::Directory(dir.clone()));
        assert!(codex_profile(&profile).is_err());
        std::fs::write(dir.join("auth.json"), b"{\"secret\":true}").unwrap();
        assert_eq!(codex_profile(&profile), Ok(Some(dir.clone())));
        std::fs::remove_file(dir.join("auth.json")).unwrap();
        assert!(codex_profile(&profile).is_err());
        assert!(codex_profile(&source(Source::Unavailable)).is_err());
        assert_eq!(codex_profile(&source(Source::Default)), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_comes_from_the_account_before_it_is_sanitized() {
        let profile = source(Source::Default);
        let result = json!({ "account": { "type": "chatgpt", "email": "Alice@Example.com", "planType": "pro" } });
        let context = codex_context(&profile, &result);
        let other = codex_context(
            &profile,
            &json!({ "account": { "email": "bob@example.com" } }),
        );
        assert_ne!(context.scope_id, other.scope_id);
        assert_eq!(context.masked_identity.as_deref(), Some("A***@Example.com"));
        let account = sanitize_account(&result, &context).unwrap();
        let text = account.to_string();
        assert!(!text.contains("lice@"));
        assert_eq!(account["planType"], "pro");
        // Case does not split one account into two series.
        let lower = codex_context(
            &profile,
            &json!({ "account": { "email": "alice@example.com" } }),
        );
        assert_eq!(context.scope_id, lower.scope_id);
        // An API-key login names nobody: no scope, so no shared history.
        let anonymous = codex_context(&profile, &json!({ "account": { "type": "apiKey" } }));
        assert!(anonymous.scope_id.is_none());
        assert_eq!(account_scope(Some(&account)), context.scope_id);
    }

    #[cfg(unix)]
    #[test]
    fn the_profile_folder_wins_in_every_login_shell_even_with_odd_characters() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let root =
            std::env::temp_dir().join(format!("usagebar-profile-shell-{}", std::process::id()));
        let home = root.join("home");
        let bin = root.join("bin");
        let profile = root.join("it's $HOME \"x\" `y`");
        std::fs::create_dir_all(home.join(".config/fish")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        let codex = bin.join("codex");
        std::fs::write(
            &codex,
            "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n' \"$CODEX_HOME\" \"$OPENAI_API_KEY\" \"$*\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin_dir = bin.display();
        let posix = format!("export PATH=\"{bin_dir}:$PATH\"\nexport CODEX_HOME=/wrong\nexport OPENAI_API_KEY=leak\n");
        std::fs::write(home.join(".zprofile"), &posix).unwrap();
        std::fs::write(home.join(".bash_profile"), &posix).unwrap();
        std::fs::write(
            home.join(".config/fish/config.fish"),
            format!("set -gx PATH {bin_dir} $PATH\nset -gx CODEX_HOME /wrong\nset -gx OPENAI_API_KEY leak\n"),
        )
        .unwrap();

        let mut tried = 0;
        for name in LOGIN_SHELLS {
            let Ok(shell) = which::which(name) else {
                continue;
            };
            tried += 1;
            let output = Command::new(&shell)
                .args(["-lc", login_shell_profile_exec(&shell), "sh"])
                .arg(&profile)
                .env_clear()
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(
                lines.first().copied(),
                Some(profile.to_str().unwrap()),
                "{name}: {text}"
            );
            assert_eq!(lines.get(1).copied(), Some(""), "{name}: key removed");
            assert_eq!(
                lines.get(2).copied(),
                Some("-c cli_auth_credentials_store=\"file\" app-server --stdio"),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(tried > 0);
    }
}
