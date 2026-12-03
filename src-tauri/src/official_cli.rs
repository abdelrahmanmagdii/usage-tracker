//! Usage reports asked of Claude Code itself, the way T3 Code does it.
//!
//! Claude Code answers a `get_usage` request on its SDK control channel (the
//! request the Agent SDK documents for usage meters) without running a model.
//! UsageBar runs the copy the user installed, so Claude Code makes its own
//! usual request with its own login. UsageBar never reads, sends or renews
//! that login.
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

#[cfg(test)]
mod tests {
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
}
