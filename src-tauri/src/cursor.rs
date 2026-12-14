//! Cursor (Grok Build) usage provider, read the way T3 Code reads it.
//!
//! The user saves a personal API key in Settings, or sets `CURSOR_API_KEY`
//! in UsageBar's environment, which wins. Each check trades the key for a
//! short-lived access token at `auth/exchange_user_api_key`, then asks
//! Cursor's dashboard service for the current period's usage with that
//! token. Neither request is a documented API for this. The key is kept in
//! one file, `secrets/cursor-api-key` in UsageBar's data folder (owner-only
//! on Unix); the token lives only in memory for the one check. UsageBar never
//! reads the Cursor app's or CLI's own login. The two requests carry no
//! User-Agent and never follow a redirect, so the token goes nowhere else.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::accounts::{self, ActiveSource};
use crate::meter_core::{Fetch, Outcome, PolledMeter, Usage};
use crate::provider::{
    finite_f64, parse_reset_timestamp, rate_limits_map, window_snapshot, ProviderState,
};
use crate::registry::Provider;

const EXCHANGE_URL: &str = "https://api2.cursor.sh/auth/exchange_user_api_key";
const PERIOD_USAGE_URL: &str =
    "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const KEY_ENV: &str = "CURSOR_API_KEY";
const KEY_FILE: &str = "cursor-api-key";
const MAX_KEY_CHARS: usize = 512;
/// A month, for a cycle whose start or end is missing.
const FALLBACK_CYCLE_MINS: f64 = 43_200.0;

const INVALID_KEY: &str = "That does not look like an API key.";
const NO_KEY: &str = "Add a Cursor API key in Settings.";
const KEY_REJECTED: &str =
    "Cursor did not accept this API key. Create a new one and save it in Settings.";
const USAGE_REFUSED: &str = "Cursor did not allow this key to read usage.";

pub type CursorManager = PolledMeter<CursorFetch>;

/// A key or access token. It never prints, so a stray `{:?}` cannot leak it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// Trims `raw` and accepts it when it is 1 to 512 printable ASCII characters
/// with no whitespace. No prefix check: older keys differ.
pub fn parse_key(raw: &str) -> Result<Secret, String> {
    let key = raw.trim();
    let valid = !key.is_empty()
        && key.chars().count() <= MAX_KEY_CHARS
        && key.chars().all(|c| c.is_ascii_graphic());
    if valid {
        Ok(Secret(key.to_owned()))
    } else {
        Err(INVALID_KEY.to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeySource {
    Environment,
    Saved,
}

/// A usable `CURSOR_API_KEY` overrides the saved key.
fn choose_key(env: Option<&str>, saved: Option<&str>) -> Option<(Secret, KeySource)> {
    env.and_then(|value| parse_key(value).ok())
        .map(|key| (key, KeySource::Environment))
        .or_else(|| {
            saved
                .and_then(|value| parse_key(value).ok())
                .map(|key| (key, KeySource::Saved))
        })
}

fn env_key() -> Option<String> {
    std::env::var(KEY_ENV).ok()
}

fn key_path_in(app_dir: &Path) -> PathBuf {
    app_dir.join("secrets").join(KEY_FILE)
}

fn key_path() -> Result<PathBuf, String> {
    crate::statusline::app_data_dir()
        .map(|dir| key_path_in(&dir))
        .ok_or_else(|| "UsageBar's data folder is unavailable".to_owned())
}

/// The saved key file's text, `None` when there is none.
fn read_key_at(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "Could not read the saved Cursor API key ({})",
            error.kind()
        )),
    }
}

/// Writes the key to a temp file beside `path`, owner-only on Unix before
/// any byte is written, then renames it into place.
fn save_key_at(path: &Path, key: &Secret) -> Result<(), String> {
    use std::io::Write;
    let fail = |error: std::io::Error| format!("Could not save the API key ({})", error.kind());
    let dir = path.parent().ok_or("The key folder is unavailable")?;
    std::fs::create_dir_all(dir).map_err(fail)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
    }
    let temp = dir.join(format!(".{KEY_FILE}.{}.tmp", std::process::id()));
    // A leftover from a crash may carry other permissions.
    let _ = std::fs::remove_file(&temp);
    let write = || -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(key.expose().as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        fail(error)
    })
}

