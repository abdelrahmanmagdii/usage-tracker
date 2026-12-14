//! OpenCode Go usage provider.
//!
//! OpenCode Go is the subscription plan with 5-hour / weekly / monthly quota
//! windows. The documented endpoint is `GET /inference/go/v1/usage`,
//! authenticated with the API key OpenCode already stores in `auth.json`. Zen (prepaid balance)
//! is intentionally not tracked — it has no comparable quota API.
//!
//! Access is read-only: the key is never written or sent anywhere except
//! `opencode.ai`.

use serde_json::Value;

use crate::accounts::{self, ActiveSource, Source};
use crate::meter_core::{Fetch, Outcome, PolledMeter, Usage};
use crate::provider::{
    finite_f64, http_client, parse_reset_timestamp, rate_limits_map, window_snapshot, ProviderState,
};
use crate::registry::Provider;

const USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
/// Catalog ids OpenCode uses for the Go subscription in `auth.json`.
const GO_PROVIDER_IDS: &[&str] = &["opencode-go", "opencode.go"];

pub type OpenCodeManager = PolledMeter<OpenCodeFetch>;

pub struct OpenCodeFetch {
    client: reqwest::Client,
}

impl Default for OpenCodeFetch {
    fn default() -> Self {
        Self {
            client: http_client(),
        }
    }
}

impl Fetch for OpenCodeFetch {
    const PROVIDER: Provider = Provider::OpenCode;
    const PROFILE_NAME: &'static str = "OpenCode";

    fn initial_state() -> ProviderState {
        crate::demo::initial_opencode()
    }

    async fn fetch(&self, source: &ActiveSource, _user: bool) -> Outcome {
        let missing_login = match source.source {
            Source::Default => "No OpenCode Go login was found on this computer".to_owned(),
            _ => format!("No OpenCode Go login was found for “{}”.", source.label),
        };
        let key = match load_go_key(&source.source).await {
            CredentialRead::Found(key) => key,
            CredentialRead::Absent => return Outcome::Missing(missing_login),
            CredentialRead::Unavailable(message) => {
                return Outcome::Unreadable {
                    message,
                    hide_with: Some(missing_login),
                }
            }
        };

        let response = match self.client.get(USAGE_URL).bearer_auth(&key).send().await {
            Ok(response) => response,
            Err(error) => {
                return Outcome::Failed(format!("OpenCode Go usage request failed: {error}"))
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Outcome::SignedOut("OpenCode rejected the stored Go key. Sign in again with `/connect` and choose OpenCode Go.".into());
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Outcome::Missing(
                "This OpenCode login is not an OpenCode Go subscription.".into(),
            );
        }
        if !status.is_success() {
            return Outcome::Failed(format!("OpenCode Go usage endpoint returned HTTP {status}"));
        }

        let payload: Value = match response.json().await {
            Ok(payload) => payload,
            Err(error) => {
                return Outcome::Failed(format!(
                    "OpenCode Go usage response was not valid JSON: {error}"
                ))
            }
        };

        let Some(rate_limits) = normalize_usage(&payload) else {
            return Outcome::Failed("OpenCode Go did not report any quota windows".to_owned());
        };

        Outcome::Usage(Usage {
            context: accounts::context_from(
                "opencode",
                source,
                Some(&accounts::credential_stable(&key)),
                None,
            ),
            account_type: "api",
            plan: Some("go".to_owned()),
            rate_limits,
            at: None,
        })
    }
}

enum CredentialRead {
    Found(String),
    Absent,
    Unavailable(String),
}

async fn load_go_key(source: &Source) -> CredentialRead {
    let path = match source {
        Source::Directory(root) => Some(accounts::marker_path(root, "auth.json")),
        _ => auth_json_path(),
    };
    let Some(path) = path else {
        return CredentialRead::Unavailable(
            "The home directory is unavailable, so OpenCode's auth.json could not be located"
                .to_owned(),
        );
    };
    match crate::platform::read_capped(&path, crate::platform::CREDENTIAL_FILE_LIMIT).await {
        Ok(contents) => classify_auth_json(&contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => CredentialRead::Absent,
        Err(error) => {
            CredentialRead::Unavailable(format!("Could not read {}: {error}", path.display()))
        }
    }
}

/// A file that is not JSON is most likely one OpenCode is rewriting right
/// now, so it is a passing read failure that keeps the last meter. Only a
/// well-formed file without a Go entry means there is no Go login.
fn classify_auth_json(contents: &[u8]) -> CredentialRead {
    let Ok(value) = serde_json::from_slice::<Value>(contents) else {
        return CredentialRead::Unavailable("OpenCode's auth.json could not be parsed".to_owned());
    };
    match parse_go_key(&value) {
        Some(key) => CredentialRead::Found(key),
        None => CredentialRead::Absent,
    }
}

fn auth_json_path() -> Option<std::path::PathBuf> {
    // XDG says an empty value means "use the default".
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|xdg| !xdg.is_empty()) {
        return Some(std::path::PathBuf::from(xdg).join("opencode/auth.json"));
    }
    let home = crate::platform::home_dir()?;
    Some(home.join(".local/share/opencode/auth.json"))
}

/// Pulls the OpenCode Go API key and ignores Zen (`opencode`) entries.
fn parse_go_key(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    for id in GO_PROVIDER_IDS {
        if let Some(entry) = object.get(*id) {
            if let Some(key) = key_from_entry(entry) {
                return Some(key);
            }
        }
    }
    // Some builds store Go under another id that still names it.
    object
        .iter()
        .filter(|(id, _)| names_go_subscription(id))
        .find_map(|(_, entry)| key_from_entry(entry))
}

/// Whether an `auth.json` provider id is OpenCode Go. The key is sent to
/// opencode.ai, so this must never match another vendor's entry: a bare
/// substring test for "go" also picked up ids such as `algolia`, `mongodb`,
/// or `cargo`, and would have sent that vendor's API key to OpenCode.
fn names_go_subscription(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    if lower.contains("google") || lower.contains("golang") {
        return false;
    }
    // "opencode" itself has no "go", so this cannot pick up the Zen entry.
    let opencode_owned = lower.starts_with("opencode") && lower.contains("go");
    opencode_owned
        || lower
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|word| word == "go")
}

