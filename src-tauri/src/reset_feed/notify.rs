//! Which reset notifications go out, worded as the popover worded them, and
//! the record of the ones that did. The record is `reset-notified.json` next
//! to the preferences: the ids the popover kept in its storage, in the same
//! shape.
//!
//! A launch with no record (a first launch, or the first after the popover
//! stopped keeping it) cannot tell what an older build already announced, and
//! on macOS the popover that would hand its ids over may not open for hours.
//! So the first poll that hears from a source marks everything due at that
//! moment as delivered, silently, unless the popover's ids arrived first.

use std::future::Future;
use std::path::PathBuf;

use serde_json::Value;
use tauri::{AppHandle, Manager};

use super::{tweet_key, utf16_prefix, ResetEvent, ResetFeed};
use crate::notifications::{self, Permission, Source};

/// Announcements stay notifiable for half a day: posts can take hours to
/// reach the feed, and a Mac that slept through one should still hear of it.
const ANNOUNCED_WINDOW_MS: i64 = 12 * 3_600_000;
const LANDED_WINDOW_MS: i64 = 2 * 3_600_000;
const MAX_STORED_IDS: usize = 200;
const MAX_PER_BATCH: usize = 2;

const LANDED_TITLE: &str = "⚡ Codex quota reset has landed";
const LANDED_BODY: &str = "The announced reset just took effect — your quota is fresh again.";

/// Mirrors of one tweet share its time, so the time also keys the
/// notification: a second mirror, or the hosted feed's copy, is not
/// announced again.
fn announced_key(event: &ResetEvent) -> String {
    format!("announced:{}", tweet_key(&event.announced_at))
}

/// The key of the "reset landed" follow-up to an announcement.
fn landed_key(event: &ResetEvent) -> String {
    format!("{}:landed", event.id)
}

/// The keys of the notifications that went out, oldest first.
pub struct Delivered {
    path: Option<PathBuf>,
    keys: Vec<String>,
    /// No record was found at launch (see the module docs).
    needs_seed: bool,
}

impl Delivered {
    /// A missing or unreadable record starts empty and asks for a seed.
    pub fn load(path: Option<PathBuf>) -> Self {
        let keys = path
            .as_deref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
        Self {
            needs_seed: keys.is_none(),
            keys: keys.unwrap_or_default(),
            path,
        }
    }

    fn has(&self, key: &str) -> bool {
        self.keys.iter().any(|kept| kept == key)
    }

    fn add(&mut self, key: String) {
        if !self.has(&key) {
            self.keys.push(key);
        }
    }

    /// Keeps the newest 200 keys and writes them.
    fn save(&mut self) -> std::io::Result<()> {
        let excess = self.keys.len().saturating_sub(MAX_STORED_IDS);
        self.keys.drain(..excess);
        match &self.path {
            Some(path) => crate::prefs::write_atomically(path, &serde_json::to_vec(&self.keys)?),
            None => Ok(()),
        }
    }

    /// Takes the ids an older build kept. They are older than anything
    /// recorded here, so they go first and are the first to make room. With
    /// them in, nothing needs seeding.
    pub fn import(&mut self, ids: Vec<String>) -> std::io::Result<()> {
        let recorded = std::mem::take(&mut self.keys);
        for key in ids.into_iter().chain(recorded) {
            self.add(key);
        }
        self.needs_seed = false;
        self.save()
    }

    fn record(&mut self, due: &Due) {
        self.add(due.key.clone());
        if !due.event.is_detected() {
            self.add(announced_key(due.event));
        }
        // A landed reset is the last word on its announcement.
        if due.landed {
            self.add(due.event.id.clone());
        }
    }

    /// Marks everything due as delivered without posting it.
    fn seed(&mut self, events: &[&ResetEvent], now: i64) {
        for due in due(events, self, now) {
            self.record(&due);
        }
        self.needs_seed = false;
        let _ = self.save();
    }

    /// Posts what is due, at most two at a time. Without permission nothing
    /// is posted or recorded, so a still-fresh event goes out once it is
    /// granted; permission is never asked for here. Only posts the system
    /// accepted are recorded, so a refused one is tried again next time.
    async fn deliver<F, Fut>(
        &mut self,
        events: &[&ResetEvent],
        now: i64,
        permission: impl Future<Output = Permission>,
        mut post: F,
    ) where
        F: FnMut(String, String) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let mut queue = due(events, self, now);
        queue.truncate(MAX_PER_BATCH);
        if queue.is_empty() || notifications::blocked_message(permission.await).is_some() {
            return;
        }
        let mut sent = false;
        for due in queue {
            if post(due.title.clone(), due.body.clone()).await.is_err() {
                break;
            }
            self.record(&due);
            sent = true;
        }
        if sent {
            let _ = self.save();
        }
    }
}

