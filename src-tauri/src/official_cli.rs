//! Usage reports asked of the tools' own programs, the way T3 Code does it.
//!
//! Claude Code answers a `get_usage` control request in stream-json mode (the
//! same one T3 Code sends) without running a model. The public Agent SDK
//! reference documents the usage report this returns but does not name the
//! request itself, so it may change without notice. The Antigravity CLI (1.5.22 and later) has `agy usage --json`, Google's
//! read-only quota command that starts no conversation. The Devin CLI
//! refreshes the account status it saves when its Agent Client Protocol
//! server is sent `initialize`, which opens no session. UsageBar runs the
//! copies the user installed, so each tool makes its own usual request with
//! its own login. UsageBar never reads, sends or renews those logins.
//!
//! Each run is bounded: no prompt is ever sent, a timeout kills the process,
//! and output is capped.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// T3 Code's deadline: native Claude Code can start slowly on Windows.
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(25);
/// T3 Code's deadline for `agy usage`: each `agy` start unpacks its bundle.
const AGY_TIMEOUT: Duration = Duration::from_secs(30);
const AGY_MAX_ERROR_BYTES: u64 = 16 << 10;
/// The first Antigravity CLI with `agy usage`.
pub const AGY_USAGE_MIN_VERSION: &str = "1.5.22";
/// Variables that would point `agy` at an API key, a Cloud project or another
/// config folder instead of the user's own sign-in, or make it update itself
/// (the list T3 Code removes before `agy usage`).
const AGY_REMOVED_VARIABLES: [&str; 18] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "GEMINI_HOME",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];
const MAX_OUTPUT_BYTES: usize = 4 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How UsageBar names itself to Claude Code, the way T3 Code does
/// (`t3-code`): the usage request says which program asked for it.
const CLAUDE_ENTRYPOINT: &str = "usagebar";
/// Variables a Claude Code session exports to the programs it starts. A
/// `claude` started with them would act as part of that session (its id,
/// messaging socket and token), so they are removed, as T3 Code does.
const CLAUDE_HOST_SESSION_VARIABLES: [&str; 12] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];
/// Windows launcher scripts. They need a shell, which would re-parse the
/// arguments, so the program they forward to is run instead.
const WINDOWS_SHIM_EXTENSIONS: [&str; 3] = ["cmd", "bat", "ps1"];
/// Where npm and WinGet keep the real `claude.exe`, relative to the folder of
/// the launcher script on PATH (the same list T3 Code checks).
const CLAUDE_SHIM_TARGETS: [&[&str]; 2] = [
    &[
        "node_modules",
        "@anthropic-ai",
        "claude-code",
        "bin",
        "claude.exe",
    ],
    &[
        "..",
        "Packages",
        "Anthropic.ClaudeCode_Microsoft.Winget.Source_8wekyb3d8bbwe",
        "claude.exe",
    ],
];

/// How often a tool's own program may be asked for usage.
pub struct CheckPace {
    /// Spacing between background checks.
    pub every: u64,
    /// The longest spacing failures back off to.
    pub max: u64,
    /// A Retry or Connect click may check again this soon.
    pub user_min: u64,
    /// While the status line reports live, a check this recent is enough.
    pub while_live: u64,
}

/// Whether a usage check is due: the steady pace (backing off after
/// failures), sooner on a click, and rarer while the status line reports live.
pub fn check_due(
    pace: &CheckPace,
    last_attempt: u64,
    failures: u32,
    last_reading_at: Option<u64>,
    now: u64,
    user: bool,
    statusline_at: Option<u64>,
) -> bool {
    let spacing = if user {
        pace.user_min
    } else if failures == 0 {
        pace.every
    } else {
        pace.every
            .saturating_mul(1 << failures.min(4))
            .min(pace.max)
    };
    if last_attempt != 0 && now.saturating_sub(last_attempt) < spacing {
        return false;
    }
    let live =
        statusline_at.is_some_and(|at| now.saturating_sub(at) < crate::registry::STALE_AFTER_SECS);
    let recent = last_reading_at.is_some_and(|at| now.saturating_sub(at) < pace.while_live);
    user || !(live && recent)
}

