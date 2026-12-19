//! Tibo Watch: announced Codex quota resets, read from the hosted
//! `data/resets.json` and from the Bluesky relays of @thsottiaux. It runs
//! here rather than in the popover because on macOS the popover's window is
//! destroyed while it is closed (`popover.rs`), and the menu bar's ⚡ and the
//! "reset incoming" notifications have to work with no webview at all.
//!
//! A popover reads the list with `get_reset_events` and hears changes on
//! [`EVENT`]. The resets it detects itself from quota readings stay in the
//! webview; it hands those to `notify_detected_resets`, so one record of
//! delivered notifications covers both (`notify.rs`).
//!
//! Only unauthenticated GETs to public endpoints, with UsageBar's user agent
//! and nothing that identifies the user. Demo mode makes none.

mod notify;
mod relay;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::provider::now_unix_seconds;
use crate::tray::ResetRadar;

/// Carries the whole list whenever it changes.
pub const EVENT: &str = "usagebar://reset-events";

/// The hosted feed the GitHub watcher keeps. The plain URL, so every copy of
/// the app shares raw.githubusercontent's CDN cache (about 5 minutes); the
/// feed only changes hourly. `VITE_TIBO_FEED_URL` at build time points a fork
/// at its own feed, as it did when the popover fetched it.
const DEFAULT_FEED_URL: &str =
    "https://raw.githubusercontent.com/abdelrahmanmagdii/usage-tracker/main/data/resets.json";

/// Often enough that an "arriving within the hour" announcement still leaves
/// time to spend the current window.
const POLL_EVERY_SECS: u64 = 5 * 60;
/// Timers freeze while the Mac sleeps, so a short tick checks the wall clock
/// and catches up within a minute of waking instead of up to five. A poll
/// that heard from neither source (offline, or just awake and not back on the
/// network) also tries again at the next tick, as the popover did when it
/// came back online.
const TICK_SECS: u64 = 60;
/// Opening the popover polls too, unless a poll just ran: opens come in bursts.
const OPEN_GAP_SECS: u64 = 30;
/// A source that answered this recently is not asked again; an open right
/// after a poll reuses its answer.
const ANSWER_TTL_MS: i64 = 4 * 60 * 1000;
/// Past this a body is not a feed. The hosted one holds at most 500 events.
const BODY_LIMIT: usize = 4 * 1024 * 1024;

fn feed_url() -> &'static str {
    match option_env!("VITE_TIBO_FEED_URL") {
        Some(url) if !url.is_empty() => url,
        _ => DEFAULT_FEED_URL,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Tibo,
    Openai,
    Manual,
    Detected,
}

/// One reset, in the popover's `ResetEvent` shape.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetEvent {
    pub id: String,
    pub announced_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<String>,
    /// When an announced reset takes effect, if the post said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurs_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plans_affected: Option<Vec<String>>,
    /// A local detection's tool and window, for its notification's title.
    /// Only detections handed over by the popover carry them.
    #[serde(skip)]
    pub provider: Option<String>,
    #[serde(skip)]
    pub window_label: Option<String>,
}

impl ResetEvent {
    /// A feed entry, read as the popover read one: an id and a parseable
    /// announcement time are required, any other field is kept only when it
    /// has the right type, and an unknown source counts as Tibo.
    fn from_feed(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let announced_at = text("announcedAt")?;
        parse_ms(&announced_at)?;
        Some(Self {
            id: text("id")?,
            announced_at,
            occurred_at: text("occurredAt"),
            occurs_at: text("occursAt"),
            source_url: text("sourceUrl"),
            source: match value.get("source").and_then(Value::as_str) {
                Some("openai") => Source::Openai,
                Some("manual") => Source::Manual,
                Some("detected") => Source::Detected,
                _ => Source::Tibo,
            },
            text: text("text"),
            plans_affected: value
                .get("plansAffected")
                .and_then(Value::as_array)
                .map(|plans| {
                    plans
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                }),
            provider: None,
            window_label: None,
        })
    }