/// One notification that is due, with its record key and its text.
struct Due<'a> {
    event: &'a ResetEvent,
    key: String,
    landed: bool,
    title: String,
    body: String,
}

/// Everything due now, landed follow-ups first: quota coming back is the
/// moment to act on. An event already landed is not also announced; the
/// landed notification carries the same news.
fn due<'a>(events: &[&'a ResetEvent], delivered: &Delivered, now: i64) -> Vec<Due<'a>> {
    let landed: Vec<&ResetEvent> = events
        .iter()
        .copied()
        .filter(|event| {
            !delivered.has(&landed_key(event))
                && event
                    .occurs_at_ms()
                    .is_some_and(|at| at <= now && now - at <= LANDED_WINDOW_MS)
        })
        .collect();
    let mut picked = std::collections::HashSet::new();
    let fresh = events.iter().copied().filter(|event| {
        let notified = delivered.has(&event.id)
            || (!event.is_detected() && delivered.has(&announced_key(event)));
        let Some(announced) = super::parse_ms(&event.announced_at) else {
            return false;
        };
        if notified || announced > now {
            return false;
        }
        // A scheduled reset ("landing tomorrow 10am") is news until it lands.
        let fresh = event.occurs_at_ms().is_some_and(|at| at > now)
            || now - announced <= ANNOUNCED_WINDOW_MS;
        // Two mirrors of one tweet in the same list are one announcement.
        fresh && (event.is_detected() || picked.insert(announced_key(event)))
    });
    let fresh: Vec<&ResetEvent> = fresh
        .filter(|event| !landed.iter().any(|landed| landed.id == event.id))
        .collect();
    landed
        .into_iter()
        .map(|event| Due {
            event,
            key: landed_key(event),
            landed: true,
            title: LANDED_TITLE.to_owned(),
            body: LANDED_BODY.to_owned(),
        })
        .chain(fresh.into_iter().map(|event| Due {
            event,
            key: event.id.clone(),
            landed: false,
            title: title(event, now),
            body: body(event, now),
        }))
        .collect()
}

/// "weekly " for a local detection's window; nothing for the generic "Limit".
fn window_phrase(event: &ResetEvent) -> String {
    match event.window_label.as_deref() {
        Some(label) if !label.is_empty() && label != "Limit" => {
            format!("{} ", label.to_lowercase())
        }
        _ => String::new(),
    }
}

fn title(event: &ResetEvent, now: i64) -> String {
    if event.is_detected() {
        let provider = event
            .provider
            .as_deref()
            .and_then(crate::registry::Provider::from_key);
        return match provider {
            Some(provider) => format!(
                "{}: possible {}quota reset detected",
                provider.display_name(),
                window_phrase(event)
            ),
            None => "Possible quota reset detected".to_owned(),
        };
    }
    // Knowing a reset is coming means what is left can be spent freely.
    if event.occurs_at_ms().is_some_and(|at| at > now) {
        "⚡ Codex reset incoming".to_owned()
    } else {
        "Codex quota reset announced".to_owned()
    }
}

fn body(event: &ResetEvent, now: i64) -> String {
    if event.is_detected() {
        let phrase = window_phrase(event);
        let window = if phrase.is_empty() {
            "available "
        } else {
            &phrase
        };
        return format!("Your {window}quota jumped before its scheduled renewal.");
    }
    match event.occurs_at_ms() {
        Some(at) if at > now => {
            let lead = lead_time(at - now);
            match event.plans_affected.as_deref().filter(|plans| !plans.is_empty()) {
                Some(plans) => format!("{}: lands in ~{lead} — spend what's left of your current quota, it refreshes anyway.", plans.join(", ")),
                None => format!("Lands in ~{lead} — spend what's left of your current quota, it refreshes anyway."),
            }
        }
        Some(_) => "Quota has been reset.".to_owned(),
        None => match event.text.as_deref().filter(|text| !text.is_empty()) {
            Some(text) if text.encode_utf16().count() > 120 => {
                format!("“{}…”", utf16_prefix(text, 117))
            }
            Some(text) => format!("“{text}”"),
            None => "A surprise reset was announced.".to_owned(),
        },
    }
}