fn key_from_entry(entry: &Value) -> Option<String> {
    let key = entry
        .get("key")
        .and_then(Value::as_str)
        .or_else(|| entry.get("apiKey").and_then(Value::as_str))
        .or_else(|| entry.as_str())?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    Some(key.to_owned())
}

fn normalize_usage(raw: &Value) -> Option<Value> {
    let usage = raw.get("usage").unwrap_or(raw);
    let mut entries = Vec::new();
    for (id, duration, kind, label) in [
        ("rolling", 300.0, "primary", None),
        ("weekly", 10_080.0, "secondary", None),
        ("monthly", 43_200.0, "secondary", Some("Monthly")),
    ] {
        let Some(window) = usage.get(id) else {
            continue;
        };
        let Some(used) =
            finite_f64(window.get("percent")).or_else(|| finite_f64(window.get("usedPercent")))
        else {
            continue;
        };
        let resets_at =
            parse_reset_timestamp(window.get("resetsAt").or_else(|| window.get("resets_at")));
        let mut snapshot = serde_json::Map::new();
        snapshot.insert("limitId".into(), Value::from(id));
        if let Some(label) = label {
            snapshot.insert("windowLabel".into(), Value::from(label));
        }
        if used >= 100.0
            || window
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| {
                    // `rate-limited` is the documented value; the rest are
                    // kept for older responses.
                    matches!(
                        status,
                        "rate-limited" | "rate_limited" | "blocked" | "exceeded"
                    )
                })
        {
            snapshot.insert("rateLimitReachedType".into(), Value::from("limit_reached"));
        }
        snapshot.insert(
            kind.into(),
            window_snapshot(used, Some(duration), resets_at),
        );
        entries.push((id.to_owned(), Value::Object(snapshot)));
    }
    if entries.is_empty() {
        return None;
    }
    Some(rate_limits_map(entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn go_key(raw: &str) -> Option<String> {
        match classify_auth_json(raw.as_bytes()) {
            CredentialRead::Found(key) => Some(key),
            CredentialRead::Absent => None,
            CredentialRead::Unavailable(message) => panic!("unparseable fixture: {message}"),
        }
    }

    #[test]
    fn reads_the_go_key_and_ignores_zen() {
        let raw = r#"{
            "opencode": { "type": "api", "key": "zen-key" },
            "opencode-go": { "type": "api", "key": "go-key" },
            "anthropic": { "type": "api", "key": "sk-ant" }
        }"#;
        assert_eq!(go_key(raw).as_deref(), Some("go-key"));
        assert!(go_key(r#"{"opencode":{"type":"api","key":"zen-key"}}"#).is_none());
        assert!(go_key("{}").is_none());
        assert_eq!(
            go_key(r#"{"opencode.go":{"key":"dotted"}}"#).as_deref(),
            Some("dotted")
        );
    }

    #[test]
    fn other_vendors_keys_are_never_taken_for_go() {
        // Each of these ids contains "go" but belongs to another vendor; its
        // key must never be sent to opencode.ai.
        let raw = r#"{
            "algolia": { "type": "api", "key": "algolia-key" },
            "mongodb": { "type": "api", "key": "mongo-key" },
            "cargo": { "type": "api", "key": "cargo-key" },
            "google": { "type": "api", "key": "google-key" },
            "google-go": { "type": "api", "key": "google-go-key" },
            "golang": { "type": "api", "key": "golang-key" }
        }"#;
        assert!(go_key(raw).is_none());
        assert_eq!(
            go_key(r#"{"opencode_go_subscription":{"key":"underscored"}}"#).as_deref(),
            Some("underscored")
        );
        assert_eq!(
            go_key(r#"{"opencodego":{"key":"joined"}}"#).as_deref(),
            Some("joined")
        );
        assert!(names_go_subscription("Go"));
        assert!(!names_go_subscription("gogs"));
    }

    #[test]
    fn a_half_written_auth_file_is_a_passing_failure() {
        // OpenCode rewrites auth.json in place; a poll can land mid-write.
        for partial in [&b""[..], b"{", br#"{"opencode-go": {"type": "api", "ke"#] {
            assert!(matches!(
                classify_auth_json(partial),
                CredentialRead::Unavailable(_)
            ));
        }
        assert!(matches!(
            classify_auth_json(br#"{"anthropic":{"key":"sk"}}"#),
            CredentialRead::Absent
        ));
    }

    #[test]
    fn normalizes_rolling_weekly_monthly_windows() {
        let payload = json!({
            "usage": {
                "rolling": { "status": "ok", "percent": 4, "resetsAt": "2026-08-13T16:27:38Z" },
                "weekly": { "status": "ok", "percent": 3, "resetsAt": "2026-08-17T00:00:00Z" },
                "monthly": { "status": "ok", "percent": 1, "resetsAt": "2026-09-13T06:06:01Z" }
            }
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let by_id = normalized
            .get("rateLimitsByLimitId")
            .and_then(Value::as_object)
            .expect("map");
        assert_eq!(by_id.len(), 3);
        assert_eq!(
            by_id["rolling"].pointer("/primary/usedPercent"),
            Some(&json!(4.0))
        );
        assert_eq!(
            by_id["rolling"].pointer("/primary/windowDurationMins"),
            Some(&json!(300.0))
        );
        assert_eq!(by_id["monthly"].get("windowLabel"), Some(&json!("Monthly")));
        let windows = crate::tray::collect_windows(Some(&normalized));
        let labels: Vec<&str> = windows.iter().map(|window| window.label.as_str()).collect();
        assert_eq!(labels, vec!["5-hour", "Weekly", "Monthly"]);
    }

    #[test]
    fn the_documented_rate_limited_status_marks_the_limit_reached() {
        let payload = json!({
            "usage": {
                "rolling": { "status": "rate-limited", "percent": 62, "resetsAt": "2026-08-13T16:27:38Z" },
                "weekly": { "status": "ok", "percent": 40, "resetsAt": "2026-08-17T00:00:00Z" }
            }
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let by_id = normalized
            .get("rateLimitsByLimitId")
            .and_then(Value::as_object)
            .expect("map");
        assert_eq!(
            by_id["rolling"].get("rateLimitReachedType"),
            Some(&json!("limit_reached"))
        );
        assert!(by_id["weekly"].get("rateLimitReachedType").is_none());
    }

    #[test]
    fn empty_payload_is_rejected() {
        assert!(normalize_usage(&json!({})).is_none());
        assert!(normalize_usage(&json!({ "usage": {} })).is_none());
    }

    #[test]
    fn a_custom_profile_reads_its_own_auth_json_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let source = Source::Directory(root.clone());
        assert!(matches!(
            tauri::async_runtime::block_on(load_go_key(&source)),
            CredentialRead::Absent
        ));
        std::fs::write(
            root.join("auth.json"),
            r#"{"opencode-go":{"type":"api","key":"go-key"},"opencode":{"type":"api","key":"zen-key"}}"#,
        )
        .unwrap();
        assert!(matches!(
            tauri::async_runtime::block_on(load_go_key(&source)),
            CredentialRead::Found(key) if key == "go-key"
        ));
        let _ = std::fs::remove_dir_all(&root);
    }
}
