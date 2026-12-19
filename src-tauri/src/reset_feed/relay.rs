//! The X→Bluesky relays of @thsottiaux, read with the rules of the GitHub
//! watcher in `tools/tibo-watch/lib.mjs`. The watcher runs hours apart, so
//! the hosted feed alone delivers most announcements too late to act on.
//! `src/features/tibo-watch/relay-fixtures.json` holds that module's answers
//! and both test suites check them, so the two copies cannot drift apart.
//!
//! JavaScript's regex classes are ASCII where Rust's are Unicode, so `\b` is
//! written `(?-u:\b)`, `\d` `[0-9]` and `\w` `[0-9A-Za-z_]`.

use std::sync::LazyLock;

use regex::{Regex, RegexSet};
use serde_json::Value;
use time::{Date, Month};

use super::{combine, iso, parse_ms, utf16_prefix, ResetEvent, Source};

/// Read through the public AppView, which needs no sign-in.
pub const ACTORS: [&str; 2] = [
    "thsottiaux-bot.eurosky.social",
    "thsottiaux-mirr.selfhosted.social",
];

/// The actors are plain host names, so they need no escaping.
pub fn feed_url(actor: &str) -> String {
    format!("https://public.api.bsky.app/xrpc/app.bsky.feed.getAuthorFeed?actor={actor}&limit=50&filter=posts_no_replies")
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// "reset" alone is too loose: Tibo jokes about resets ("Don't say reset",
/// "I previously promised a reset…"). These target actual announcements,
/// done or imminent.
static ANNOUNCEMENT: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)limits? (?:have|has) been reset",
        r"(?i)(?:i|we)(?:'ve|’ve| have)(?: now| just)? reset",
        r"(?i)(?-u:\b)all reset(?-u:\b)",
        r"(?i)^[^.!?]*[.!?]\s*a reset and(?-u:\b)",
        r"(?i)(?-u:\b)(?:full|banked) reset(?-u:\b)",
        r"(?i)(?-u:\b)reset (?:will |is going to )?land",
        r"(?i)(?:^|[^0-9A-Za-z_'’])resets?(?:ting)? (?:all|every|usage|the limits|your)",
        r"(?i)(?:nice|surprise|fresh|free|global) resets?(?-u:\b)",
        r"(?i)resets? (?:(?:is|are) )?(?:now )?(?:live|done|out|landing|landed|incoming|rolling|propagat)",
        r"(?i)enjoy (?:a|the|this|that)? ?[0-9A-Za-z_]* resets?(?-u:\b)",
    ])
    .expect("valid patterns")
});
static RETWEET: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^RT @"));
static HALF_HOUR: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)in (?:the )?next half (?:an )?hour(?-u:\b)"));
static NEXT_HOUR: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)in (?:the )?next hour(?-u:\b)"));
static HOURS: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)in (?:about |around |roughly |approximately |~ ?|less than |under )?([0-9]+(?:\.[0-9]+)?)\s*(?:h|hrs?|hours?)(?-u:\b)",
    )
});
static MINUTES: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)in (?:about |around |roughly |approximately |~ ?|less than |under )?([0-9]+)\s*(?:m|mins?|minutes?)(?-u:\b)",
    )
});
static SCHEDULE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)(?-u:\b)(?:land(?:s|ing)?|drops?|dropping|goes live|resets?|resetting)(?-u:\b)[^.!?]{0,30}?(?-u:\b)(today|tonight|tomorrow)?\s*(?:at\s+|@\s*)?([0-9]{1,2})(?::([0-9]{2}))?\s*(am|pm)\s*(pt|pst|pdt|et|est|edt|utc|gmt)(?-u:\b)",
    )
});
static ALL_PAID: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)(?-u:\b)all paid(?-u:\b)"));
/// Plan names match case-sensitively, so "go /fast" and "pro tip" do not count.
static PLAN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?-u:\b)(?:Free|Go|Plus|Pro|Business|Team|Enterprise|Edu)(?-u:\b)"));
/// What the relays add that the author's followers never see: "QT: <url>"
/// tails (a link to the *quoted* tweet) and "📊 This post has a poll…" footers.
static DECORATION: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        regex(r"\s*QT: https?://\S+"),
        regex(r"\s*📊 This post has a poll[^\n]*"),
    ]
});