fn clear_key_at(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Could not remove the saved API key ({})",
            error.kind()
        )),
    }
}

/// What Settings shows about the key. Never the key itself.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeyStatus {
    pub saved: bool,
    pub from_environment: bool,
}

pub fn key_status() -> KeyStatus {
    let saved = key_path()
        .ok()
        .and_then(|path| read_key_at(&path).ok().flatten())
        .is_some_and(|text| parse_key(&text).is_ok());
    let from_environment = env_key().is_some_and(|value| parse_key(&value).is_ok());
    KeyStatus {
        saved,
        from_environment,
    }
}

pub fn save_key(key: &Secret) -> Result<(), String> {
    save_key_at(&key_path()?, key)
}

pub fn clear_key() -> Result<(), String> {
    clear_key_at(&key_path()?)
}

/// For Cursor alone: no redirects (the token must not be forwarded), a
/// timeout per request, and no User-Agent, so UsageBar does not name itself.
fn cursor_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client construction is infallible with these options")
}

fn exchange_request(client: &reqwest::Client, key: &Secret) -> reqwest::Result<reqwest::Request> {
    client
        .post(EXCHANGE_URL)
        .bearer_auth(key.expose())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{}")
        .build()
}

fn usage_request(client: &reqwest::Client, token: &Secret) -> reqwest::Result<reqwest::Request> {
    client
        .post(PERIOD_USAGE_URL)
        .bearer_auth(token.expose())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("connect-protocol-version", "1")
        .header("x-cursor-client-type", "cli")
        .body("{}")
        .build()
}

/// The access token from a 2xx exchange answer.
fn parse_exchange(body: &[u8]) -> Result<Secret, String> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("accessToken")?
                .as_str()
                .filter(|token| !token.trim().is_empty())
                .map(|token| Secret(token.to_owned()))
        })
        .ok_or_else(|| "Cursor's sign-in service sent an unexpected answer".to_owned())
}

/// Why a request did not give an answer to read.
enum Refused {
    /// 401 or 403.
    Denied,
    Other(String),
}

