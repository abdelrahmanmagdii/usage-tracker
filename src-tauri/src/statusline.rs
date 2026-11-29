//! Shared plumbing for meters fed by a tool's own status line command (Claude
//! Code, Antigravity CLI). The tool runs the UsageBar executable with its
//! status JSON on stdin; UsageBar saves only the quota part to its data folder,
//! and the meter reads that file. No login is read and nothing is sent.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Map, Value};

/// Must match `identifier` in tauri.conf.json. The status line process runs
/// without Tauri, so both sides derive the folder from `dirs` directly.
const APP_DIR: &str = "com.abdelrahmanamer.usagebar";
const MAX_STDIN_BYTES: u64 = 1 << 20;

/// Runs the status line handler when `args` (without the program name) start
/// with one of the status line flags; otherwise the app starts as usual.
pub fn main(args: &[String]) -> Option<i32> {
    let (flag, rest) = args.split_first()?;
    match flag.as_str() {
        crate::claude::STATUSLINE_FLAG => Some(crate::claude::statusline_main(rest)),
        crate::antigravity::STATUSLINE_FLAG => Some(crate::antigravity::statusline_main(rest)),
        _ => None,
    }
}

/// Folder holding one tool's saved readings.
pub fn data_dir(tool: &str) -> Option<PathBuf> {
    Some(
        dirs::data_dir()?
            .join(APP_DIR)
            .join(format!("{tool}-statusline")),
    )
}

/// Where the status line process saves one profile's quota.
pub fn snapshot_path(tool: &str, profile: &str) -> Option<PathBuf> {
    valid_profile(profile).then_some(())?;
    Some(data_dir(tool)?.join(format!("{profile}.json")))
}

/// Profile ids come from the command line, so they may only name a file.
pub fn valid_profile(profile: &str) -> bool {
    (1..=64).contains(&profile.len())
        && profile
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The program path as it goes into a status line command. Forward slashes
/// keep Git Bash and `sh` from eating Windows backslashes.
pub fn command_path(exe: &Path) -> String {
    exe.to_string_lossy().replace('\\', "/")
}

/// Whether `command` is another, still installed UsageBar writing the same
/// profile as `ours`, so two copies (a dev build, say) do not keep rewriting
/// the settings file back and forth.
pub fn other_copy_alive(command: &str, ours: &str, flag: &str) -> bool {
    let flag = format!(" {flag} ");
    let (Some((exe, rest)), Some((_, profile))) =
        (command.split_once(&flag), ours.split_once(&flag))
    else {
        return false;
    };
    rest.split(' ').next() == Some(profile) && Path::new(exe.trim_matches('"')).is_file()
}

pub fn statusline_command(settings: &Value) -> Option<&str> {
    settings
        .pointer("/statusLine/command")
        .and_then(Value::as_str)
}

pub fn read_settings(path: &Path) -> Result<Value, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(error) => return Err(error.to_string()),
    };
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err("it is not a JSON object".into()),
        Err(error) => Err(format!("it is not valid JSON ({error})")),
    }
}

/// Saves a one-time copy of the user's settings, then replaces the file
/// atomically so the tool never reads a half-written one.
pub fn write_settings(path: &Path, settings: &Value) -> Result<(), String> {
    let backup = path.with_extension("json.usagebar-backup");
    if path.exists() && !backup.exists() {
        std::fs::copy(path, &backup).map_err(|error| error.to_string())?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|error| error.to_string())? + "\n";
    write_atomically(path, text.as_bytes()).map_err(|error| error.to_string())
}

/// The `statusLine` object of `settings`, created (or replaced, when it is not
/// an object) as needed.
pub fn statusline_entry(settings: &mut Value) -> Result<&mut Value, String> {
    let root = settings.as_object_mut().ok_or("it is not a JSON object")?;
    let line = root.entry("statusLine").or_insert_with(|| json!({}));
    if !line.is_object() {
        *line = json!({});
    }
    Ok(line)
}

pub fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // The pid keeps two status line processes from sharing a temp file.
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

pub fn read_stdin() -> Vec<u8> {
    use std::io::Read;
    let mut input = Vec::new();
    let _ = std::io::stdin()
        .take(MAX_STDIN_BYTES)
        .read_to_end(&mut input);
    input
}

/// Saves `quota` with `extra` fields. Tools drop a window from their JSON once
/// it resets, so windows missing from this report keep their last reading,
/// and the meter shows them as reset.
pub fn save_snapshot(
    path: &Path,
    quota: &Value,
    extra: Map<String, Value>,
    now: u64,
) -> std::io::Result<()> {
    let mut merged = read_snapshot(path)
        .and_then(|saved| saved.get("quota").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    if let Some(fresh) = quota.as_object() {
        merged.extend(fresh.clone());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut snapshot = extra;
    snapshot.insert("savedAt".into(), json!(now));
    snapshot.insert("quota".into(), Value::Object(merged));
    write_atomically(path, Value::Object(snapshot).to_string().as_bytes())
}

pub fn read_snapshot(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn modified_millis(path: &Path) -> Option<u128> {
    Some(
        std::fs::metadata(path)
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_may_only_name_a_file() {
        assert!(valid_profile("custom-ab12"));
        for bad in ["", "../x", "a/b", "a b", &"x".repeat(65)] {
            assert!(!valid_profile(bad));
            assert!(snapshot_path("claude", bad).is_none());
        }
    }

    #[test]
    fn missing_windows_keep_their_last_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested").join("default.json");
        save_snapshot(&path, &json!({ "a": 1, "b": 2 }), Map::new(), 5).unwrap();
        let mut extra = Map::new();
        extra.insert("plan".into(), json!("Pro"));
        save_snapshot(&path, &json!({ "b": 3 }), extra, 9).unwrap();
        assert_eq!(
            read_snapshot(&path).unwrap(),
            json!({ "plan": "Pro", "savedAt": 9, "quota": { "a": 1, "b": 3 } })
        );
    }

    #[test]
    fn unreadable_settings_are_reported_not_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        assert_eq!(read_settings(&path).unwrap(), json!({}));
        std::fs::write(&path, "{ // comment\n}").unwrap();
        assert!(read_settings(&path).is_err());
        std::fs::write(&path, "[]").unwrap();
        assert!(read_settings(&path).is_err());
    }
}