/// Where a tool's program is installed. Apps opened from Finder get launchd's
/// minimal PATH, so the usual install folders are checked by name too. On
/// Windows a launcher script (npm's or WinGet's `claude.cmd`) is followed to
/// the program it starts, and skipped when that cannot be found.
pub fn find(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(target_os = "windows") {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    let mut candidates: Vec<PathBuf> = which::which(name).ok().into_iter().collect();
    if let Some(home) = crate::platform::home_dir() {
        candidates.push(home.join(".local").join("bin").join(&exe));
        if name == "claude" {
            candidates.push(home.join(".claude").join("local").join(&exe));
        }
    }
    if cfg!(not(target_os = "windows")) {
        candidates.push(Path::new("/opt/homebrew/bin").join(&exe));
        candidates.push(Path::new("/usr/local/bin").join(&exe));
    }
    if cfg!(target_os = "windows") {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            candidates.push(
                PathBuf::from(appdata)
                    .join("npm")
                    .join(format!("{name}.cmd")),
            );
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let links = PathBuf::from(local)
                .join("Microsoft")
                .join("WinGet")
                .join("Links");
            candidates.push(links.join(&exe));
            candidates.push(links.join(format!("{name}.cmd")));
        }
    }
    candidates
        .into_iter()
        .filter(|path| path.is_file())
        .find_map(|path| runnable(path, |candidate| candidate.is_file()))
}

/// The program to start for `path`: itself, or for a Windows launcher script
/// the `claude.exe` it forwards to.
fn runnable(path: PathBuf, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let shim = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            WINDOWS_SHIM_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        });
    if !shim {
        return Some(path);
    }
    let dir = path.parent()?;
    CLAUDE_SHIM_TARGETS
        .iter()
        .map(|segments| {
            segments
                .iter()
                .fold(dir.to_path_buf(), |path, part| path.join(part))
        })
        .find(|candidate| is_file(candidate))
}

fn hidden(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(target_os = "windows"))]
    let _ = CREATE_NO_WINDOW;
    command
}

/// What Claude Code reported.
#[derive(Debug, Clone)]
pub struct ClaudeUsage {
    /// The `rate_limits` object, the same shape as Claude's usage endpoint.
    pub rate_limits: Value,
    /// `pro`, `max`, `team`, `enterprise`.
    pub plan: Option<String>,
    /// The signed-in account, when Claude Code names it.
    pub email: Option<String>,
}

