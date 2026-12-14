//! Devin CLI usage provider.
//!
//! The Devin CLI saves the account status it fetches (plan and quota) under
//! `~/.cache/devin/cli/user_status.<digest>.bin`. UsageBar reads that file.
//! When it is old, UsageBar starts the user's own `devin acp` for a moment
//! and sends only `initialize`, so the CLI refreshes the file as itself
//! (`official_cli::devin_refresh`). UsageBar never reads the Devin key and
//! never calls a Devin or Codeium endpoint.
//!
//! The saved status also holds the person's name and email. Only the plan
//! status message is decoded; every other field is skipped unread.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::accounts::{self, ActiveSource};
use crate::meter_core::{Fetch, Outcome, PolledMeter, Usage};
use crate::official_cli::CheckPace;
use crate::provider::{now_unix_seconds, rate_limits_map, window_snapshot, ProviderState};
use crate::registry::{Provider, BACKGROUND_EVERY_SECS, OPEN_REFRESH_AFTER_SECS};

const DAILY_MINS: f64 = 1_440.0;
const WEEKLY_MINS: f64 = 10_080.0;
/// Saved status files are about 235 KB; anything far larger is not one.
const MAX_CACHE_BYTES: u64 = 8 << 20;
const NOT_FOUND_MESSAGE: &str = "Devin CLI not found.";
const NO_QUOTA_MESSAGE: &str = "No Devin quota saved yet. Run `devin auth login`, then try again.";
/// Starting the CLI: at the background interval, backing off to an hour
/// after refreshes that left only an old reading; a user action may start it
/// again after 30 seconds.
const REFRESH_PACE: CheckPace = CheckPace {
    every: BACKGROUND_EVERY_SECS,
    max: 60 * 60,
    user_min: 30,
    while_live: 0,
};

pub type DevinManager = PolledMeter<DevinFetch>;

#[derive(Default)]
pub struct DevinFetch {
    refresh: Mutex<RefreshState>,
    /// Modification times of the saved status files at the last look.
    stamp: Mutex<Option<String>>,
}

#[derive(Default)]
struct RefreshState {
    last_attempt: u64,
    failures: u32,
}

impl Fetch for DevinFetch {
    const PROVIDER: Provider = Provider::Devin;
    const PROFILE_NAME: &'static str = "Devin";

    fn initial_state() -> ProviderState {
        crate::demo::initial_devin()
    }

    async fn fetch(&self, source: &ActiveSource, user: bool) -> Outcome {
        let dirs = cache_dirs();
        let Some(exe) = crate::official_cli::find("devin") else {
            return Outcome::Missing(NOT_FOUND_MESSAGE.to_owned());
        };
        let mut reading = newest_in(&dirs, MAX_CACHE_BYTES);
        let now = now_unix_seconds();
        let mut refresh_error = None;
        if needs_refresh(reading.as_ref().map(|r| r.fetched_at), now, user) {
            let mut refresh = self.refresh.lock().await;
            let due = crate::official_cli::check_due(
                &REFRESH_PACE,
                refresh.last_attempt,
                refresh.failures,
                reading.as_ref().map(|r| r.fetched_at),
                now,
                user,
                None,
            );
            if due {
                refresh.last_attempt = now;
                let started = match crate::statusline::app_data_dir() {
                    Some(work) => {
                        crate::official_cli::devin_refresh(&exe, &work.join("devin-probe"), || {
                            refreshed(newest_in(&dirs, MAX_CACHE_BYTES).map(|r| r.fetched_at), now)
                        })
                        .await
                    }
                    None => Err("UsageBar's data folder is unavailable".to_owned()),
                };
                reading = newest_in(&dirs, MAX_CACHE_BYTES);
                let after = reading.as_ref().map(|r| r.fetched_at);
                if started.is_ok() && !refresh_failed(after, now, now_unix_seconds()) {
                    refresh.failures = 0;
                } else {
                    refresh.failures = refresh.failures.saturating_add(1);
                }
                refresh_error = started.err();
            }
        }

        let Some(reading) = reading else {
            return match refresh_error {
                Some(error) => Outcome::Failed(error),
                None => Outcome::SignedOut(NO_QUOTA_MESSAGE.to_owned()),
            };
        };
        let Some(status) = reading.plan_status.as_ref() else {
            return Outcome::Failed("Devin did not report any quota windows".to_owned());
        };
        let Some(rate_limits) = rate_limits(status) else {
            return Outcome::Failed("Devin did not report any quota windows".to_owned());
        };
        let stable = reading
            .identity
            .as_deref()
            .map(|digest| format!("cli:{digest}"));
        Outcome::Usage(Usage {
            context: accounts::context_from("devin", source, stable.as_deref(), None),
            account_type: "api",
            plan: status.plan.clone(),
            rate_limits,
            at: Some(reading.fetched_at),
        })
    }