/// Sends one request and returns its 2xx body. Messages never include the
/// body, which could echo what was sent.
async fn send(
    client: &reqwest::Client,
    request: reqwest::Result<reqwest::Request>,
    service: &str,
) -> Result<Vec<u8>, Refused> {
    let request =
        request.map_err(|_| Refused::Other(format!("{service} request could not be built")))?;
    let response = client.execute(request).await.map_err(|error| {
        Refused::Other(if error.is_timeout() {
            format!("{service} did not answer in time")
        } else {
            format!("{service} could not be reached")
        })
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(Refused::Denied);
    }
    if !status.is_success() {
        return Err(Refused::Other(format!(
            "{service} answered HTTP {}",
            status.as_u16()
        )));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|_| Refused::Other(format!("{service}'s answer could not be read")))
}

pub struct CursorFetch {
    client: reqwest::Client,
    /// The key Cursor last refused, with what it said. Kept in memory only.
    refused: tokio::sync::Mutex<Option<(Secret, &'static str)>>,
}

impl Default for CursorFetch {
    fn default() -> Self {
        Self {
            client: cursor_client(),
            refused: tokio::sync::Mutex::new(None),
        }
    }
}

/// A key Cursor refused is not sent again by a background check: an expired
/// key would otherwise be offered every 15 minutes for as long as the app
/// runs. A different key, or the user asking (Retry, or saving a key), sends.
fn still_refused(
    refused: Option<&(Secret, &'static str)>,
    key: &Secret,
    user: bool,
) -> Option<&'static str> {
    refused
        .filter(|(last, _)| !user && last == key)
        .map(|(_, message)| *message)
}

impl Fetch for CursorFetch {
    const PROVIDER: Provider = Provider::Cursor;
    const PROFILE_NAME: &'static str = "Cursor";

    fn initial_state() -> ProviderState {
        crate::demo::initial_cursor()
    }

    async fn fetch(&self, source: &ActiveSource, user: bool) -> Outcome {
        let saved = match key_path() {
            Ok(path) => match tokio::task::spawn_blocking(move || read_key_at(&path)).await {
                Ok(Ok(saved)) => saved,
                Ok(Err(message)) => return Outcome::Failed(message),
                Err(_) => return Outcome::Failed("The saved key could not be read".to_owned()),
            },
            Err(_) => None,
        };
        let Some((key, _)) = choose_key(env_key().as_deref(), saved.as_deref()) else {
            // A hint, not an error: nothing is sent without a key.
            return Outcome::SignedOut(NO_KEY.to_owned());
        };
        if let Some(message) = still_refused(self.refused.lock().await.as_ref(), &key, user) {
            return Outcome::SignedOut(message.to_owned());
        }

        let token = match send(
            &self.client,
            exchange_request(&self.client, &key),
            "Cursor's sign-in service",
        )
        .await
        {
            Ok(body) => match parse_exchange(&body) {
                Ok(token) => token,
                Err(message) => return Outcome::Failed(message),
            },
            Err(Refused::Denied) => {
                *self.refused.lock().await = Some((key, KEY_REJECTED));
                return Outcome::SignedOut(KEY_REJECTED.to_owned());
            }
            Err(Refused::Other(message)) => return Outcome::Failed(message),
        };

        let payload = match send(
            &self.client,
            usage_request(&self.client, &token),
            "Cursor's usage service",
        )
        .await
        {
            Ok(body) => match serde_json::from_slice::<Value>(&body) {
                Ok(payload) => payload,
                Err(_) => {
                    return Outcome::Failed(
                        "Cursor's usage service sent an unexpected answer".to_owned(),
                    )
                }
            },
            Err(Refused::Denied) => {
                *self.refused.lock().await = Some((key, USAGE_REFUSED));
                return Outcome::SignedOut(USAGE_REFUSED.to_owned());
            }
            Err(Refused::Other(message)) => return Outcome::Failed(message),
        };
        // The key works: forget an earlier refusal and let go of the key.
        *self.refused.lock().await = None;
        drop(key);

        let Some(rate_limits) = normalize_usage(&payload) else {
            return Outcome::Failed("This Cursor plan reports no usage".to_owned());
        };
        let plan = payload
            .pointer("/planInfo/planName")
            .or_else(|| payload.pointer("/planUsage/planName"))
            .or_else(|| payload.get("membershipType"))
            .and_then(Value::as_str)
            .map(str::to_owned);

        Outcome::Usage(Usage {
            context: accounts::context_from(
                "cursor",
                source,
                Some(&token_identity(token.expose())),
                None,
            ),
            account_type: "api",
            plan,
            rate_limits,
            at: None,
        })
    }
}

/// The JWT subject (and issuer) when the token carries one, else a digest of
/// the token. Identity metadata only: it never decides what the token may do.
fn token_identity(token: &str) -> String {
    match accounts::jwt_subject(token) {
        (Some(subject), issuer) => format!("jwt:{}:{subject}", issuer.unwrap_or_default()),
        _ => accounts::credential_stable(token),
    }
}

/// One window per percent present: `plan` from the total, then `auto` and
/// `api`. The ids and kinds are the ones saved tray choices name; without a
/// total, the first one present is primary.
fn normalize_usage(raw: &Value) -> Option<Value> {
    let plan = raw.get("planUsage")?;
    let percent = |key: &str| finite_f64(plan.get(key)).map(|value| value.clamp(0.0, 100.0));
    let resets_at = parse_reset_timestamp(raw.get("billingCycleEnd"));
    let start = parse_reset_timestamp(raw.get("billingCycleStart"));
    let duration = match (start, resets_at) {
        (Some(start), Some(end)) if end > start => ((end - start) / 60.0).round(),
        _ => FALLBACK_CYCLE_MINS,
    };

    let windows = [
        (
            "plan",
            "Monthly",
            "Cursor plan",
            percent("totalPercentUsed"),
        ),
        (
            "auto",
            "Auto",
            "Auto + Composer",
            percent("autoPercentUsed"),
        ),
        ("api", "API", "API usage", percent("apiPercentUsed")),
    ];
    let entries: Vec<(String, Value)> = windows
        .into_iter()
        .filter_map(|(id, label, name, used)| Some((id, label, name, used?)))
        .enumerate()
        .map(|(index, (id, label, name, used))| {
            let kind = if index == 0 { "primary" } else { "secondary" };
            limit_entry(id, label, name, kind, used, Some(duration), resets_at)
        })
        .collect();
    (!entries.is_empty()).then(|| rate_limits_map(entries))
}

fn limit_entry(
    id: &str,
    window_label: &str,
    limit_name: &str,
    kind: &str,
    used: f64,
    duration: Option<f64>,
    resets_at: Option<f64>,
) -> (String, Value) {
    let mut snapshot = Map::new();
    snapshot.insert("limitId".into(), Value::from(id));
    snapshot.insert("windowLabel".into(), Value::from(window_label));
    snapshot.insert("limitName".into(), Value::from(limit_name));
    if used >= 100.0 {
        snapshot.insert("rateLimitReachedType".into(), Value::from("limit_reached"));
    }
    snapshot.insert(kind.into(), window_snapshot(used, duration, resets_at));
    (id.to_owned(), Value::Object(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_key_is_not_sent_again_in_the_background() {
        let old = parse_key("crsr_old").unwrap();
        let new = parse_key("crsr_new").unwrap();
        let refused = Some((old.clone(), KEY_REJECTED));
        // The same key, in the background: nothing is sent.
        assert_eq!(
            still_refused(refused.as_ref(), &old, false),
            Some(KEY_REJECTED)
        );
        // The user asking, or another key, sends.
        assert_eq!(still_refused(refused.as_ref(), &old, true), None);
        assert_eq!(still_refused(refused.as_ref(), &new, false), None);
        assert_eq!(still_refused(None, &old, false), None);
    }
    use serde_json::json;

    fn by_id(normalized: &Value) -> &Map<String, Value> {
        normalized["rateLimitsByLimitId"].as_object().expect("map")
    }

    #[test]
    fn all_three_percents_become_the_plan_auto_and_api_windows() {
        let payload = json!({
            "billingCycleStart": "1785542400000",
            "billingCycleEnd": "1788220800000",
            "planUsage": { "totalPercentUsed": 41, "autoPercentUsed": 12, "apiPercentUsed": 8 }
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let windows = by_id(&normalized);
        assert_eq!(windows["plan"]["primary"]["usedPercent"], json!(41.0));
        assert_eq!(windows["plan"]["windowLabel"], "Monthly");
        assert_eq!(windows["auto"]["secondary"]["usedPercent"], json!(12.0));
        assert_eq!(windows["api"]["secondary"]["usedPercent"], json!(8.0));
        // 31 days, from the real cycle.
        assert_eq!(
            windows["plan"]["primary"]["windowDurationMins"],
            json!(44_640.0)
        );
        assert_eq!(
            windows["plan"]["primary"]["resetsAt"],
            json!(1_788_220_800.0)
        );
        let labels: Vec<String> = crate::tray::collect_windows(Some(&normalized))
            .into_iter()
            .map(|window| window.label)
            .collect();
        assert!(["Monthly", "Auto", "API"]
            .iter()
            .all(|label| labels.iter().any(|l| l == label)));
    }

    #[test]
    fn only_present_percents_show_and_the_first_is_primary_without_a_total() {
        let payload = json!({
            "billingCycleStart": 1_785_542_400_000_i64,
            "billingCycleEnd": 1_788_220_800_000_i64,
            "planUsage": { "apiPercentUsed": 30, "autoPercentUsed": 5 }
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let windows = by_id(&normalized);
        assert!(windows.get("plan").is_none());
        assert_eq!(windows["auto"]["primary"]["usedPercent"], json!(5.0));
        assert_eq!(windows["api"]["secondary"]["usedPercent"], json!(30.0));
        assert_eq!(
            windows["auto"]["primary"]["resetsAt"],
            json!(1_788_220_800.0)
        );

        let total_only = json!({ "planUsage": { "totalPercentUsed": 3 } });
        let windows = normalize_usage(&total_only).expect("windows");
        assert_eq!(by_id(&windows).len(), 1);
        // No cycle: the month fallback, no reset time.
        assert_eq!(
            windows["rateLimitsByLimitId"]["plan"]["primary"]["windowDurationMins"],
            json!(43_200.0)
        );
        assert!(windows["rateLimitsByLimitId"]["plan"]["primary"]
            .get("resetsAt")
            .is_none());
    }

    #[test]
    fn no_percent_at_all_is_no_meter() {
        assert!(normalize_usage(&json!({ "planUsage": {} })).is_none());
        assert!(
            normalize_usage(&json!({ "planUsage": { "limit": 2000, "totalSpend": 500 } }))
                .is_none()
        );
        assert!(normalize_usage(&json!({})).is_none());
    }

    #[test]
    fn non_finite_values_are_skipped_and_others_clamped() {
        let payload = json!({
            "billingCycleStart": "1788220800000",
            "billingCycleEnd": "1785542400000",
            "planUsage": { "totalPercentUsed": "NaN", "autoPercentUsed": 140, "apiPercentUsed": -5 }
        });
        let normalized = normalize_usage(&payload).expect("windows");
        let windows = by_id(&normalized);
        assert!(windows.get("plan").is_none());
        assert_eq!(windows["auto"]["primary"]["usedPercent"], json!(100.0));
        assert_eq!(windows["auto"]["rateLimitReachedType"], "limit_reached");
        assert_eq!(windows["api"]["secondary"]["usedPercent"], json!(0.0));
        // An end before the start is no cycle length.
        assert_eq!(
            windows["auto"]["primary"]["windowDurationMins"],
            json!(43_200.0)
        );
    }

    #[test]
    fn timestamps_accept_seconds_milliseconds_and_rfc3339() {
        assert_eq!(
            parse_reset_timestamp(Some(&json!(1_788_220_800))),
            Some(1_788_220_800.0)
        );
        assert_eq!(
            parse_reset_timestamp(Some(&json!(1_788_220_800_000_i64))),
            Some(1_788_220_800.0)
        );
        assert_eq!(
            parse_reset_timestamp(Some(&json!("2026-09-01T00:00:00.000Z"))),
            Some(1_788_220_800.0)
        );
        assert_eq!(parse_reset_timestamp(Some(&json!("0"))), None);
        assert_eq!(parse_reset_timestamp(Some(&json!("NaN"))), None);
        assert_eq!(parse_reset_timestamp(Some(&json!("soon"))), None);
        assert_eq!(parse_reset_timestamp(None), None);
    }

    #[test]
    fn the_exchange_answer_must_carry_a_token() {
        let token = parse_exchange(br#"{"accessToken":"a.b.c"}"#).unwrap();
        assert_eq!(token.expose(), "a.b.c");
        assert!(parse_exchange(br#"{"accessToken":""}"#).is_err());
        assert!(parse_exchange(br#"{"accessToken":"   "}"#).is_err());
        assert!(parse_exchange(br#"{"accessToken":7}"#).is_err());
        assert!(parse_exchange(br#"{}"#).is_err());
        assert!(parse_exchange(b"<html>").is_err());
    }

    #[test]
    fn a_key_is_printable_ascii_without_spaces() {
        assert_eq!(
            parse_key("  crsr_abc123 \n").unwrap().expose(),
            "crsr_abc123"
        );
        assert!(parse_key("key_from_an_older_format").is_ok());
        assert!(parse_key(&"k".repeat(512)).is_ok());
        for bad in ["", "   ", "two words", "tab\there", "caf\u{e9}", "nul\0"] {
            assert_eq!(parse_key(bad).unwrap_err(), INVALID_KEY, "{bad:?}");
        }
        assert!(parse_key(&"k".repeat(513)).is_err());
    }

    #[test]
    fn the_environment_key_wins_when_it_is_usable() {
        let pick = |env, saved| choose_key(env, saved).map(|(key, from)| (key.0, from));
        assert_eq!(
            pick(Some("env_key"), Some("saved_key")),
            Some(("env_key".into(), KeySource::Environment))
        );
        assert_eq!(
            pick(Some("  "), Some("saved_key")),
            Some(("saved_key".into(), KeySource::Saved))
        );
        assert_eq!(
            pick(Some("not a key"), Some("saved_key\n")),
            Some(("saved_key".into(), KeySource::Saved))
        );
        assert_eq!(pick(None, Some("bad key")), None);
        assert_eq!(pick(None, None), None);
    }

    #[test]
    fn the_key_file_is_saved_replaced_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_path_in(dir.path());
        assert_eq!(read_key_at(&path).unwrap(), None);
        save_key_at(&path, &parse_key("first_key").unwrap()).unwrap();
        assert_eq!(read_key_at(&path).unwrap().as_deref(), Some("first_key"));
        save_key_at(&path, &parse_key("second_key").unwrap()).unwrap();
        assert_eq!(read_key_at(&path).unwrap().as_deref(), Some("second_key"));
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(KEY_FILE)]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            assert_eq!(mode(&path), 0o600);
        }
        clear_key_at(&path).unwrap();
        assert_eq!(read_key_at(&path).unwrap(), None);
        clear_key_at(&path).unwrap();
    }

    #[test]
    fn secrets_never_print() {
        let key = parse_key("crsr_very_secret").unwrap();
        let token = parse_exchange(br#"{"accessToken":"tok_very_secret"}"#).unwrap();
        let printed = format!(
            "{key:?} {token:?} {:?}",
            choose_key(Some("crsr_very_secret"), None)
        );
        assert!(!printed.contains("very_secret"), "{printed}");
    }

    #[test]
    fn requests_carry_exactly_the_listed_headers_and_no_user_agent() {
        let client = cursor_client();
        let key = parse_key("crsr_test_key").unwrap();
        let exchange = exchange_request(&client, &key).unwrap();
        assert_eq!(exchange.method(), reqwest::Method::POST);
        assert_eq!(exchange.url().as_str(), EXCHANGE_URL);
        let names = |request: &reqwest::Request| {
            let mut names: Vec<String> = request
                .headers()
                .keys()
                .map(|name| name.as_str().to_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&exchange), ["authorization", "content-type"]);
        assert_eq!(exchange.headers()["authorization"], "Bearer crsr_test_key");
        assert!(exchange.headers()["authorization"].is_sensitive());
        assert_eq!(exchange.body().unwrap().as_bytes(), Some(&b"{}"[..]));

        let token = Secret("access.token.value".to_owned());
        let usage = usage_request(&client, &token).unwrap();
        assert_eq!(usage.url().as_str(), PERIOD_USAGE_URL);
        assert_eq!(
            names(&usage),
            [
                "authorization",
                "connect-protocol-version",
                "content-type",
                "x-cursor-client-type"
            ]
        );
        assert_eq!(usage.headers()["connect-protocol-version"], "1");
        assert_eq!(usage.headers()["x-cursor-client-type"], "cli");
        assert_eq!(usage.headers()["content-type"], "application/json");
        assert!(usage.headers().get("user-agent").is_none());
        assert!(exchange.headers().get("user-agent").is_none());
        assert_eq!(usage.body().unwrap().as_bytes(), Some(&b"{}"[..]));
    }

    #[test]
    fn token_identity_uses_the_jwt_subject_only_as_metadata() {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"auth0|user_1","iss":"https://auth.example"}"#);
        let jwt = format!("h.{payload}.sig");
        let rotated = format!("h2.{payload}.other-signature");
        assert_eq!(token_identity(&jwt), token_identity(&rotated));
        assert!(token_identity(&jwt).contains("auth0|user_1"));
        let opaque = token_identity("opaque-token");
        assert!(opaque.starts_with("cred:") && !opaque.contains("opaque-token"));
    }
}