/// "45m", "1h 5m", "2 days", as the popover's `formatLeadTime` writes them.
fn lead_time(ms: i64) -> String {
    let minutes = ((ms as f64 / 60_000.0).round() as i64).max(1);
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let (hours, rest) = (minutes / 60, minutes % 60);
    if hours < 24 {
        return if rest > 0 {
            format!("{hours}h {rest}m")
        } else {
            format!("{hours}h")
        };
    }
    match hours / 24 {
        1 => "1 day".to_owned(),
        days => format!("{days} days"),
    }
}

fn alerts_on(app: &AppHandle) -> bool {
    app.try_state::<crate::prefs::PrefsStore>()
        .is_none_or(|prefs| prefs.get().reset_alerts)
}

async fn permission() -> Permission {
    notifications::status()
        .await
        .unwrap_or(Permission::Unavailable)
}

/// Notifies the feed's fresh announcements after a poll. `live` says the list
/// came from an answer this session, which a seed needs.
pub async fn announce(app: &AppHandle, events: &[ResetEvent], live: bool) {
    let Some(feed) = app.try_state::<ResetFeed>() else {
        return;
    };
    let mut delivered = feed.delivered.lock().await;
    // A feed "detection" has no account, so the popover never announced one.
    let events: Vec<&ResetEvent> = events.iter().filter(|event| !event.is_detected()).collect();
    let now = super::now_ms();
    // Seeding comes before the switch: an older build may have announced
    // these while alerts were on, whatever the switch says now.
    if delivered.needs_seed {
        if live {
            delivered.seed(&events, now);
        }
        return;
    }
    if !alerts_on(app) {
        return;
    }
    delivered
        .deliver(&events, now, permission(), |title, body| async move {
            notifications::dispatch(app, Source::Reset, &title, &body).await
        })
        .await;
}