/// Asks the user's Claude Code for plan usage over its SDK control channel,
/// the way T3 Code's capabilities probe does. Only `initialize` and
/// `get_usage` are sent, never a user message, so no model runs. The user's
/// own settings apply (so the same account answers), but hooks, MCP servers,
/// tools and the session transcript are switched off for this process.
pub async fn claude_usage(
    exe: &Path,
    config_dir: Option<&Path>,
    work_dir: &Path,
) -> Result<ClaudeUsage, String> {
    std::fs::create_dir_all(work_dir).map_err(|error| error.to_string())?;
    let mut command = hidden(exe);
    command
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--settings",
            r#"{"disableAllHooks":true}"#,
            "--setting-sources",
            "user,project,local",
            "--tools",
            "",
        ])
        .current_dir(work_dir)
        .stdin(Stdio::piped())
        .env("CLAUDE_CODE_ENTRYPOINT", CLAUDE_ENTRYPOINT)
        // A mise shim for a missing tool would download it on every check.
        .env("MISE_OFFLINE", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
        .env("CLAUDE_CODE_AUTO_CONNECT_IDE", "0")
        .env("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1");
    for name in CLAUDE_HOST_SESSION_VARIABLES {
        command.env_remove(name);
    }
    if let Some(dir) = config_dir {
        // Never HOME: that would hide the macOS Keychain login.
        command.env("CLAUDE_CONFIG_DIR", dir);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("Claude Code could not be started: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("Claude Code has no input pipe")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Claude Code has no output pipe")?;

    let requests = [
        json!({ "type": "control_request", "request_id": "usagebar-init", "request": { "subtype": "initialize" } }),
        json!({ "type": "control_request", "request_id": "usagebar-usage", "request": { "subtype": "get_usage", "skip_behaviors": true } }),
    ]
    .map(|request| request.to_string() + "\n")
    .concat();

    let exchange = async {
        stdin
            .write_all(requests.as_bytes())
            .await
            .map_err(|error| format!("Claude Code did not accept the request: {error}"))?;
        stdin.flush().await.map_err(|error| error.to_string())?;
        let mut lines = BufReader::new(stdout.take(MAX_OUTPUT_BYTES as u64)).lines();
        let mut account = None;
        while let Some(line) = lines.next_line().await.map_err(|error| error.to_string())? {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(found) = init_account(&message) {
                account = Some(found);
            }
            if let Some(answer) = usage_answer(&message) {
                return with_account(answer, account.as_ref());
            }
        }
        Err("Claude Code stopped before reporting usage".to_owned())
    };
    let result = tokio::time::timeout(CLAUDE_TIMEOUT, exchange)
        .await
        .unwrap_or_else(|_| Err("Claude Code did not report usage in time".to_owned()));
    // Closing stdin ends the session; a process that lingers is killed.
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    result
}

/// The `account` from Claude Code's `initialize` answer, if `message` is it.
fn init_account(message: &Value) -> Option<Value> {
    let response = message
        .get("response")
        .filter(|_| message.get("type").and_then(Value::as_str) == Some("control_response"))?;
    if response.get("request_id").and_then(Value::as_str) != Some("usagebar-init") {
        return None;
    }
    Some(
        response
            .pointer("/response/account")
            .cloned()
            .unwrap_or(Value::Null),
    )
}

/// Adds the signed-in account to a usage answer. As in T3 Code, only a
/// `tokenSource` of `none` (with no API key or account) means signed out.
fn with_account(
    answer: Result<ClaudeUsage, String>,
    account: Option<&Value>,
) -> Result<ClaudeUsage, String> {
    let text = |key: &str| {
        account
            .and_then(|account| account.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let email = text("email").map(str::to_owned);
    let signed_out = text("tokenSource") == Some("none")
        && text("apiKeySource").is_none_or(|source| source == "none")
        && email.is_none()
        && text("subscriptionType").is_none();
    match answer {
        Err(_) if signed_out => {
            Err("Claude Code is not signed in. Run claude and sign in, then click Retry".to_owned())
        }
        Err(error) => Err(error),
        Ok(usage) => Ok(ClaudeUsage { email, ..usage }),
    }
}

/// The `get_usage` answer in one line of Claude Code's output, if it is one.
fn usage_answer(message: &Value) -> Option<Result<ClaudeUsage, String>> {
    if message.get("type").and_then(Value::as_str) != Some("control_response") {
        return None;
    }
    let response = message.get("response")?;
    if response.get("request_id").and_then(Value::as_str) != Some("usagebar-usage") {
        return None;
    }
    if response.get("subtype").and_then(Value::as_str) != Some("success") {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Some(Err(format!("Claude Code could not report usage: {error}")));
    }
    let body = response.get("response").unwrap_or(&Value::Null);
    let plan = body
        .get("subscription_type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let rate_limits = body.get("rate_limits").filter(|limits| limits.is_object());
    Some(match rate_limits {
        Some(limits) if body.get("rate_limits_available") != Some(&Value::Bool(false)) => {
            Ok(ClaudeUsage {
                rate_limits: limits.clone(),
                plan,
                email: None,
            })
        }
        _ => Err("Claude Code reports no plan limits for this login (an API key, Bedrock or Vertex login has none)".to_owned()),
    })
}

/// How long the Devin CLI gets to refresh its saved status. It took about a
/// second when checked; a slow start or network gets the rest.
const DEVIN_REFRESH_WAIT: Duration = Duration::from_secs(10);

/// The one request sent to `devin acp`: the Agent Client Protocol handshake.
/// It opens no session and sends no prompt.
fn devin_initialize_request() -> String {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false
            },
            "clientInfo": {
                "name": "usagebar",
                "title": "UsageBar",
                "version": env!("CARGO_PKG_VERSION")
            }
        }
    })
    .to_string()
        + "\n"
}