    async fn changed(&self) -> bool {
        let stamp = cache_stamp(&cache_dirs());
        let mut last = self.stamp.lock().await;
        let changed = last.as_ref().is_some_and(|previous| *previous != stamp);
        *last = Some(stamp);
        changed
    }
}

/// Where the Devin CLI saves its status: XDG style, on macOS too.
fn cache_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match std::env::var_os("XDG_CACHE_HOME").filter(|xdg| !xdg.is_empty()) {
        Some(xdg) => dirs.push(PathBuf::from(xdg).join("devin").join("cli")),
        None => {
            if let Some(home) = crate::platform::home_dir() {
                dirs.push(home.join(".cache").join("devin").join("cli"));
            }
        }
    }
    // Unverified: where the Windows CLI keeps this cache has not been
    // checked on a Windows machine. These are the likely places.
    if cfg!(target_os = "windows") {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let devin = PathBuf::from(local).join("devin").join("cli");
            dirs.push(devin.join("cache"));
            dirs.push(devin);
        }
    }
    dirs
}

fn status_files(dirs: &[PathBuf]) -> Vec<(PathBuf, std::fs::Metadata)> {
    dirs.iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("user_status.") && name.ends_with(".bin"))
        })
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            metadata.is_file().then(|| (entry.path(), metadata))
        })
        .collect()
}

/// The saved status files' names and modification times. Metadata only.
fn cache_stamp(dirs: &[PathBuf]) -> String {
    let mut parts: Vec<String> = status_files(dirs)
        .into_iter()
        .map(|(path, metadata)| {
            let millis = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis());
            format!("{}:{millis}", path.display())
        })
        .collect();
    parts.sort();
    parts.join("|")
}

/// The newest readable saved status across `dirs`. Files over `max_bytes`
/// or that do not parse are skipped.
fn newest_in(dirs: &[PathBuf], max_bytes: u64) -> Option<CacheReading> {
    status_files(dirs)
        .into_iter()
        .filter(|(_, metadata)| metadata.len() <= max_bytes)
        .filter_map(|(path, _)| read_capped(&path, max_bytes))
        .filter_map(|bytes| parse_cache_file(&bytes))
        .max_by_key(|reading| reading.fetched_at)
}

fn read_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max_bytes).then_some(bytes)
}

/// Whether a check should start the CLI: the newest reading is older than
/// the background interval, or than a minute for a user action.
fn needs_refresh(fetched_at: Option<u64>, now: u64, user: bool) -> bool {
    let limit = if user {
        OPEN_REFRESH_AFTER_SECS
    } else {
        BACKGROUND_EVERY_SECS
    };
    fetched_at.is_none_or(|at| now.saturating_sub(at) >= limit)
}

/// Whether the CLI saved a reading since it was started at `launched_at`.
fn refreshed(fetched_at: Option<u64>, launched_at: u64) -> bool {
    fetched_at.is_some_and(|at| at >= launched_at)
}

