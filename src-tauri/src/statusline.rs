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

/// UsageBar's own data folder.
pub fn app_data_dir() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join(APP_DIR))
}

/// Folder holding one tool's saved readings.
pub fn data_dir(tool: &str) -> Option<PathBuf> {
    Some(app_data_dir()?.join(format!("{tool}-statusline")))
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

/// The program path as it goes into a status line command: the short (8.3)
/// form on Windows, so a path under `Program Files` needs no quotes (neither
/// PowerShell nor `agy` runs a quoted path), and forward slashes, which keep
/// Git Bash and `sh` from eating Windows backslashes.
pub fn command_path(exe: &Path) -> String {
    short_path(exe).to_string_lossy().replace('\\', "/")
}

#[cfg(target_os = "windows")]
fn short_path(path: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buffer` holds `buffer.len()` units.
    let len =
        unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if len == 0 || len as usize >= buffer.len() {
        return path.to_path_buf();
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len as usize]))
}

#[cfg(not(target_os = "windows"))]
fn short_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Why UsageBar's program must not go into a status line from where it runs
/// now, if it must not. On macOS an app opened from Downloads runs from a
/// random read-only copy (App Translocation) that is gone after a restart, and
/// one opened from a disk image is gone once the image is ejected; either
/// would leave the tool's status line pointing at a missing program.
pub fn install_location_problem(exe: &Path) -> Option<String> {
    let path = exe.to_string_lossy();
    let moving_target = cfg!(target_os = "macos")
        && (path.contains("/AppTranslocation/") || path.starts_with("/Volumes/"));
    moving_target.then(|| {
        "UsageBar is running from a temporary location (a download or a disk image). Move UsageBar to the Applications folder, open it from there, then click Connect.".to_owned()
    })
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
/// atomically so the tool never reads a half-written one. A settings file that
/// is a symlink (a dotfiles checkout, say) is written through: the file it
/// points at changes and the link stays.
pub fn write_settings(path: &Path, settings: &Value) -> Result<(), String> {
    let backup = path.with_extension("json.usagebar-backup");
    if path.exists() && !backup.exists() {
        std::fs::copy(path, &backup).map_err(|error| error.to_string())?;
    }
    let resolved;
    let path = if path.is_symlink() {
        resolved = std::fs::canonicalize(path).map_err(|error| {
            format!("its symlink points at a file that cannot be opened ({error})")
        })?;
        resolved.as_path()
    } else {
        path
    };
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

    #[cfg(unix)]
    #[test]
    fn a_symlinked_settings_file_keeps_its_link() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("dotfiles").join("settings.json");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "{\"theme\":\"dark\"}").unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_settings(&link, &json!({ "theme": "dark", "statusLine": {} })).unwrap();
        assert!(link.is_symlink());
        assert_eq!(
            read_settings(&real).unwrap(),
            json!({ "theme": "dark", "statusLine": {} })
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("settings.json.usagebar-backup")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
    }

    #[test]
    fn temporary_app_locations_are_refused_on_macos() {
        let translocated = Path::new(
            "/private/var/folders/x/AppTranslocation/ABC/d/UsageBar.app/Contents/MacOS/usagebar",
        );
        let mounted = Path::new("/Volumes/UsageBar/UsageBar.app/Contents/MacOS/usagebar");
        let installed = Path::new("/Applications/UsageBar.app/Contents/MacOS/usagebar");
        assert_eq!(
            install_location_problem(translocated).is_some(),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            install_location_problem(mounted).is_some(),
            cfg!(target_os = "macos")
        );
        assert!(install_location_problem(installed).is_none());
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