    /// A reset the popover detected, with the tool and window it was seen on.
    fn from_local(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            provider: text("provider"),
            window_label: text("windowLabel"),
            ..Self::from_feed(value)?
        })
    }

    fn is_detected(&self) -> bool {
        self.source == Source::Detected
    }

    fn occurs_at_ms(&self) -> Option<i64> {
        self.occurs_at.as_deref().and_then(parse_ms)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// `Date.parse` for the ISO 8601 times feeds carry, in milliseconds.
fn parse_ms(text: &str) -> Option<i64> {
    let at =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    i64::try_from(at.unix_timestamp_nanos().div_euclid(1_000_000)).ok()
}

/// `Date.prototype.toISOString`: `2026-08-13T11:30:00.000Z`.
fn iso(ms: i64) -> Option<String> {
    let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()?;
    (0..=9999).contains(&at.year()).then(|| {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            at.year(),
            u8::from(at.month()),
            at.day(),
            at.hour(),
            at.minute(),
            at.second(),
            at.millisecond()
        )
    })
}

/// The tweet a post mirrors. Relays keep the tweet's time but not its
/// spelling (`…:00.000Z` against a hand-written `…:00Z`), so instants are
/// compared. An unparseable time stays itself rather than matching others.
fn tweet_key(announced_at: &str) -> String {
    parse_ms(announced_at)
        .and_then(iso)
        .unwrap_or_else(|| announced_at.to_owned())
}

/// The longest prefix of at most `units` UTF-16 code units, which is how
/// JavaScript's `slice` counts. A character the cut would split is left out.
fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut count = 0;
    for (index, ch) in text.char_indices() {
        count += ch.len_utf16();
        if count > units {
            return &text[..index];
        }
    }
    text
}

/// Merges lists, keeping the first copy of each event, newest first. Each
/// relay mirrors a tweet under its own post id, so announcements are also
/// keyed by post time; local detections are not posts and never collapse
/// into one.
fn combine(events: impl IntoIterator<Item = ResetEvent>) -> Vec<ResetEvent> {
    let mut ids = std::collections::HashSet::new();
    let mut announced = std::collections::HashSet::new();
    let mut kept = Vec::new();
    for event in events {
        if ids.contains(&event.id)
            || (!event.is_detected() && !announced.insert(tweet_key(&event.announced_at)))
        {
            continue;
        }
        ids.insert(event.id.clone());
        kept.push(event);
    }
    // An unparseable time sorts last; the popover left its place to chance.
    kept.sort_by_cached_key(|event| {
        std::cmp::Reverse(parse_ms(
            event.occurred_at.as_deref().unwrap_or(&event.announced_at),
        ))
    });
    kept
}

/// Unix seconds the nearest announced reset still to come takes effect, or 0.
/// A feed "detection" has no account, so the popover never counted one.
fn incoming_until(events: &[ResetEvent], now_ms: i64) -> u64 {
    events
        .iter()
        .filter(|event| !event.is_detected())
        .filter_map(ResetEvent::occurs_at_ms)
        .filter(|at| *at > now_ms)
        .min()
        .map_or(0, |at| at.div_euclid(1000) as u64)
}

/// Whether a poll is due `now` (unix seconds) after one that started at
/// `last` (0 = never). A clock set backwards waits rather than polling.
fn poll_due(last: u64, now: u64, open: bool, failed: bool) -> bool {
    if last == 0 {
        return true;
    }
    let elapsed = now.saturating_sub(last);
    if open {
        elapsed >= OPEN_GAP_SECS
    } else {
        elapsed >= POLL_EVERY_SECS || (failed && elapsed >= TICK_SECS)
    }
}

/// One source's last answer this session.
#[derive(Default)]
struct Answer {
    events: Option<Vec<ResetEvent>>,
    at_ms: i64,
}

impl Answer {
    /// The source's events: its recent answer, else a new one, else (it did
    /// not answer) its last one, if any. The flag is whether it was asked
    /// and did not answer.
    async fn read(
        &mut self,
        fetch: impl std::future::Future<Output = Option<Vec<ResetEvent>>>,
    ) -> (Option<Vec<ResetEvent>>, bool) {
        if self.events.is_some() && now_ms() - self.at_ms < ANSWER_TTL_MS {
            return (self.events.clone(), false);
        }
        match fetch.await {
            Some(events) => {
                self.events = Some(events.clone());
                self.at_ms = now_ms();
                (Some(events), false)
            }
            None => (self.events.clone(), true),
        }
    }
}

#[derive(Default)]
struct Sources {
    hosted: Answer,
    relays: Answer,
}

pub struct ResetFeed {
    /// The list the menu bar and the popover go by: the last poll's, or the
    /// last session's until the first poll lands.
    events: Mutex<Vec<ResetEvent>>,
    /// Where that list is kept between launches, so a launch with no network
    /// (and demo mode, which never polls) still knows the announced resets.
    events_path: Option<PathBuf>,
    /// One poll at a time.
    sources: tokio::sync::Mutex<Sources>,
    /// Which notifications went out. One pass at a time: a pass can wait on
    /// the permission query, and two passes reading the record before either
    /// wrote it once sent the same announcement twice.
    delivered: tokio::sync::Mutex<notify::Delivered>,
    /// When the last poll started (unix seconds, 0 = never), and whether it
    /// heard from neither source.
    last_poll: AtomicU64,
    last_failed: AtomicBool,
}