/// Starts the user's own `devin acp` (Devin's Agent Client Protocol server)
/// and sends only `initialize`, which makes the CLI refresh the account
/// status it saves. Waits until `saved()` says a newer file is there, the CLI
/// exits, or `DEVIN_REFRESH_WAIT` passes; then closes its input, which ends
/// it, and kills it if it lingers. Nothing it says is read or answered. If
/// UsageBar quits meanwhile, the closed pipe ends the CLI too.
pub async fn devin_refresh(
    exe: &Path,
    work_dir: &Path,
    saved: impl Fn() -> bool,
) -> Result<(), String> {
    std::fs::create_dir_all(work_dir).map_err(|error| error.to_string())?;
    let mut command = hidden(exe);
    command
        .args(["acp", "--process-model", "in-process"])
        .current_dir(work_dir)
        .stdin(Stdio::piped())
        // A mise shim for a missing tool would download it on every check.
        .env("MISE_OFFLINE", "1");
    let mut child = command
        .spawn()
        .map_err(|_| "The Devin CLI could not be started".to_owned())?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or("The Devin CLI has no input pipe")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("The Devin CLI has no output pipe")?;

    let wait = async {
        stdin
            .write_all(devin_initialize_request().as_bytes())
            .await
            .map_err(|_| "The Devin CLI did not accept the request".to_owned())?;
        stdin.flush().await.map_err(|error| error.to_string())?;
        let deadline = tokio::time::Instant::now() + DEVIN_REFRESH_WAIT;
        while !saved() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(())
    };
    // Read and dropped, so the CLI never blocks on a full pipe.
    let mut sink = tokio::io::sink();
    let drain = tokio::io::copy(&mut stdout, &mut sink);
    let result = tokio::select! {
        result = wait => result,
        // The CLI exited on its own.
        _ = drain => Ok(()),
    };
    drop(stdin);
    drop(stdout);
    if tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    result
}

/// The `agy` command, without variables that would switch it to another
/// login or let it update itself.
fn agy_command(exe: &Path) -> Command {
    let mut command = hidden(exe);
    for name in AGY_REMOVED_VARIABLES {
        command.env_remove(name);
    }
    command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    command
}

/// Whether the installed `agy` has the `usage` command, from `agy --version`.
/// `None` when the version cannot be read. Older versions are never given
/// `usage`, so it cannot be taken for anything else.
pub async fn agy_has_usage(exe: &Path) -> Option<bool> {
    let mut command = agy_command(exe);
    command.arg("--version");
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.split_whitespace().find_map(parse_version)?;
    Some(version >= parse_version(AGY_USAGE_MIN_VERSION)?)
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.trim_start_matches('v').split('.');
    let mut next = || -> Option<u64> { parts.next()?.parse().ok() };
    Some((next()?, next()?, next()?))
}

/// Asks the user's own `agy` for the account quota with `agy usage --json`,
/// as T3 Code does: the command Google added to read quota without starting
/// a conversation. Returns the reported `{ "groups": [...] }`.
pub async fn agy_usage(exe: &Path, work_dir: &Path) -> Result<Value, String> {
    std::fs::create_dir_all(work_dir).map_err(|error| error.to_string())?;
    let mut command = agy_command(exe);
    command
        .args(["usage", "--json"])
        .current_dir(work_dir)
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("The Antigravity CLI could not be started: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("The Antigravity CLI has no output pipe")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("The Antigravity CLI has no error pipe")?;
    let run = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut stdout = stdout.take(MAX_OUTPUT_BYTES as u64);
        let mut stderr = stderr.take(AGY_MAX_ERROR_BYTES);
        let (read, _) = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err),);
        read.map_err(|error| error.to_string())?;
        let status = child.wait().await.map_err(|error| error.to_string())?;
        Ok::<_, String>((status, out, err))
    };
    let result = tokio::time::timeout(AGY_TIMEOUT, run).await;
    let (status, out, err) = match result {
        Ok(done) => done?,
        Err(_) => {
            let _ = child.kill().await;
            return Err("The Antigravity CLI did not report its quota in time".to_owned());
        }
    };
    agy_usage_answer(
        status.success().then_some(()).ok_or(status.code()),
        &out,
        &err,
    )
}