/// Whether a start of the CLI counts as failed for backoff. No newer file is
/// normal while the CLI's own copy is fresh (it skips its refresh then), so
/// it is a failure only when the reading left is old enough to be stale.
fn refresh_failed(fetched_at: Option<u64>, launched_at: u64, now: u64) -> bool {
    !refreshed(fetched_at, launched_at)
        && fetched_at.is_none_or(|at| now.saturating_sub(at) >= crate::tray::TRAY_STALE_AFTER_SECS)
}

/// One saved status file.
#[derive(Debug, Clone, PartialEq)]
struct CacheReading {
    fetched_at: u64,
    /// The CLI's digest of the account, used as the meter's stable id.
    identity: Option<String>,
    plan_status: Option<PlanStatus>,
}

#[derive(Deserialize)]
struct CacheFile {
    version: u64,
    #[serde(default)]
    identity_digest: Option<String>,
    fetched_at_secs: u64,
    payload: String,
}

fn parse_cache_file(bytes: &[u8]) -> Option<CacheReading> {
    let file: CacheFile = serde_json::from_slice(bytes).ok()?;
    if file.version != 1 {
        return None;
    }
    let payload = base64::engine::general_purpose::STANDARD
        .decode(file.payload.trim())
        .ok()?;
    let plan_status = user_status_plan(&payload)?;
    let identity = file
        .identity_digest
        .filter(|digest| digest.len() <= 128 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
    Some(CacheReading {
        fetched_at: file.fetched_at_secs,
        identity,
        plan_status,
    })
}

/// The plan and quota fields of `UserStatus.plan_status` (field 13).
#[derive(Debug, Clone, Default, PartialEq)]
struct PlanStatus {
    /// `plan_info` (1) → `plan_name` (2).
    plan: Option<String>,
    /// Remaining percent, 0 to 100 (14 and 15).
    daily_remaining: Option<u64>,
    weekly_remaining: Option<u64>,
    /// Extra-usage balance in millionths of a dollar (16). Decoded so a
    /// negative balance, a ten-byte varint, reads correctly; not shown, as
    /// the meter never showed it.
    #[cfg_attr(not(test), allow(dead_code))]
    extra_usage_micros: Option<i64>,
    /// Unix seconds (17 and 18).
    daily_reset: Option<u64>,
    weekly_reset: Option<u64>,
    /// `plan_info` → `hide_daily_quota` (36) and `hide_weekly_quota` (37):
    /// the plan does not meter that window, whatever else is sent for it.
    hide_daily: bool,
    hide_weekly: bool,
}

/// One protobuf field: a varint or a length-delimited body. Fixed-width
/// fields are skipped while reading; other wire types end the message.
enum Wire<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// Calls `visit` for each varint and length-delimited field of `buf`.
/// `None` for a malformed message or an unsupported wire type.
fn each_field<'a>(buf: &'a [u8], mut visit: impl FnMut(u64, Wire<'a>)) -> Option<()> {
    let mut pos = 0;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = key >> 3;
        if field == 0 {
            return None;
        }
        match key & 7 {
            0 => visit(field, Wire::Varint(read_varint(buf, &mut pos)?)),
            1 => pos = pos.checked_add(8).filter(|end| *end <= buf.len())?,
            2 => {
                let len = usize::try_from(read_varint(buf, &mut pos)?).ok()?;
                let end = pos.checked_add(len).filter(|end| *end <= buf.len())?;
                visit(field, Wire::Bytes(&buf[pos..end]));
                pos = end;
            }
            5 => pos = pos.checked_add(4).filter(|end| *end <= buf.len())?,
            _ => return None,
        }
    }
    Some(())
}

/// `UserStatus.plan_status`, or `Some(None)` when the message has none.
/// Every other field (the person's name and email among them) is passed
/// over as bytes and never decoded.
fn user_status_plan(payload: &[u8]) -> Option<Option<PlanStatus>> {
    let mut plan_status = None;
    each_field(payload, |field, wire| {
        if let (13, Wire::Bytes(body)) = (field, wire) {
            plan_status = Some(body);
        }
    })?;
    match plan_status {
        Some(body) => parse_plan_status(body).map(Some),
        None => Some(None),
    }
}