impl ResetFeed {
    fn current(&self) -> Vec<ResetEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Takes `events` as the list. Whether it changed.
    fn replace(&self, events: &[ResetEvent]) -> bool {
        let mut current = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if *current == events {
            return false;
        }
        *current = events.to_vec();
        true
    }

    /// Claims the next poll if one is due, so a tick and an open never run
    /// two at once.
    fn claim(&self, now: u64, open: bool) -> bool {
        let last = self.last_poll.load(Ordering::Acquire);
        poll_due(last, now, open, self.last_failed.load(Ordering::Relaxed))
            && self
                .last_poll
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}

/// Reads the list the last session kept. Missing or unreadable reads as empty.
fn load_events(path: &Path) -> Vec<ResetEvent> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
        .map(|entries| entries.iter().filter_map(ResetEvent::from_feed).collect())
        .unwrap_or_default()
}

/// Manages the feed with the last session's list, and points the ⚡ at it
/// before the tray first paints. Needs `ResetRadar` managed.
pub fn install(app: &tauri::App) {
    let events_path = app
        .path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join("reset-events.json"));
    let events = events_path.as_deref().map(load_events).unwrap_or_default();
    let delivered = notify::Delivered::load(
        app.path()
            .app_config_dir()
            .ok()
            .map(|dir| dir.join("reset-notified.json")),
    );
    app.state::<ResetRadar>()
        .0
        .store(incoming_until(&events, now_ms()), Ordering::Relaxed);
    app.manage(ResetFeed {
        events: Mutex::new(events),
        events_path,
        sources: tokio::sync::Mutex::default(),
        delivered: tokio::sync::Mutex::new(delivered),
        last_poll: AtomicU64::new(0),
        last_failed: AtomicBool::new(false),
    });
}

/// Polls now and then on the wall clock. Not in demo mode: no network there.
pub fn spawn(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(TICK_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            poll_if_due(&app, false).await;
        }
    });
}

/// Opening the popover polls, as its focus did when the popover polled.
pub fn poll_on_open(app: &AppHandle) {
    if crate::demo::enabled() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        poll_if_due(&app, true).await;
    });
}

/// Reset alerts were switched back on: what is still fresh goes out now, as
/// it did when the popover saw the switch change.
pub fn alerts_enabled(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(feed) = app.try_state::<ResetFeed>() else {
            return;
        };
        notify::announce(&app, &feed.current(), false).await;
    });
}

async fn poll_if_due(app: &AppHandle, open: bool) {
    let Some(feed) = app.try_state::<ResetFeed>() else {
        return;
    };
    if feed.claim(now_unix_seconds(), open) {
        poll(app, &feed).await;
    }
}

async fn poll(app: &AppHandle, feed: &ResetFeed) {
    let (events, live) = {
        let mut sources = feed.sources.lock().await;
        let client = crate::provider::http_client();
        let Sources { hosted, relays } = &mut *sources;
        let ((hosted, hosted_failed), (relays, relays_failed)) = tokio::join!(
            hosted.read(fetch_hosted(&client)),
            relays.read(fetch_relays(&client)),
        );
        feed.last_failed
            .store(hosted_failed && relays_failed, Ordering::Relaxed);
        // Answered this session, so the list says what is fresh now.
        let live = hosted.is_some() || relays.is_some();
        // The hosted feed falls back to the last list, which holds it.
        let hosted = hosted.unwrap_or_else(|| feed.current());
        let events = combine(hosted.into_iter().chain(relays.unwrap_or_default()));
        if feed.replace(&events) {
            if let Some(path) = &feed.events_path {
                if let Ok(bytes) = serde_json::to_vec(&events) {
                    let _ = crate::prefs::write_atomically(path, &bytes);
                }
            }
            let _ = app.emit(EVENT, &events);
        }
        set_radar(app, &events);
        (events, live)
    };
    notify::announce(app, &events, live).await;
}

/// Points the menu bar's ⚡ at the nearest announced reset, repainting at
/// once when that changes.
fn set_radar(app: &AppHandle, events: &[ResetEvent]) {
    let until = incoming_until(events, now_ms());
    if app.state::<ResetRadar>().0.swap(until, Ordering::Relaxed) == until {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        crate::tray::refresh_unified_tray(&app).await;
    });
}