/// The quota groups in `agy usage --json` output, or why there are none. Only
/// the exit code is ever repeated, never the CLI's own output.
fn agy_usage_answer(
    exit: Result<(), Option<i32>>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Value, String> {
    if let Err(code) = exit {
        let error = String::from_utf8_lossy(stderr).to_ascii_lowercase();
        return Err(if error.contains("please sign in") {
            "The Antigravity CLI is not signed in. Run agy and sign in with Google, then click Retry".to_owned()
        } else if error.contains("unexpected argument \"usage\"") {
            format!("This Antigravity CLI cannot report quota. Update it to {AGY_USAGE_MIN_VERSION} or newer with `agy update`, then click Retry")
        } else {
            format!(
                "The Antigravity CLI could not report its quota (exit code {})",
                code.map(|code| code.to_string())
                    .unwrap_or_else(|| "none".into())
            )
        });
    }
    let parsed: Value = serde_json::from_slice(stdout)
        .map_err(|_| "The Antigravity CLI's quota report could not be read".to_owned())?;
    let data = parsed
        .get("command")
        .filter(|command| command.get("name").and_then(Value::as_str) == Some("usage"))
        .and_then(|command| command.get("data"));
    match data {
        Some(data)
            if parsed.get("status").and_then(Value::as_str) == Some("SUCCESS")
                && data.get("groups").is_some_and(Value::is_array) =>
        {
            Ok(data.clone())
        }
        _ => Err("The Antigravity CLI did not report any quota".to_owned()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn windows_launcher_scripts_are_followed_to_the_real_program() {
        let npm = PathBuf::from("npm").join("claude.cmd");
        let npm_exe = PathBuf::from("npm")
            .join("node_modules")
            .join("@anthropic-ai")
            .join("claude-code")
            .join("bin")
            .join("claude.exe");
        let found = npm_exe.clone();
        assert_eq!(
            runnable(npm.clone(), move |path| path == found),
            Some(npm_exe)
        );
        let winget = PathBuf::from("Links").join("claude.CMD");
        let winget_exe = PathBuf::from("Links")
            .join("..")
            .join("Packages")
            .join("Anthropic.ClaudeCode_Microsoft.Winget.Source_8wekyb3d8bbwe")
            .join("claude.exe");
        let found = winget_exe.clone();
        assert_eq!(
            runnable(winget, move |path| path == found),
            Some(winget_exe)
        );
        // A script whose program is missing is skipped, never run through a shell.
        assert_eq!(runnable(npm, |_| false), None);
        // A real program is used as is.
        let native = PathBuf::from("bin").join("claude.exe");
        assert_eq!(runnable(native.clone(), |_| false), Some(native));
    }

    #[test]
    fn a_signed_out_claude_is_reported_as_such() {
        let signed_out = json!({ "tokenSource": "none", "apiKeySource": "none" });
        let error = with_account(Err("no limits".into()), Some(&signed_out)).unwrap_err();
        assert!(error.contains("not signed in"));
        let signed_in = json!({ "tokenSource": "claude.ai", "email": "a@b.c", "subscriptionType": "Claude Pro" });
        assert_eq!(
            with_account(Err("no limits".into()), Some(&signed_in)).unwrap_err(),
            "no limits"
        );
        let usage = ClaudeUsage {
            rate_limits: json!({}),
            plan: Some("pro".into()),
            email: None,
        };
        assert_eq!(
            with_account(Ok(usage), Some(&signed_in))
                .unwrap()
                .email
                .as_deref(),
            Some("a@b.c")
        );
    }

    #[test]
    fn only_the_usage_answer_is_taken_from_claude_output() {
        let other = json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "usagebar-init", "response": {} } });
        assert!(usage_answer(&other).is_none());
        assert!(usage_answer(&json!({ "type": "system" })).is_none());

        let ok = json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "usagebar-usage", "response": {
            "subscription_type": "pro",
            "rate_limits_available": true,
            "rate_limits": { "five_hour": { "utilization": 17, "resets_at": "2026-11-30T23:20:00Z" } }
        } } });
        let usage = usage_answer(&ok).unwrap().unwrap();
        assert_eq!(usage.plan.as_deref(), Some("pro"));
        assert_eq!(usage.rate_limits["five_hour"]["utilization"], 17);

        let api_key = json!({ "type": "control_response", "response": { "subtype": "success", "request_id": "usagebar-usage", "response": {
            "subscription_type": null, "rate_limits_available": false, "rate_limits": null
        } } });
        assert!(usage_answer(&api_key).unwrap().is_err());

        let error = json!({ "type": "control_response", "response": { "subtype": "error", "request_id": "usagebar-usage", "error": "not logged in" } });
        assert!(usage_answer(&error)
            .unwrap()
            .unwrap_err()
            .contains("not logged in"));
    }

    /// `agy usage --json` output recorded from Antigravity CLI 1.5.22 (by T3 Code).
    pub(crate) fn agy_usage_output() -> Value {
        json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "response": "",
            "command": { "name": "usage", "data": { "groups": [
                { "name": "Gemini Models", "buckets": [
                    { "id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                      "remaining_fraction": 0.4327886402606964, "reset_time": "2026-12-08T06:54:52Z" },
                    { "id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                      "remaining_fraction": 0, "reset_time": "2026-12-02T20:37:12Z" }
                ] },
                { "name": "Claude and GPT models", "buckets": [
                    { "id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                      "remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z" }
                ] }
            ] } }
        })
    }

    #[test]
    fn only_the_quota_groups_are_taken_from_agy_output() {
        let out = agy_usage_output().to_string();
        let data = agy_usage_answer(Ok(()), out.as_bytes(), b"").unwrap();
        assert_eq!(data["groups"].as_array().unwrap().len(), 2);

        let empty = json!({ "status": "SUCCESS", "command": { "name": "usage", "data": {} } });
        assert!(agy_usage_answer(Ok(()), empty.to_string().as_bytes(), b"").is_err());
        assert!(agy_usage_answer(Ok(()), b"not json", b"").is_err());
    }

    #[test]
    fn agy_failures_say_what_to_do_without_repeating_its_output() {
        let signed_out =
            agy_usage_answer(Err(Some(1)), b"", b"Error: Please sign in first").unwrap_err();
        assert!(signed_out.contains("not signed in"));
        let old = agy_usage_answer(
            Err(Some(2)),
            b"",
            b"error: unexpected argument \"usage\" found",
        )
        .unwrap_err();
        assert!(old.contains("agy update"));
        let other = agy_usage_answer(Err(Some(1)), b"", b"secret details").unwrap_err();
        assert!(other.contains("exit code 1"));
        assert!(!other.contains("secret"));
    }

    #[test]
    fn agy_versions_compare_numerically() {
        let min = parse_version(AGY_USAGE_MIN_VERSION).unwrap();
        assert!(parse_version("1.5.13").unwrap() < min);
        assert!(parse_version("1.5.22").unwrap() >= min);
        assert!(parse_version("v1.10.0").unwrap() > min);
        assert_eq!(parse_version("agy"), None);
    }

    /// Asks the real installed `agy` once. Run with
    /// `cargo test live_ -- --ignored` with agy 1.5.22 or newer signed in.
    #[tokio::test]
    #[ignore = "runs the installed agy"]
    async fn live_agy_reports_quota() {
        let exe = find("agy").expect("agy installed");
        assert_eq!(agy_has_usage(&exe).await, Some(true));
        let work = tempfile::tempdir().unwrap();
        let data = agy_usage(&exe, work.path()).await.unwrap();
        assert!(!data["groups"].as_array().unwrap().is_empty());
    }

    /// Asks the real installed `claude` once. Run with
    /// `cargo test live_ -- --ignored` on a signed-in machine.
    #[tokio::test]
    #[ignore = "runs the installed claude"]
    async fn live_claude_reports_usage_without_a_prompt() {
        let exe = find("claude").expect("claude installed");
        let work = tempfile::tempdir().unwrap();
        let usage = claude_usage(&exe, None, work.path()).await.unwrap();
        assert!(usage.rate_limits.get("five_hour").is_some());
        assert!(usage.plan.is_some());
        assert!(usage.email.is_some());
    }

    #[test]
    fn devin_is_sent_only_the_initialize_handshake() {
        let request = devin_initialize_request();
        assert!(request.ends_with('\n'));
        assert_eq!(request.lines().count(), 1);
        let value: Value = serde_json::from_str(request.trim()).unwrap();
        assert_eq!(value["method"], "initialize");
        assert_eq!(value["params"]["clientInfo"]["name"], "usagebar");
        assert_eq!(value["params"]["clientCapabilities"]["terminal"], false);
        assert!(!request.contains("session"));
    }
}