fn parse_plan_status(body: &[u8]) -> Option<PlanStatus> {
    let mut status = PlanStatus::default();
    let mut plan_info = None;
    each_field(body, |field, wire| match (field, wire) {
        (1, Wire::Bytes(info)) => plan_info = Some(info),
        (14, Wire::Varint(value)) => status.daily_remaining = Some(remaining_percent(value)),
        (15, Wire::Varint(value)) => status.weekly_remaining = Some(remaining_percent(value)),
        // Two's complement int64.
        (16, Wire::Varint(value)) => status.extra_usage_micros = Some(value as i64),
        (17, Wire::Varint(value)) => status.daily_reset = Some(value),
        (18, Wire::Varint(value)) => status.weekly_reset = Some(value),
        _ => {}
    })?;
    if let Some(info) = plan_info {
        let mut name = None;
        let (mut hide_daily, mut hide_weekly) = (false, false);
        each_field(info, |field, wire| match (field, wire) {
            (2, Wire::Bytes(text)) => {
                name = std::str::from_utf8(text)
                    .ok()
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && text.chars().count() <= 64)
                    .map(str::to_owned);
            }
            (36, Wire::Varint(value)) => hide_daily = value != 0,
            (37, Wire::Varint(value)) => hide_weekly = value != 0,
            _ => {}
        })?;
        status.plan = name;
        status.hide_daily = hide_daily;
        status.hide_weekly = hide_weekly;
    }
    Some(status)
}

/// The percent is an int32 on the wire, so an over-used window arrives as a
/// negative number (a sign-extended varint): nothing is left of it.
fn remaining_percent(raw: u64) -> u64 {
    (raw as i64).clamp(0, 100) as u64
}

/// The Daily and Weekly windows. proto3 leaves out zero values, so a window
/// with a reset time but no percent is spent (0% left); one with neither is
/// not metered. A plan can also say it hides a window (Max hides Daily):
/// that window is not shown. As before, a plan that hides Daily and reports
/// no weekly share has its daily share shown as the Weekly window.
fn rate_limits(status: &PlanStatus) -> Option<Value> {
    let remaining =
        |percent: Option<u64>, reset: Option<u64>| percent.map(|p| p as f64).or(reset.map(|_| 0.0));
    let daily = remaining(status.daily_remaining, status.daily_reset);
    let weekly = if status.hide_weekly {
        None
    } else {
        remaining(status.weekly_remaining, status.weekly_reset)
    };
    let mut entries = Vec::new();
    if let (false, Some(left)) = (status.hide_daily, daily) {
        entries.push(limit_entry(
            "daily",
            "Daily",
            "primary",
            left,
            DAILY_MINS,
            status.daily_reset.map(|at| at as f64),
        ));
    }
    if let Some(left) = weekly {
        let kind = if entries.is_empty() {
            "primary"
        } else {
            "secondary"
        };
        entries.push(limit_entry(
            "weekly",
            "Weekly",
            kind,
            left,
            WEEKLY_MINS,
            status.weekly_reset.map(|at| at as f64),
        ));
    } else if let (true, false, Some(left)) = (status.hide_daily, status.hide_weekly, daily) {
        entries.push(limit_entry(
            "weekly",
            "Weekly",
            "primary",
            left,
            WEEKLY_MINS,
            status
                .weekly_reset
                .or(status.daily_reset)
                .map(|at| at as f64),
        ));
    }
    (!entries.is_empty()).then(|| rate_limits_map(entries))
}

