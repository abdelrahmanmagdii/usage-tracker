import type { ResetEvent } from "../../types/codex";
import { readDetectedEvents } from "../../lib/history";
import { tweetKey } from "../../../tools/tibo-watch/lib.mjs";

// The announced resets come from the backend (src-tauri/src/reset_feed),
// which polls the hosted feed and the Bluesky relays and posts their
// notifications whether or not this window exists.

const sampleEvents: ResetEvent[] = [
  {
    id: "sample-tibo-2026-08-10",
    announcedAt: "2026-08-10T18:20:00Z",
    occurredAt: "2026-08-10T18:20:00Z",
    source: "tibo",
    text: "Sample surprise reset announcement",
    plansAffected: ["Plus", "Pro"],
    sample: true,
  },
  {
    id: "sample-openai-2026-07-25",
    announcedAt: "2026-07-25T16:00:00Z",
    occurredAt: "2026-07-25T16:00:00Z",
    source: "openai",
    text: "Sample public reset event",
    sample: true,
  },
];

/** The resets detected on this machine, plus sample events in development. */
export function localResetEvents(): ResetEvent[] {
  return [...(import.meta.env.DEV ? sampleEvents : []), ...readDetectedEvents()];
}

const newestFirst = (a: ResetEvent, b: ResetEvent): number =>
  Date.parse(b.occurredAt ?? b.announcedAt) - Date.parse(a.occurredAt ?? a.announcedAt);

/**
 * Merges lists, keeping the first occurrence of each event, newest first.
 * Announcements are also keyed by tweet time, since each relay mirrors a
 * tweet under its own post id.
 */
export function combineEvents(lists: ResetEvent[][]): ResetEvent[] {
  const byId = new Map<string, ResetEvent>();
  const announced = new Set<string>();
  for (const event of lists.flat()) {
    if (byId.has(event.id)) continue;
    // Compare instants, not strings: the hosted feed can hold a hand-written
    // "…:00Z" (source "manual") for the tweet a relay reports as
    // "…:00.000Z". Locally detected jumps are not posts, so they never
    // collapse into an announcement.
    if (event.source !== "detected") {
      const key = tweetKey(event.announcedAt);
      if (announced.has(key)) continue;
      announced.add(key);
    }
    byId.set(event.id, event);
  }
  return [...byId.values()].sort(newestFirst);
}

/**
 * Public announcements plus the local detections made on an account that is
 * on screen now. A detection with no known account is private to nobody and
 * everybody, so it is dropped.
 */
export function eventsForScopes(events: ResetEvent[], scopes: ReadonlySet<string>): ResetEvent[] {
  return events.filter(
    (event) => event.source !== "detected" || (event.scopeId !== undefined && scopes.has(event.scopeId)),
  );
}

/** The Codex banner and the Tibo card never report another tool's local reset. */
export function codexEvents(events: ResetEvent[]): ResetEvent[] {
  return events.filter((event) => event.source !== "detected" || event.provider === "codex");
}

/** The next announced reset that has not taken effect yet, if any. */
export function upcomingReset(events: ResetEvent[], nowMs = Date.now()): ResetEvent | undefined {
  return events
    .filter((event) => event.occursAt && Date.parse(event.occursAt) > nowMs)
    .sort((a, b) => Date.parse(a.occursAt as string) - Date.parse(b.occursAt as string))[0];
}

/**
 * When a reset took effect: the recorded time if there is one, else the
 * announced effective time once it has passed, else the announcement
 * itself (a surprise reset "has been reset" lands as it is posted).
 * NaN while an announced reset is still on its way.
 */
export function landedAtMs(event: ResetEvent, nowMs = Date.now()): number {
  if (event.occurredAt) return Date.parse(event.occurredAt);
  const occursAt = event.occursAt ? Date.parse(event.occursAt) : Number.NaN;
  if (Number.isFinite(occursAt)) return occursAt <= nowMs ? occursAt : Number.NaN;
  return Date.parse(event.announcedAt);
}

/**
 * The reset that most recently took effect. The feed is sorted by
 * announcement, so its first entry can be a reset still on its way, or an
 * older announcement whose scheduled time only just passed.
 */
export function latestLandedReset(
  events: ResetEvent[],
  nowMs = Date.now(),
): { event: ResetEvent; at: number } | undefined {
  let best: { event: ResetEvent; at: number } | undefined;
  for (const event of events) {
    const at = landedAtMs(event, nowMs);
    if (!Number.isFinite(at) || at > nowMs) continue;
    if (!best || at > best.at) best = { event, at };
  }
  return best;
}

export function tiboStatus(events: ResetEvent[], nowMs = Date.now()) {
  if (upcomingReset(events, nowMs)) {
    return { tone: "danger", label: "Reset incoming" } as const;
  }
  if (events.length === 0) return { tone: "warning", label: "Watching for resets" } as const;
  const landed = latestLandedReset(events, nowMs);
  const ageDays = landed ? (nowMs - landed.at) / 86_400_000 : Number.POSITIVE_INFINITY;
  if (ageDays <= 3) return { tone: "success", label: "Recently reset" } as const;
  return { tone: "warning", label: "No recent resets" } as const;
}