/// Notifies the resets the popover detected on the accounts it shows.
pub async fn detected(app: &AppHandle, events: &[ResetEvent]) {
    let Some(feed) = app.try_state::<ResetFeed>() else {
        return;
    };
    let mut delivered = feed.delivered.lock().await;
    if !alerts_on(app) {
        return;
    }
    let events: Vec<&ResetEvent> = events.iter().filter(|event| event.is_detected()).collect();
    delivered
        .deliver(
            &events,
            super::now_ms(),
            permission(),
            |title, body| async move {
                notifications::dispatch(app, Source::Reset, &title, &body).await
            },
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::super::tests::event;
    use super::super::{parse_ms, Source as EventSource};
    use super::*;
    use std::cell::RefCell;

    fn now() -> i64 {
        parse_ms("2026-08-13T12:00:00Z").unwrap()
    }

    /// Announced half an hour before `now`, like the popover's fixtures.
    fn fresh(id: &str) -> ResetEvent {
        event(id, "2026-08-13T11:30:00Z")
    }

    fn detected(id: &str) -> ResetEvent {
        ResetEvent {
            source: EventSource::Detected,
            ..fresh(id)
        }
    }

    fn with_occurs(id: &str, occurs: &str) -> ResetEvent {
        ResetEvent {
            occurs_at: Some(occurs.into()),
            ..fresh(id)
        }
    }

    fn record(keys: &[&str]) -> Delivered {
        Delivered {
            path: None,
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
            needs_seed: false,
        }
    }

    fn due_ids(events: &[ResetEvent], delivered: &Delivered) -> Vec<String> {
        let events: Vec<&ResetEvent> = events.iter().collect();
        due(&events, delivered, now())
            .into_iter()
            .map(|due| due.key)
            .collect()
    }

    /// Runs one pass, recording the posts. `fail` refuses that many posts first.
    fn pass(
        delivered: &mut Delivered,
        events: &[ResetEvent],
        permission: Permission,
        fail: usize,
    ) -> Vec<(String, String)> {
        let posted = RefCell::new(Vec::new());
        let refused = std::cell::Cell::new(fail);
        let events: Vec<&ResetEvent> = events.iter().collect();
        tauri::async_runtime::block_on(delivered.deliver(
            &events,
            now(),
            async move { permission },
            |title, body| {
                let accepted = refused.get() == 0;
                refused.set(refused.get().saturating_sub(1));
                if accepted {
                    posted.borrow_mut().push((title, body));
                }
                async move {
                    if accepted {
                        Ok(())
                    } else {
                        Err("macOS did not accept the notification request.".to_owned())
                    }
                }
            },
        ));
        posted.into_inner()
    }

    #[test]
    fn fresh_public_and_local_resets_are_due() {
        assert_eq!(
            due_ids(&[fresh("public"), detected("local")], &record(&[])),
            ["public", "local"]
        );
    }

    #[test]
    fn old_future_and_delivered_events_are_not() {
        let events = [
            event("old", "2026-08-12T20:00:00Z"),
            event("future", "2026-08-13T13:00:00Z"),
            event("bad-date", "soon"),
            fresh("delivered"),
        ];
        assert!(due_ids(&events, &record(&["delivered"])).is_empty());
    }

    #[test]
    fn announcements_stay_due_for_hours_since_the_feed_can_lag() {
        assert_eq!(
            due_ids(&[event("late", "2026-08-13T05:00:00Z")], &record(&[])),
            ["late"]
        );
    }

    #[test]
    fn a_scheduled_reset_stays_due_until_it_lands_however_early_it_was_posted() {
        let tomorrow = ResetEvent {
            occurs_at: Some("2026-08-13T17:00:00Z".into()),
            ..event("tomorrow", "2026-08-12T02:00:00Z")
        };
        assert_eq!(due_ids(&[tomorrow], &record(&[])), ["tomorrow"]);
    }

    #[test]
    fn the_same_tweet_from_another_mirror_counts_as_delivered() {
        let first = fresh("tibo-bsky-mirror-a");
        let delivered = record(&["tibo-bsky-mirror-a", &announced_key(&first)]);
        assert!(due_ids(&[fresh("tibo-bsky-mirror-b")], &delivered).is_empty());
    }

    #[test]
    fn one_tweet_in_two_spellings_shares_its_key_and_is_due_once() {
        let relay = event("tibo-bsky-abc", "2026-08-13T11:30:00.000Z");
        let manual = ResetEvent {
            source: EventSource::Manual,
            ..event("manual-2026-08-13", "2026-08-13T11:30:00Z")
        };
        assert_eq!(announced_key(&manual), announced_key(&relay));
        // Keys an earlier version stored for relay times still match.
        assert_eq!(announced_key(&relay), "announced:2026-08-13T11:30:00.000Z");
        let delivered = record(&[&announced_key(&relay)]);
        assert!(due_ids(std::slice::from_ref(&manual), &delivered).is_empty());
        assert_eq!(due_ids(&[relay, manual], &record(&[])).len(), 1);
    }

    #[test]
    fn a_scheduled_reset_is_due_again_once_it_lands() {
        let events = [
            with_occurs("landed", "2026-08-13T11:45:00Z"),
            ResetEvent {
                occurs_at: Some("2026-08-13T12:30:00Z".into()),
                ..event("still-upcoming", "2026-08-13T11:20:00Z")
            },
            event("no-schedule", "2026-08-13T11:10:00Z"),
        ];
        // Landed first; its announcement is not sent as well.
        assert_eq!(
            due_ids(&events, &record(&[])),
            ["landed:landed", "still-upcoming", "no-schedule"]
        );
    }

    #[test]
    fn landed_follow_ups_already_sent_or_long_past_are_not_due() {
        let events = [
            with_occurs("delivered", "2026-08-13T11:45:00Z"),
            with_occurs("stale", "2026-08-13T08:00:00Z"),
        ];
        let delivered = record(&["delivered:landed", "delivered", "stale"]);
        assert!(due_ids(&events, &delivered).is_empty());
    }

    #[test]
    fn a_local_detection_is_worded_apart_from_an_announcement() {
        let local = detected("local");
        assert_eq!(title(&local, now()), "Possible quota reset detected");
        assert!(body(&local, now()).contains("available quota jumped"));
        assert_eq!(
            title(&fresh("public"), now()),
            "Codex quota reset announced"
        );
    }

    #[test]
    fn a_detection_names_its_tool_and_window_and_old_ones_stay_generic() {
        let devin = ResetEvent {
            provider: Some("devin".into()),
            window_label: Some("Weekly".into()),
            ..detected("d")
        };
        assert_eq!(
            title(&devin, now()),
            "Devin: possible weekly quota reset detected"
        );
        assert_eq!(
            body(&devin, now()),
            "Your weekly quota jumped before its scheduled renewal."
        );
        let limit = ResetEvent {
            provider: Some("claude".into()),
            window_label: Some("Limit".into()),
            ..detected("c")
        };
        assert_eq!(
            title(&limit, now()),
            "Claude Code: possible quota reset detected"
        );
        let retired = ResetEvent {
            provider: Some("gemini".into()),
            ..detected("g")
        };
        assert_eq!(title(&retired, now()), "Possible quota reset detected");
    }

    #[test]
    fn an_upcoming_reset_reads_as_a_burn_window_with_its_lead_time() {
        let upcoming = with_occurs("upcoming", "2026-08-13T13:00:00Z");
        assert_eq!(title(&upcoming, now()), "⚡ Codex reset incoming");
        assert_eq!(
            body(&upcoming, now()),
            "Lands in ~1h — spend what's left of your current quota, it refreshes anyway."
        );
        let plans = ResetEvent {
            plans_affected: Some(vec!["Plus".into(), "Pro".into()]),
            ..upcoming
        };
        assert!(body(&plans, now()).starts_with("Plus, Pro: lands in ~1h"));
    }

    #[test]
    fn a_landed_or_surprise_reset_says_so_and_quotes_the_post() {
        assert_eq!(
            body(&with_occurs("past", "2026-08-13T11:00:00Z"), now()),
            "Quota has been reset."
        );
        assert_eq!(
            body(&fresh("bare"), now()),
            "A surprise reset was announced."
        );
        let short = ResetEvent {
            text: Some("Enjoy.".into()),
            ..fresh("short")
        };
        assert_eq!(body(&short, now()), "“Enjoy.”");
        let long = ResetEvent {
            text: Some("x".repeat(121)),
            ..fresh("long")
        };
        assert_eq!(body(&long, now()), format!("“{}…”", "x".repeat(117)));
    }

    #[test]
    fn lead_times_read_like_the_popover() {
        assert_eq!(lead_time(10_000), "1m");
        assert_eq!(lead_time(45 * 60_000), "45m");
        assert_eq!(lead_time(65 * 60_000), "1h 5m");
        assert_eq!(lead_time(2 * 3_600_000), "2h");
        assert_eq!(lead_time(30 * 3_600_000), "1 day");
        assert_eq!(lead_time(72 * 3_600_000), "3 days");
    }

    #[test]
    fn nothing_is_posted_or_recorded_without_permission() {
        for permission in [
            Permission::Denied,
            Permission::NotDetermined,
            Permission::Unavailable,
        ] {
            let mut delivered = record(&[]);
            assert!(pass(&mut delivered, &[fresh("fresh")], permission, 0).is_empty());
            assert!(delivered.keys.is_empty(), "{permission:?}");
        }
    }

    #[test]
    fn a_still_fresh_event_goes_out_once_permission_is_granted() {
        let mut delivered = record(&[]);
        assert!(pass(&mut delivered, &[fresh("fresh")], Permission::Denied, 0).is_empty());
        let posted = pass(&mut delivered, &[fresh("fresh")], Permission::Granted, 0);
        assert_eq!(
            posted,
            [(
                "Codex quota reset announced".to_owned(),
                "A surprise reset was announced.".to_owned()
            )]
        );
        assert!(delivered.has("fresh"));
    }

    #[test]
    fn an_unknown_permission_still_posts() {
        assert_eq!(
            pass(&mut record(&[]), &[fresh("fresh")], Permission::Unknown, 0).len(),
            1
        );
    }

    #[test]
    fn an_event_is_recorded_only_after_its_post_is_accepted() {
        let mut delivered = record(&[]);
        assert!(pass(&mut delivered, &[fresh("fresh")], Permission::Granted, 1).is_empty());
        assert!(delivered.keys.is_empty());
        assert_eq!(
            pass(&mut delivered, &[fresh("fresh")], Permission::Granted, 0).len(),
            1
        );
        assert!(delivered.has("fresh"));
        assert!(delivered.has("announced:2026-08-13T11:30:00.000Z"));
        assert!(pass(&mut delivered, &[fresh("fresh")], Permission::Granted, 0).is_empty());
    }

    #[test]
    fn a_batch_is_capped_at_two() {
        let events = [
            event("a", "2026-08-13T11:30:00.000Z"),
            event("b", "2026-08-13T11:31:00.000Z"),
            event("c", "2026-08-13T11:32:00.000Z"),
        ];
        assert_eq!(
            pass(&mut record(&[]), &events, Permission::Granted, 0).len(),
            2
        );
    }

    #[test]
    fn a_landed_follow_up_closes_its_announcement() {
        let mut delivered = record(&[]);
        let posted = pass(
            &mut delivered,
            &[with_occurs("a", "2026-08-13T11:45:00Z")],
            Permission::Granted,
            0,
        );
        assert_eq!(posted, [(LANDED_TITLE.to_owned(), LANDED_BODY.to_owned())]);
        assert!(delivered.has("a:landed") && delivered.has("a"));
    }

    #[test]
    fn a_pass_started_mid_delivery_does_not_send_the_same_announcement_twice() {
        let delivered = tokio::sync::Mutex::new(record(&[]));
        let posts = std::cell::Cell::new(0);
        let events = [fresh("tibo-1")];
        let events: Vec<&ResetEvent> = events.iter().collect();
        let run = || async {
            let mut delivered = delivered.lock().await;
            delivered
                .deliver(
                    &events,
                    now(),
                    async {
                        // The first pass waits on the permission query.
                        tokio::task::yield_now().await;
                        Permission::Granted
                    },
                    |_, _| {
                        posts.set(posts.get() + 1);
                        async { Ok(()) }
                    },
                )
                .await
        };
        tauri::async_runtime::block_on(async { tokio::join!(run(), run()) });
        assert_eq!(posts.get(), 1);
    }

    #[test]
    fn deliveries_are_remembered_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset-notified.json");
        let mut delivered = Delivered::load(Some(path.clone()));
        assert!(delivered.needs_seed);
        delivered.needs_seed = false;
        assert_eq!(
            pass(&mut delivered, &[fresh("tibo-1")], Permission::Granted, 0).len(),
            1
        );
        let mut relaunched = Delivered::load(Some(path.clone()));
        assert!(!relaunched.needs_seed);
        assert!(pass(&mut relaunched, &[fresh("tibo-1")], Permission::Granted, 0).is_empty());
        // The file keeps the popover's shape: a list of ids.
        let saved: Vec<String> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, ["tibo-1", "announced:2026-08-13T11:30:00.000Z"]);
    }

    #[test]
    fn a_corrupt_record_starts_empty_and_asks_for_a_seed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset-notified.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let delivered = Delivered::load(Some(path));
        assert!(delivered.needs_seed && delivered.keys.is_empty());
        let mixed = dir.path().join("mixed.json");
        std::fs::write(&mixed, br#"["a", 1, null, "b"]"#).unwrap();
        assert_eq!(Delivered::load(Some(mixed)).keys, ["a", "b"]);
    }

    #[test]
    fn the_record_keeps_the_newest_two_hundred_keys() {
        let mut delivered = record(&[]);
        for index in 0..250 {
            delivered.add(format!("id-{index}"));
        }
        delivered.save().unwrap();
        assert_eq!(delivered.keys.len(), 200);
        assert_eq!(delivered.keys[0], "id-50");
    }

    #[test]
    fn a_seed_marks_what_is_due_without_posting_and_leaves_landings_to_come() {
        let mut delivered = Delivered {
            needs_seed: true,
            ..record(&[])
        };
        let incoming = with_occurs("incoming", "2026-08-13T13:00:00Z");
        let landed = with_occurs("landed", "2026-08-13T11:45:00Z");
        let events = [
            fresh("fresh"),
            incoming.clone(),
            landed,
            event("old", "2026-08-01T00:00:00Z"),
        ];
        let events: Vec<&ResetEvent> = events.iter().collect();
        delivered.seed(&events, now());
        assert!(!delivered.needs_seed);
        assert!(due(&events, &delivered, now()).is_empty());
        // Only due events are kept, so a long feed cannot push them out.
        assert!(!delivered.has("old"));
        // The incoming reset still gets its "landed" notification.
        let later = parse_ms("2026-08-13T13:05:00Z").unwrap();
        let keys: Vec<String> = due(&[&incoming], &delivered, later)
            .into_iter()
            .map(|due| due.key)
            .collect();
        assert_eq!(keys, ["incoming:landed"]);
    }

    #[test]
    fn the_popovers_ids_go_in_first_and_end_the_need_for_a_seed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset-notified.json");
        let mut delivered = Delivered::load(Some(path.clone()));
        delivered.keys = vec!["seeded".into()];
        delivered
            .import(vec!["legacy-1".into(), "seeded".into(), "legacy-2".into()])
            .unwrap();
        assert!(!delivered.needs_seed);
        assert_eq!(delivered.keys, ["legacy-1", "seeded", "legacy-2"]);
        assert_eq!(Delivered::load(Some(path)).keys, delivered.keys);
        // A full set of old ids never pushes out what was recorded here.
        let mut full = record(&["mine"]);
        full.import((0..200).map(|index| format!("legacy-{index}")).collect())
            .unwrap();
        assert!(full.has("mine"));
        assert_eq!(full.keys.len(), 200);
    }
}
