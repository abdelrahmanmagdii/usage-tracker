import { describe, expect, it } from "vitest";
import type { ResetEvent } from "../../types/codex";
import {
  codexEvents,
  combineEvents,
  eventsForScopes,
  latestLandedReset,
  tiboStatus,
  upcomingReset,
} from "./provider";

// Fetching, parsing and notifying are the backend's; their tests are in
// src-tauri/src/reset_feed.

const now = Date.parse("2026-08-13T12:00:00Z");

function event(partial: Partial<ResetEvent> & { id: string; announcedAt?: string }): ResetEvent {
  return { announcedAt: "2026-08-13T11:30:00.000Z", source: "tibo", ...partial };
}

describe("combineEvents", () => {
  it("dedupes by id, keeping the first copy, and sorts newest first", () => {
    const older = event({ id: "a", announcedAt: "2026-08-01T00:00:00Z" });
    const newer = event({ id: "b", announcedAt: "2026-08-10T00:00:00Z" });
    const dupe = event({ id: "b", announcedAt: "2026-08-10T00:00:00Z", text: "duplicate copy" });
    const events = combineEvents([[older], [newer, dupe]]);
    expect(events.map((entry) => entry.id)).toEqual(["b", "a"]);
    expect(events[0].text).toBeUndefined();
  });

  it("lists one tweet once, whichever mirror or spelling it came through", () => {
    const relay = event({ id: "tibo-bsky-abc", announcedAt: "2026-08-13T11:30:00.000Z" });
    const manual = event({ id: "manual-2026-08-13", announcedAt: "2026-08-13T11:30:00Z", source: "manual" });
    expect(combineEvents([[manual], [relay]]).map((entry) => entry.id)).toEqual(["manual-2026-08-13"]);
  });

  it("keeps a locally detected jump at the same instant as a post", () => {
    const relay = event({ id: "tibo-bsky-abc" });
    const detected = event({ id: "detected-1", source: "detected" });
    expect(combineEvents([[relay], [detected]])).toHaveLength(2);
  });
});

describe("upcomingReset", () => {
  const midnight = Date.parse("2026-08-13T00:00:00Z");
  it("finds the nearest future effective time", () => {
    const events = [
      event({ id: "past", announcedAt: "2026-08-10T00:00:00Z", occursAt: "2026-08-10T01:00:00Z" }),
      event({ id: "later", announcedAt: "2026-08-12T00:00:00Z", occursAt: "2026-08-14T00:00:00Z" }),
      event({ id: "sooner", announcedAt: "2026-08-12T06:00:00Z", occursAt: "2026-08-13T06:00:00Z" }),
    ];
    expect(upcomingReset(events, midnight)?.id).toBe("sooner");
  });

  it("returns undefined when nothing is pending", () => {
    expect(upcomingReset([event({ id: "a", announcedAt: "2026-08-01T00:00:00Z" })], midnight)).toBeUndefined();
  });
});

describe("tiboStatus", () => {
  const midnight = Date.parse("2026-08-13T00:00:00Z");
  it("flags an incoming reset before anything else", () => {
    const events = [
      event({ id: "fresh", announcedAt: "2026-08-12T22:00:00Z" }),
      event({ id: "incoming", announcedAt: "2026-08-12T20:00:00Z", occursAt: "2026-08-13T02:00:00Z" }),
    ];
    expect(tiboStatus(events, midnight).label).toBe("Reset incoming");
  });

  it("falls back to recency tones", () => {
    expect(tiboStatus([event({ id: "fresh", announcedAt: "2026-08-12T22:00:00Z" })], midnight).label).toBe(
      "Recently reset",
    );
    expect(tiboStatus([event({ id: "stale", announcedAt: "2026-08-05T00:00:00Z" })], midnight).label).toBe(
      "No recent resets",
    );
    expect(tiboStatus([event({ id: "ancient", announcedAt: "2026-07-01T00:00:00Z" })], midnight).label).toBe(
      "No recent resets",
    );
    expect(tiboStatus([], midnight).label).toBe("Watching for resets");
  });
});

describe("latestLandedReset", () => {
  it("skips a reset still on its way and dates a scheduled one by when it landed", () => {
    const events = [
      event({ id: "incoming", announcedAt: "2026-08-13T11:00:00Z", occursAt: "2026-08-13T15:00:00Z" }),
      event({ id: "scheduled", announcedAt: "2026-08-09T09:00:00Z", occursAt: "2026-08-12T17:00:00Z" }),
      event({ id: "surprise", announcedAt: "2026-08-11T10:00:00Z" }),
    ];
    const landed = latestLandedReset(events, now);
    expect(landed?.event.id).toBe("scheduled");
    expect(landed?.at).toBe(Date.parse("2026-08-12T17:00:00Z"));
  });

  it("counts a scheduled reset that landed recently as recent, not by its old announcement", () => {
    const events = [
      event({ id: "scheduled", announcedAt: "2026-08-08T09:00:00Z", occursAt: "2026-08-12T17:00:00Z" }),
    ];
    expect(tiboStatus(events, now).label).toBe("Recently reset");
  });
});

describe("local detections stay with their provider and account", () => {
  it("keeps another provider's detection out of the Codex banner", () => {
    const devin = event({ id: "d", source: "detected", provider: "devin", scopeId: "s" });
    const codex = event({ id: "c", source: "detected", provider: "codex", scopeId: "s" });
    const legacy = event({ id: "l", source: "detected" });
    const announced = event({ id: "t" });
    expect(codexEvents([devin, codex, legacy, announced]).map((e) => e.id)).toEqual(["c", "t"]);
  });

  it("drops a detection from an account that is no longer on screen but keeps announcements", () => {
    const old = event({ id: "old", source: "detected", provider: "codex", scopeId: "scope-a" });
    const current = event({ id: "cur", source: "detected", provider: "codex", scopeId: "scope-b" });
    const unscoped = event({ id: "none", source: "detected", provider: "codex" });
    const announced = event({ id: "t" });
    expect(
      eventsForScopes([old, current, unscoped, announced], new Set(["scope-b"])).map((e) => e.id),
    ).toEqual(["cur", "t"]);
  });
});