const PLANS: [&str; 8] = [
    "Free",
    "Go",
    "Plus",
    "Pro",
    "Business",
    "Team",
    "Enterprise",
    "Edu",
];

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// One post, before it is judged.
#[derive(Debug, PartialEq)]
struct Post {
    id: String,
    text: String,
    announced_at: String,
    source_url: String,
}

/// Every relay's resets merged, one per tweet. `None` when no relay answered.
pub fn events<'a>(
    answers: impl IntoIterator<Item = (&'a str, Option<Vec<u8>>)>,
) -> Option<Vec<ResetEvent>> {
    let mut answered = false;
    let mut found = Vec::new();
    for (actor, body) in answers {
        let Some(body) = body else {
            continue;
        };
        answered = true;
        found.extend(
            posts(&String::from_utf8_lossy(&body), actor)
                .into_iter()
                .filter_map(reset_event),
        );
    }
    answered.then(|| combine(found))
}

/// A getAuthorFeed response as posts. Ids use the post's rkey: posts carry
/// no link to the original tweet, so the same tweet on several relays is
/// matched by its time instead. Reposts are skipped, as retweets are, and a
/// malformed entry is skipped rather than fatal.
fn posts(json: &str, actor: &str) -> Vec<Post> {
    let Ok(data) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let Some(feed) = data.get("feed").and_then(Value::as_array) else {
        return Vec::new();
    };
    feed.iter()
        .filter_map(|entry| {
            let repost = entry
                .pointer("/reason/$type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.contains("reasonRepost"));
            if repost {
                return None;
            }
            let post = entry.get("post")?;
            let text = post
                .pointer("/record/text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())?;
            let created_at = post.pointer("/record/createdAt").and_then(Value::as_str)?;
            let rkey = post
                .get("uri")
                .and_then(Value::as_str)
                .and_then(|uri| uri.rsplit('/').next())
                .filter(|rkey| !rkey.is_empty())?;
            Some(Post {
                id: format!("tibo-bsky-{rkey}"),
                text: strip_decoration(text),
                announced_at: iso(parse_ms(created_at)?)?,
                source_url: format!("https://bsky.app/profile/{actor}/post/{rkey}"),
            })
        })
        .collect()
}

fn strip_decoration(text: &str) -> String {
    let [quote, poll] = &*DECORATION;
    let text = quote.replace_all(text, "");
    poll.replace_all(&text, "").trim().to_owned()
}

/// True when a post reads as an actual reset announcement. Retweets of
/// others never count.
fn is_reset_post(text: &str) -> bool {
    !RETWEET.is_match(text) && ANNOUNCEMENT.is_match(text)
}

/// A post as a reset, or `None` when it is about something else.
fn reset_event(post: Post) -> Option<ResetEvent> {
    if !is_reset_post(&post.text) {
        return None;
    }
    Some(ResetEvent {
        occurs_at: occurs_at(&post.text, &post.announced_at),
        plans_affected: plans(&post.text),
        text: Some(utf16_prefix(&post.text, 280).to_owned()),
        source_url: Some(post.source_url),
        id: post.id,
        announced_at: post.announced_at,
        occurred_at: None,
        source: Source::Tibo,
        provider: None,
        window_label: None,
    })
}

/// A stated lead time ("in 2 hours", "in the next hour", "in ~30 min"), in
/// minutes.
fn lead_minutes(text: &str) -> Option<f64> {
    if HALF_HOUR.is_match(text) {
        return Some(30.0);
    }
    if NEXT_HOUR.is_match(text) {
        return Some(60.0);
    }
    if let Some(hours) = HOURS.captures(text) {
        return hours[1]
            .parse::<f64>()
            .ok()
            .map(|hours| (hours * 60.0).round());
    }
    MINUTES
        .captures(text)
        .and_then(|minutes| minutes[1].parse::<f64>().ok())
}

#[derive(Clone, Copy)]
enum Zone {
    Pacific,
    Eastern,
    Utc,
}

/// The zone's offset from UTC at `at_ms`, by the US rules in force since
/// 2007: daylight time from 2:00 local on the second Sunday of March to 2:00
/// local on the first Sunday of November.
fn offset_ms(zone: Zone, at_ms: i64) -> i64 {
    let standard = match zone {
        Zone::Pacific => -8,
        Zone::Eastern => -5,
        Zone::Utc => return 0,
    };
    let daylight = || {
        let year = time::OffsetDateTime::from_unix_timestamp(at_ms.div_euclid(1000))
            .ok()?
            .year();
        let starts = sunday(year, Month::March, 2)? + (2 - standard) * HOUR_MS;
        let ends = sunday(year, Month::November, 1)? + (2 - (standard + 1)) * HOUR_MS;
        Some((starts..ends).contains(&at_ms))
    };
    if daylight().unwrap_or(false) {
        (standard + 1) * HOUR_MS
    } else {
        standard * HOUR_MS
    }
}

/// Midnight UTC of the `nth` Sunday of a month, in ms.
fn sunday(year: i32, month: Month, nth: i64) -> Option<i64> {
    const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;
    let first = Date::from_calendar_date(year, month, 1).ok()?;
    let to_sunday = (7 - i64::from(first.weekday().number_days_from_sunday())) % 7;
    let day = i64::from(first.to_julian_day()) - UNIX_EPOCH_JULIAN_DAY + to_sunday + 7 * (nth - 1);
    Some(day * DAY_MS)
}

/// A wall-clock schedule ("landing tomorrow 10am PST", "today at 3:30pm
/// ET"), in ms. The day is resolved in the named zone from the post time, and
/// "PST" means Pacific time all year, as people write it.
fn scheduled_ms(text: &str, announced_at: &str) -> Option<i64> {
    let found = SCHEDULE.captures(text)?;
    let announced = parse_ms(announced_at)?;
    let zone = match found[5].to_ascii_lowercase().as_str() {
        "pt" | "pst" | "pdt" => Zone::Pacific,
        "et" | "est" | "edt" => Zone::Eastern,
        _ => Zone::Utc,
    };
    let mut hour = found[2].parse::<i64>().ok()? % 12;
    if found[4].eq_ignore_ascii_case("pm") {
        hour += 12;
    }
    let minute = found
        .get(3)
        .map_or(Some(0), |minute| minute.as_str().parse::<i64>().ok())?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let day = found.get(1).map(|day| day.as_str().to_ascii_lowercase());
    let local = announced + offset_ms(zone, announced);
    let tomorrow = i64::from(day.as_deref() == Some("tomorrow"));
    // The wall time as if it were UTC, then shifted by the zone's offset at
    // that instant, as the watcher computes it.
    let wall =
        local.div_euclid(DAY_MS) * DAY_MS + tomorrow * DAY_MS + hour * HOUR_MS + minute * MINUTE_MS;
    let mut occurs = wall - offset_ms(zone, wall);
    // A bare "10am PT" already past means the next one.
    if day.is_none() && occurs <= announced {
        occurs += DAY_MS;
    }
    Some(occurs)
}

/// When an announced reset takes effect, if the post says.
fn occurs_at(text: &str, announced_at: &str) -> Option<String> {
    if let Some(at) = scheduled_ms(text, announced_at) {
        return iso(at);
    }
    // "in 0 minutes" says nothing.
    let lead = lead_minutes(text).filter(|minutes| *minutes != 0.0)?;
    iso((parse_ms(announced_at)? as f64 + lead * MINUTE_MS as f64) as i64)
}

/// The plans a reset covers, when the post names them ("for all paid
/// ChatGPT accounts", "Plus and Pro"). "Go" counts only before a list or a
/// plan noun ("Go, Plus", "Go users"), and no name counts before a slash.
fn plans(text: &str) -> Option<Vec<String>> {
    if ALL_PAID.is_match(text) {
        return Some(vec!["All paid plans".to_owned()]);
    }
    let mut named = [false; PLANS.len()];
    let mut go_listed = false;
    for found in PLAN.find_iter(text) {
        let after = text[found.end()..].trim_start_matches(char::is_whitespace);
        let Some(index) = PLANS.iter().position(|plan| *plan == found.as_str()) else {
            continue;
        };
        named[index] |= !after.starts_with('/');
        go_listed |= found.as_str() == "Go"
            && [",", "and", "&", "plan", "users", "accounts", "subscribers"]
                .iter()
                .any(|word| after.starts_with(word));
    }
    named[1] &= go_listed;
    let list: Vec<String> = PLANS
        .iter()
        .zip(named)
        .filter(|(_, named)| *named)
        .map(|(plan, _)| (*plan).to_owned())
        .collect();
    (!list.is_empty()).then_some(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> Value {
        serde_json::from_str(include_str!(
            "../../../src/features/tibo-watch/relay-fixtures.json"
        ))
        .unwrap()
    }

    fn post(text: &str, announced_at: &str) -> Post {
        Post {
            id: "tibo-bsky-abc".into(),
            text: text.into(),
            announced_at: announced_at.into(),
            source_url: "https://bsky.app/profile/a/post/abc".into(),
        }
    }

    #[test]
    fn every_pattern_compiles() {
        assert_eq!(ANNOUNCEMENT.len(), 10);
        for pattern in [
            &RETWEET, &HALF_HOUR, &NEXT_HOUR, &HOURS, &MINUTES, &SCHEDULE, &ALL_PAID, &PLAN,
        ] {
            LazyLock::force(pattern);
        }
        LazyLock::force(&DECORATION);
    }

    #[test]
    fn posts_are_judged_like_the_watcher_on_the_shared_fixtures() {
        // The same file drives src/features/tibo-watch/relayParity.test.ts
        // against tools/tibo-watch/lib.mjs.
        let fixtures = fixtures();
        let cases = fixtures["classify"].as_array().unwrap();
        assert!(cases.len() >= 100);
        for case in cases {
            let text = case["text"].as_str().unwrap();
            let announced_at = case["announcedAt"].as_str().unwrap();
            assert_eq!(
                is_reset_post(text),
                case["reset"].as_bool().unwrap(),
                "reset: {text}"
            );
            assert_eq!(
                occurs_at(text, announced_at).as_deref(),
                case["occursAt"].as_str(),
                "occursAt: {text} @ {announced_at}"
            );
            let expected: Option<Vec<String>> =
                serde_json::from_value(case["plans"].clone()).unwrap();
            assert_eq!(plans(text), expected, "plans: {text}");
        }
    }

    #[test]
    fn feeds_are_read_like_the_watcher_on_the_shared_fixtures() {
        let fixtures = fixtures();
        for case in fixtures["feeds"].as_array().unwrap() {
            let found: Vec<Value> = posts(
                case["body"].as_str().unwrap(),
                case["actor"].as_str().unwrap(),
            )
            .into_iter()
            .map(|post| {
                serde_json::json!({
                    "id": post.id,
                    "text": post.text,
                    "announcedAt": post.announced_at,
                    "sourceUrl": post.source_url,
                })
            })
            .collect();
            assert_eq!(Value::from(found), case["items"], "{}", case["body"]);
        }
    }

    #[test]
    fn a_reset_post_becomes_an_event_with_its_schedule_and_plans() {
        let event = reset_event(post(
            "Global reset landing tomorrow 10am PST for all paid ChatGPT accounts.",
            "2026-10-02T02:14:51.000Z",
        ))
        .expect("a reset");
        assert_eq!(event.id, "tibo-bsky-abc");
        assert_eq!(event.source, Source::Tibo);
        // 02:14Z on Oct 2 is still Oct 1 in Pacific time, so "tomorrow" is Oct 2.
        assert_eq!(event.occurs_at.as_deref(), Some("2026-10-02T17:00:00.000Z"));
        assert_eq!(
            event.plans_affected,
            Some(vec!["All paid plans".to_owned()])
        );
        assert_eq!(
            event.source_url.as_deref(),
            Some("https://bsky.app/profile/a/post/abc")
        );
        assert!(reset_event(post(
            "Typical conversation with @ajambrosino & friends",
            "2026-08-12T22:03:35.000Z"
        ))
        .is_none());
    }

    #[test]
    fn a_long_post_is_cut_to_280_utf16_units() {
        let text = format!("Enjoy a nice reset everyone {}", "👀".repeat(200));
        let event = reset_event(post(&text, "2026-08-13T01:01:37.000Z")).unwrap();
        let kept = event.text.unwrap();
        assert!(kept.encode_utf16().count() <= 280);
        assert!(text.starts_with(&kept));
    }

    #[test]
    fn lead_times_read_common_phrasings() {
        assert_eq!(
            lead_minutes("Landing in the next hour or so, go /fast."),
            Some(60.0)
        );
        assert_eq!(lead_minutes("Resetting limits in 30 minutes"), Some(30.0));
        assert_eq!(lead_minutes("limits reset in 2 hours"), Some(120.0));
        assert_eq!(lead_minutes("limits reset in ~45 min"), Some(45.0));
        assert_eq!(lead_minutes("dropping in about 1.5 hours"), Some(90.0));
        assert_eq!(lead_minutes("in the next half hour"), Some(30.0));
        assert_eq!(lead_minutes("Enjoy a nice reset everyone."), None);
        assert_eq!(lead_minutes("we reset things yesterday"), None);
    }

    #[test]
    fn daylight_time_follows_the_us_rules() {
        let at = |text: &str| parse_ms(text).unwrap();
        // 2026: daylight time from March 8 to November 1.
        assert_eq!(
            offset_ms(Zone::Pacific, at("2026-03-08T09:59:59Z")),
            -8 * HOUR_MS
        );
        assert_eq!(
            offset_ms(Zone::Pacific, at("2026-03-08T10:00:00Z")),
            -7 * HOUR_MS
        );
        assert_eq!(
            offset_ms(Zone::Eastern, at("2026-03-08T07:00:00Z")),
            -4 * HOUR_MS
        );
        assert_eq!(
            offset_ms(Zone::Pacific, at("2026-11-01T08:59:59Z")),
            -7 * HOUR_MS
        );
        assert_eq!(
            offset_ms(Zone::Pacific, at("2026-11-01T09:00:00Z")),
            -8 * HOUR_MS
        );
        assert_eq!(
            offset_ms(Zone::Eastern, at("2026-12-01T00:00:00Z")),
            -5 * HOUR_MS
        );
        assert_eq!(offset_ms(Zone::Utc, at("2026-07-01T00:00:00Z")), 0);
    }

    #[test]
    fn plan_names_need_their_own_word() {
        assert_eq!(
            plans("Resetting usage for Plus and Pro users now."),
            Some(vec!["Plus".into(), "Pro".into()])
        );
        assert_eq!(plans("a pro tip: plus one"), None);
        assert_eq!(
            plans("Global reset now. Go /fast and Pro / Team users enjoy."),
            Some(vec!["Team".into()])
        );
        assert_eq!(
            plans("Free and Go plans get a fresh reset too"),
            Some(vec!["Free".into(), "Go".into()])
        );
    }

    #[test]
    fn a_relay_that_fails_does_not_sink_the_other() {
        let body = |rkey: &str, at: &str, text: &str| {
            Some(
                serde_json::json!({ "feed": [{ "post": {
                    "uri": format!("at://did:plc:x/app.bsky.feed.post/{rkey}"),
                    "record": { "createdAt": at, "text": text },
                } }] })
                .to_string()
                .into_bytes(),
            )
        };
        let found = events([
            ("down", None),
            (
                "up",
                body(
                    "a1",
                    "2026-10-02T21:18:48.000Z",
                    "Reset all propagated. Enjoy.",
                ),
            ),
        ])
        .expect("one relay answered");
        assert_eq!(
            found
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["tibo-bsky-a1"]
        );
        assert_eq!(events([("down", None), ("also-down", None)]), None);
        // An answer that is not a feed is an empty answer, not a failure.
        assert_eq!(
            events([("odd", Some(b"not json".to_vec()))]),
            Some(Vec::new())
        );
    }

    #[test]
    fn one_tweet_on_two_relays_is_kept_once() {
        let feed = |rkey: &str, chatter: bool| {
            let mut posts = vec![serde_json::json!({ "post": {
                "uri": format!("at://did:plc:x/app.bsky.feed.post/{rkey}"),
                "record": { "createdAt": "2026-10-02T02:14:51.000Z", "text": "Global reset landing tomorrow 10am PST for all paid ChatGPT accounts." },
            } })];
            if chatter {
                posts.push(serde_json::json!({ "post": {
                    "uri": "at://did:plc:x/app.bsky.feed.post/a2",
                    "record": { "createdAt": "2026-10-02T05:56:13.000Z", "text": "Down to 6110 unread emails" },
                } }));
            }
            Some(
                serde_json::json!({ "feed": posts })
                    .to_string()
                    .into_bytes(),
            )
        };
        let found = events([
            ("mirror-a", feed("a1", true)),
            ("mirror-b", feed("b1", false)),
        ])
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].occurs_at.as_deref(),
            Some("2026-10-02T17:00:00.000Z")
        );
    }

    #[test]
    fn the_relays_and_their_urls_match_the_watcher() {
        let fixtures = fixtures();
        let relays: Vec<(&str, &str)> = fixtures["relays"]
            .as_array()
            .unwrap()
            .iter()
            .map(|relay| {
                (
                    relay["actor"].as_str().unwrap(),
                    relay["url"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(relays.len(), ACTORS.len());
        for ((actor, url), ours) in relays.into_iter().zip(ACTORS) {
            assert_eq!(ours, actor);
            assert_eq!(feed_url(ours), url);
            // Interpolated as is, so it must need no escaping.
            assert!(ours
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'));
        }
    }
}