/// A body, or `None` for any failure: no answer, an error status, too big.
async fn fetch_body(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let mut response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > BODY_LIMIT {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

async fn fetch_hosted(client: &reqwest::Client) -> Option<Vec<ResetEvent>> {
    let body = fetch_body(client, feed_url()).await?;
    serde_json::from_slice(&body)
        .ok()
        .map(|payload| hosted_events(&payload))
}

/// The hosted feed's events. A payload with no `events` list is an empty
/// feed, not a failure.
fn hosted_events(payload: &Value) -> Vec<ResetEvent> {
    payload
        .get("events")
        .and_then(Value::as_array)
        .map(|events| events.iter().filter_map(ResetEvent::from_feed).collect())
        .unwrap_or_default()
}

async fn fetch_relays(client: &reqwest::Client) -> Option<Vec<ResetEvent>> {
    let [first, second] = relay::ACTORS;
    let (first_url, second_url) = (relay::feed_url(first), relay::feed_url(second));
    let (first_body, second_body) = tokio::join!(
        fetch_body(client, &first_url),
        fetch_body(client, &second_url),
    );
    relay::events([(first, first_body), (second, second_body)])
}

/// The announced resets, for a popover that just opened.
#[tauri::command]
pub fn get_reset_events(feed: State<'_, ResetFeed>) -> Vec<ResetEvent> {
    feed.current()
}

/// Resets the popover detected on the accounts it shows. They are notified
/// like announcements: same record, same permission rule, same switch.
#[tauri::command]
pub async fn notify_detected_resets(app: AppHandle, events: Vec<Value>) {
    let events: Vec<ResetEvent> = events.iter().filter_map(ResetEvent::from_local).collect();
    notify::detected(&app, &events).await;
}

/// The ids an older build recorded in the webview's storage, handed over
/// once. An error leaves them there for the next try.
#[tauri::command]
pub async fn import_notified_reset_ids(
    feed: State<'_, ResetFeed>,
    ids: Vec<String>,
) -> Result<(), String> {
    feed.delivered
        .lock()
        .await
        .import(ids)
        .map_err(|error| format!("Could not save delivered reset alerts: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) fn event(id: &str, announced_at: &str) -> ResetEvent {
        ResetEvent {
            id: id.to_owned(),
            announced_at: announced_at.to_owned(),
            occurred_at: None,
            occurs_at: None,
            source_url: None,
            source: Source::Tibo,
            text: None,
            plans_affected: None,
            provider: None,
            window_label: None,
        }
    }

    fn ids(events: &[ResetEvent]) -> Vec<&str> {
        events.iter().map(|event| event.id.as_str()).collect()
    }

    #[test]
    fn a_well_formed_feed_entry_is_kept_with_only_typed_fields() {
        let entry = ResetEvent::from_feed(&json!({
            "id": "tibo-1",
            "announcedAt": "2026-08-13T01:01:37Z",
            "occursAt": "2026-08-13T02:01:37Z",
            "source": "tibo",
            "text": "Enjoy a nice reset everyone",
            "sourceUrl": "https://x.com/thsottiaux/status/1",
            "plansAffected": ["Pro", 42],
            "occurredAt": 7,
            "provider": "codex",
        }))
        .expect("entry");
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            json!({
                "id": "tibo-1",
                "announcedAt": "2026-08-13T01:01:37Z",
                "occursAt": "2026-08-13T02:01:37Z",
                "source": "tibo",
                "text": "Enjoy a nice reset everyone",
                "sourceUrl": "https://x.com/thsottiaux/status/1",
                "plansAffected": ["Pro"],
            })
        );
        // Feed entries never carry a local detection's tool.
        assert_eq!(entry.provider, None);
    }

    #[test]
    fn malformed_feed_entries_are_dropped() {
        for value in [
            Value::Null,
            json!({ "announcedAt": "2026-08-13T01:01:37Z" }),
            json!({ "id": "x", "announcedAt": "not a date" }),
            json!({ "id": 1, "announcedAt": "2026-08-13T01:01:37Z" }),
            json!("tibo-1"),
            json!(["tibo-1"]),
        ] {
            assert!(ResetEvent::from_feed(&value).is_none(), "{value}");
        }
    }

    #[test]
    fn an_unknown_source_counts_as_tibo() {
        let entry = json!({ "id": "a", "announcedAt": "2026-08-13T01:01:37Z", "source": "???" });
        assert_eq!(ResetEvent::from_feed(&entry).unwrap().source, Source::Tibo);
        let manual =
            json!({ "id": "a", "announcedAt": "2026-08-13T01:01:37Z", "source": "manual" });
        assert_eq!(
            ResetEvent::from_feed(&manual).unwrap().source,
            Source::Manual
        );
    }

    #[test]
    fn a_local_detection_keeps_its_tool_and_window() {
        let local = ResetEvent::from_local(&json!({
            "id": "detected-1",
            "announcedAt": "2026-08-13T11:30:00.000Z",
            "source": "detected",
            "provider": "devin",
            "windowLabel": "Weekly",
            "scopeId": "s",
        }))
        .unwrap();
        assert_eq!(local.source, Source::Detected);
        assert_eq!(local.provider.as_deref(), Some("devin"));
        assert_eq!(local.window_label.as_deref(), Some("Weekly"));
    }

    #[test]
    fn the_hosted_payload_needs_an_events_list() {
        let payload =
            json!({ "events": [{ "id": "a", "announcedAt": "2026-08-13T01:01:37Z" }, null] });
        assert_eq!(ids(&hosted_events(&payload)), ["a"]);
        assert!(hosted_events(&json!({ "events": "oops" })).is_empty());
        assert!(hosted_events(&json!([{ "id": "a" }])).is_empty());
    }

    #[test]
    fn merging_keeps_the_first_copy_and_sorts_newest_first() {
        let older = event("a", "2026-08-01T00:00:00Z");
        let newer = event("b", "2026-08-10T00:00:00Z");
        let dupe = ResetEvent {
            text: Some("duplicate copy".into()),
            ..event("b", "2026-08-10T00:00:00Z")
        };
        let merged = combine([older, newer, dupe]);
        assert_eq!(ids(&merged), ["b", "a"]);
        assert_eq!(merged[0].text, None);
    }

    #[test]
    fn one_tweet_through_two_mirrors_or_two_spellings_is_listed_once() {
        let at = "2026-10-02T21:18:48.000Z";
        assert_eq!(
            ids(&combine([
                event("tibo-bsky-a", at),
                event("tibo-bsky-b", at)
            ])),
            ["tibo-bsky-a"]
        );
        let manual = ResetEvent {
            source: Source::Manual,
            ..event("manual-2026-08-13", "2026-08-13T11:30:00Z")
        };
        let relay = event("tibo-bsky-abc", "2026-08-13T11:30:00.000Z");
        assert_eq!(ids(&combine([manual, relay])), ["manual-2026-08-13"]);
    }

    #[test]
    fn a_detection_at_the_same_instant_as_a_post_is_kept() {
        let at = "2026-08-13T11:30:00.000Z";
        let detected = ResetEvent {
            source: Source::Detected,
            ..event("detected-1", at)
        };
        assert_eq!(combine([event("tibo-bsky-abc", at), detected]).len(), 2);
    }

    #[test]
    fn the_occurred_time_orders_before_the_announcement_and_bad_times_go_last() {
        let landed = ResetEvent {
            occurred_at: Some("2026-08-20T00:00:00Z".into()),
            ..event("landed", "2026-08-01T00:00:00Z")
        };
        let broken = ResetEvent {
            occurred_at: Some("soon".into()),
            ..event("broken", "2026-08-30T00:00:00Z")
        };
        let merged = combine([broken, event("plain", "2026-08-10T00:00:00Z"), landed]);
        assert_eq!(ids(&merged), ["landed", "plain", "broken"]);
    }

    #[test]
    fn times_parse_and_print_like_javascript_dates() {
        assert_eq!(parse_ms("2026-08-10T18:20:00Z"), Some(1_786_386_000_000));
        assert_eq!(
            parse_ms("2026-08-10T20:20:00+02:00"),
            parse_ms("2026-08-10T18:20:00.000Z")
        );
        assert_eq!(
            iso(1_786_386_000_123).as_deref(),
            Some("2026-08-10T18:20:00.123Z")
        );
        assert_eq!(parse_ms("not a date"), None);
        assert_eq!(parse_ms(""), None);
    }

    #[test]
    fn the_tweet_key_matches_the_watcher_on_the_shared_fixtures() {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../src/features/tibo-watch/relay-fixtures.json"
        ))
        .unwrap();
        let cases = fixtures["keys"].as_array().unwrap();
        assert!(cases.len() >= 5);
        for case in cases {
            assert_eq!(
                tweet_key(case["announcedAt"].as_str().unwrap()),
                case["key"].as_str().unwrap(),
                "{case}"
            );
        }
    }

    #[test]
    fn slices_count_utf16_units_and_never_split_a_character() {
        assert_eq!(utf16_prefix("abcdef", 3), "abc");
        assert_eq!(utf16_prefix("ab", 3), "ab");
        // The emoji is two units: a cut through it leaves it out whole.
        assert_eq!(utf16_prefix("a👀b", 2), "a");
        assert_eq!(utf16_prefix("a👀b", 3), "a👀");
    }

    #[test]
    fn the_radar_points_at_the_nearest_reset_still_to_come() {
        let now = parse_ms("2026-08-13T00:00:00Z").unwrap();
        let with = |id: &str, occurs: &str| ResetEvent {
            occurs_at: Some(occurs.into()),
            ..event(id, "2026-08-12T00:00:00Z")
        };
        let events = [
            with("past", "2026-08-10T01:00:00Z"),
            with("later", "2026-08-14T00:00:00Z"),
            with("sooner", "2026-08-13T06:00:00.900Z"),
            ResetEvent {
                source: Source::Detected,
                ..with("feed-detection", "2026-08-13T01:00:00Z")
            },
        ];
        assert_eq!(
            incoming_until(&events, now),
            parse_ms("2026-08-13T06:00:00Z").unwrap() as u64 / 1000
        );
        assert_eq!(
            incoming_until(&[event("a", "2026-08-01T00:00:00Z")], now),
            0
        );
    }

    #[test]
    fn polls_follow_the_wall_clock_and_an_open_after_a_short_gap() {
        let now = 1_000_000;
        assert!(poll_due(0, now, false, false));
        assert!(!poll_due(now - 4 * 60, now, false, false));
        assert!(poll_due(now - 5 * 60, now, false, false));
        assert!(!poll_due(now - 10, now, true, false));
        assert!(poll_due(now - 45, now, true, false));
        // A poll that heard nothing tries again at the next tick.
        assert!(poll_due(now - 60, now, false, true));
        assert!(!poll_due(now - 59, now, false, true));
        // A clock set backwards waits rather than polling on every tick.
        assert!(!poll_due(now + 3_600, now, false, false));
    }

    #[test]
    fn a_tick_and_an_open_never_claim_the_same_poll() {
        let feed = ResetFeed {
            events: Mutex::default(),
            events_path: None,
            sources: tokio::sync::Mutex::default(),
            delivered: tokio::sync::Mutex::new(notify::Delivered::load(None)),
            last_poll: AtomicU64::new(0),
            last_failed: AtomicBool::new(false),
        };
        assert!(feed.claim(1_000, false));
        assert!(!feed.claim(1_000, true));
        assert!(!feed.claim(1_010, true));
        assert!(feed.claim(1_040, true));
    }

    #[test]
    fn a_failed_source_falls_back_to_its_last_answer() {
        tauri::async_runtime::block_on(async {
            let mut answer = Answer::default();
            // Never answered: nothing to fall back on.
            assert_eq!(answer.read(async { None }).await, (None, true));
            let first = vec![event("a", "2026-08-01T00:00:00Z")];
            let given = first.clone();
            assert_eq!(
                answer.read(async { Some(given) }).await,
                (Some(first.clone()), false)
            );
            // Fresh enough: not asked again.
            let asked = std::cell::Cell::new(false);
            let fetch = async {
                asked.set(true);
                None
            };
            assert_eq!(answer.read(fetch).await, (Some(first.clone()), false));
            assert!(!asked.get());
            // Old, then no answer: the last one stands in, and the poll failed.
            answer.at_ms -= ANSWER_TTL_MS;
            assert_eq!(answer.read(async { None }).await, (Some(first), true));
        });
    }

    #[test]
    fn the_kept_list_survives_a_restart_and_a_corrupt_copy_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset-events.json");
        assert!(load_events(&path).is_empty());
        let events = vec![ResetEvent {
            occurs_at: Some("2026-08-13T02:00:00.000Z".into()),
            plans_affected: Some(vec!["Plus".into()]),
            ..event("a", "2026-08-13T01:00:00.000Z")
        }];
        crate::prefs::write_atomically(&path, &serde_json::to_vec(&events).unwrap()).unwrap();
        assert_eq!(load_events(&path), events);
        std::fs::write(&path, b"[{\"id\": ").unwrap();
        assert!(load_events(&path).is_empty());
    }
}