fn limit_entry(
    id: &str,
    window_label: &str,
    kind: &str,
    remaining: f64,
    duration: f64,
    resets_at: Option<f64>,
) -> (String, Value) {
    let used = (100.0 - remaining).clamp(0.0, 100.0);
    let mut snapshot = Map::new();
    snapshot.insert("limitId".into(), Value::from(id));
    snapshot.insert("windowLabel".into(), Value::from(window_label));
    snapshot.insert("limitName".into(), Value::from("Devin plan"));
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

    /// A test-only protobuf encoder for fixtures.
    fn varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn put_varint(out: &mut Vec<u8>, field: u64, value: u64) {
        varint(field << 3, out);
        varint(value, out);
    }

    fn put_bytes(out: &mut Vec<u8>, field: u64, body: &[u8]) {
        varint((field << 3) | 2, out);
        varint(body.len() as u64, out);
        out.extend_from_slice(body);
    }

    fn plan_status(plan: &str, fields: &[(u64, u64)]) -> Vec<u8> {
        let mut info = Vec::new();
        put_bytes(&mut info, 2, plan.as_bytes());
        let mut status = Vec::new();
        put_bytes(&mut status, 1, &info);
        for (field, value) in fields {
            put_varint(&mut status, *field, *value);
        }
        status
    }

    /// Like `plan_status`, with extra varint fields inside `plan_info`.
    fn plan_status_with_info(
        plan: &str,
        info_fields: &[(u64, u64)],
        fields: &[(u64, u64)],
    ) -> Vec<u8> {
        let mut info = Vec::new();
        put_bytes(&mut info, 2, plan.as_bytes());
        for (field, value) in info_fields {
            put_varint(&mut info, *field, *value);
        }
        let mut status = Vec::new();
        put_bytes(&mut status, 1, &info);
        for (field, value) in fields {
            put_varint(&mut status, *field, *value);
        }
        status
    }

    const NAME: &str = "Example Person";
    const EMAIL: &str = "person@example.com";

    /// A `UserStatus` with a name and email around the plan status, as the
    /// real one has (field numbers here are made up).
    fn user_status(status: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_bytes(&mut out, 2, NAME.as_bytes());
        put_bytes(&mut out, 3, EMAIL.as_bytes());
        put_varint(&mut out, 7, 42);
        // A fixed64 and a fixed32 field, skipped.
        varint((8 << 3) | 1, &mut out);
        out.extend_from_slice(&[1; 8]);
        varint((9 << 3) | 5, &mut out);
        out.extend_from_slice(&[2; 4]);
        put_bytes(&mut out, 13, status);
        put_bytes(&mut out, 40, b"later field");
        out
    }

    fn cache_json(fetched_at: u64, payload: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "identity_digest": "ab".repeat(32),
            "fetched_at_secs": fetched_at,
            "payload": base64::engine::general_purpose::STANDARD.encode(payload),
        }))
        .unwrap()
    }

    const NOW: u64 = 1_796_000_000;

    /// Starts the installed Devin CLI the way the app does. By hand:
    /// `cargo test live_devin -- --ignored`. The CLI skips its refresh while
    /// its saved status is fresh, so this fails if run twice in a row.
    #[tokio::test]
    #[ignore = "runs the installed devin"]
    async fn live_devin_refreshes_its_saved_status() {
        let exe = crate::official_cli::find("devin").expect("devin installed");
        let dirs = cache_dirs();
        let work = tempfile::tempdir().unwrap();
        let started = now_unix_seconds();
        crate::official_cli::devin_refresh(&exe, work.path(), || {
            refreshed(
                newest_in(&dirs, MAX_CACHE_BYTES).map(|r| r.fetched_at),
                started,
            )
        })
        .await
        .unwrap();
        let reading = newest_in(&dirs, MAX_CACHE_BYTES).expect("a saved status");
        assert!(refreshed(Some(reading.fetched_at), started));
        let status = reading.plan_status.expect("a plan status");
        assert!(rate_limits(&status).is_some());
    }

    #[test]
    fn reads_plan_and_both_windows_and_nothing_else() {
        let payload = user_status(&plan_status(
            "Max",
            &[(14, 58), (15, 44), (17, NOW + 3_600), (18, NOW + 86_400)],
        ));
        let reading = parse_cache_file(&cache_json(NOW, &payload)).unwrap();
        assert_eq!(reading.fetched_at, NOW);
        let status = reading.plan_status.clone().unwrap();
        assert_eq!(status.plan.as_deref(), Some("Max"));
        let limits = rate_limits(&status).unwrap();
        let by_id = &limits["rateLimitsByLimitId"];
        assert_eq!(by_id["daily"]["primary"]["usedPercent"], 42.0);
        assert_eq!(by_id["weekly"]["secondary"]["usedPercent"], 56.0);
        assert_eq!(
            by_id["daily"]["primary"]["resetsAt"].as_f64(),
            Some((NOW + 3_600) as f64)
        );
        // The name and email never reach anything kept.
        let kept = format!("{reading:?} {limits}");
        assert!(!kept.contains(NAME) && !kept.contains(EMAIL));
    }

    #[test]
    fn a_reset_without_a_percent_is_spent_and_neither_means_no_window() {
        let status = parse_plan_status(&plan_status("Pro", &[(15, 30), (17, NOW + 60)])).unwrap();
        let limits = rate_limits(&status).unwrap();
        let by_id = &limits["rateLimitsByLimitId"];
        assert_eq!(by_id["daily"]["primary"]["usedPercent"], 100.0);
        assert_eq!(by_id["daily"]["rateLimitReachedType"], "limit_reached");
        // No weekly reset, but a percent: still a window.
        assert_eq!(by_id["weekly"]["secondary"]["usedPercent"], 70.0);

        let weekly_only = parse_plan_status(&plan_status("Pro", &[(18, NOW + 60)])).unwrap();
        let limits = rate_limits(&weekly_only).unwrap();
        assert!(limits["rateLimitsByLimitId"].get("daily").is_none());
        assert_eq!(
            limits["rateLimitsByLimitId"]["weekly"]["primary"]["usedPercent"],
            100.0
        );

        let unmetered = parse_plan_status(&plan_status("Free", &[])).unwrap();
        assert!(rate_limits(&unmetered).is_none());
    }

    #[test]
    fn a_plan_that_hides_a_window_does_not_show_it() {
        // Max: Daily is sent as 100% left with a reset, but hidden (36).
        let max = parse_plan_status(&plan_status_with_info(
            "Max",
            &[(34, 1), (35, 2), (36, 1)],
            &[(14, 100), (15, 1), (17, NOW + 3_600), (18, NOW + 86_400)],
        ))
        .unwrap();
        assert!(max.hide_daily && !max.hide_weekly);
        let limits = rate_limits(&max).unwrap();
        let by_id = &limits["rateLimitsByLimitId"];
        assert!(by_id.get("daily").is_none());
        assert_eq!(by_id["weekly"]["primary"]["usedPercent"], 99.0);

        // Hidden Daily and no weekly share: the daily share is the Weekly bar.
        let daily_only = parse_plan_status(&plan_status_with_info(
            "Teams",
            &[(36, 1)],
            &[(14, 40), (17, NOW + 60)],
        ))
        .unwrap();
        let limits = rate_limits(&daily_only).unwrap();
        let by_id = &limits["rateLimitsByLimitId"];
        assert!(by_id.get("daily").is_none());
        assert_eq!(by_id["weekly"]["primary"]["usedPercent"], 60.0);

        // A hidden Weekly is not shown even with a reset time and no percent.
        let no_weekly = parse_plan_status(&plan_status_with_info(
            "Pro",
            &[(37, 1)],
            &[(14, 70), (18, NOW + 60)],
        ))
        .unwrap();
        let limits = rate_limits(&no_weekly).unwrap();
        let by_id = &limits["rateLimitsByLimitId"];
        assert!(by_id.get("weekly").is_none());
        assert_eq!(by_id["daily"]["primary"]["usedPercent"], 30.0);
    }

    #[test]
    fn an_over_used_window_reads_as_nothing_left() {
        // int32 -7 on the wire is a ten-byte, sign-extended varint.
        let status = parse_plan_status(&plan_status(
            "Pro",
            &[(14, (-7_i64) as u64), (15, 250), (17, NOW + 60)],
        ))
        .unwrap();
        assert_eq!(status.daily_remaining, Some(0));
        assert_eq!(status.weekly_remaining, Some(100));
        let limits = rate_limits(&status).unwrap();
        assert_eq!(
            limits["rateLimitsByLimitId"]["daily"]["primary"]["usedPercent"],
            100.0
        );
    }

    #[test]
    fn a_negative_extra_usage_balance_reads_and_leaves_the_rest_intact() {
        let status = parse_plan_status(&plan_status(
            "Max",
            &[(16, (-1_558_314_i64) as u64), (14, 10)],
        ))
        .unwrap();
        assert_eq!(status.extra_usage_micros, Some(-1_558_314));
        assert_eq!(status.daily_remaining, Some(10));
    }

    #[test]
    fn unknown_fields_are_skipped_and_bad_wire_types_rejected() {
        let mut status = plan_status("Max", &[(14, 80)]);
        put_bytes(&mut status, 99, b"new field");
        put_varint(&mut status, 100, 7);
        assert_eq!(
            parse_plan_status(&status).unwrap().daily_remaining,
            Some(80)
        );
        // Wire type 3 (a group) is not supported.
        assert!(parse_plan_status(&[(1 << 3) | 3]).is_none());
        // A length past the end.
        assert!(parse_plan_status(&[(1 << 3) | 2, 5, 1]).is_none());
        // No plan status at all is a reading without windows.
        let reading = parse_cache_file(&cache_json(NOW, &[])).unwrap();
        assert_eq!(reading.plan_status, None);
    }

    #[test]
    fn the_newest_file_wins_and_bad_or_oversized_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let write =
            |name: &str, bytes: &[u8]| std::fs::write(dir.path().join(name), bytes).unwrap();
        let status = |left| user_status(&plan_status("Max", &[(14, left)]));
        write(
            "user_status.0000000000000001.bin",
            &cache_json(NOW - 600, &status(10)),
        );
        write(
            "user_status.0000000000000002.bin",
            &cache_json(NOW - 60, &status(20)),
        );
        write("user_status.0000000000000003.bin", b"{not json");
        write("other.bin", &cache_json(NOW, &status(30)));
        let mut padded = status(40);
        put_bytes(&mut padded, 50, &[0; 4_096]);
        let big = cache_json(NOW, &padded);
        write("user_status.0000000000000004.bin", &big);
        let dirs = vec![dir.path().to_path_buf(), dir.path().join("missing")];
        let newest = newest_in(&dirs, 2_048).unwrap();
        assert_eq!(newest.fetched_at, NOW - 60);
        assert_eq!(newest.plan_status.unwrap().daily_remaining, Some(20));
        // With room for it, the larger (newer) file wins.
        assert_eq!(newest_in(&dirs, 1 << 20).unwrap().fetched_at, NOW);
        assert!(newest_in(&[dir.path().join("missing")], 1 << 20).is_none());
    }

    #[test]
    fn the_cli_is_started_only_for_old_readings() {
        assert!(needs_refresh(None, NOW, false));
        assert!(!needs_refresh(Some(NOW - 600), NOW, false));
        assert!(needs_refresh(Some(NOW - BACKGROUND_EVERY_SECS), NOW, false));
        assert!(!needs_refresh(Some(NOW - 30), NOW, true));
        assert!(needs_refresh(
            Some(NOW - OPEN_REFRESH_AFTER_SECS),
            NOW,
            true
        ));
    }

    #[test]
    fn no_newer_file_is_a_failure_only_when_the_reading_is_stale() {
        let launched = NOW;
        // The CLI saved a fresh reading.
        assert!(refreshed(Some(NOW + 1), launched));
        assert!(!refresh_failed(Some(NOW + 1), launched, NOW + 2));
        // It skipped its refresh: its copy is recent enough.
        assert!(!refreshed(Some(NOW - 120), launched));
        assert!(!refresh_failed(Some(NOW - 120), launched, NOW + 10));
        // Nothing new, and what is left is stale or missing.
        let stale = NOW - crate::tray::TRAY_STALE_AFTER_SECS;
        assert!(refresh_failed(Some(stale), launched, NOW));
        assert!(refresh_failed(None, launched, NOW));
    }
}
