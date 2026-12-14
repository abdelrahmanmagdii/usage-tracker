import { describe, expect, it } from "vitest";
import { bucketTier, mostUrgent, rankProviders, type RankedProvider } from "./urgency";
import type { RateLimitBucket } from "../types/codex";

const bucket = (id: string, remaining: number, reached = false): RateLimitBucket => ({
  id,
  limitId: id,
  windowKind: "primary",
  usedPercent: 100 - remaining,
  remainingPercent: remaining,
  reached,
});
const noPace = () => null;

describe("bucketTier", () => {
  it("follows the meter tone thresholds, with a pace run-out between low and fine", () => {
    expect(bucketTier(bucket("a", 80, true), null)).toBe(0);
    expect(bucketTier(bucket("a", 5), null)).toBe(0);
    expect(bucketTier(bucket("a", 30), null)).toBe(1);
    expect(bucketTier(bucket("a", 30), 123)).toBe(1);
    expect(bucketTier(bucket("a", 70), 123)).toBe(2);
    expect(bucketTier(bucket("a", 31), null)).toBe(3);
  });
});

describe("mostUrgent", () => {
  it("picks the lowest window when none is on pace to run out", () => {
    expect(mostUrgent([bucket("5h", 82), bucket("week", 53)], noPace)?.bucket.id).toBe("week");
  });

  it("puts a healthy window that runs out before its reset above a lower healthy one", () => {
    const top = mostUrgent([bucket("week", 40), bucket("5h", 60)], (b) => (b.id === "5h" ? 1_000 : null));
    expect(top?.bucket.id).toBe("5h");
    expect(top?.runOutAt).toBe(1_000);
  });

  it("keeps a low window above a healthy one that runs out at pace", () => {
    expect(mostUrgent([bucket("week", 20), bucket("5h", 60)], (b) => (b.id === "5h" ? 1_000 : null))?.bucket.id).toBe("week");
  });

  it("returns null without windows", () => {
    expect(mostUrgent([], noPace)).toBeNull();
  });
});

describe("rankProviders", () => {
  const entry = (id: string, remaining: number | null, live = true): RankedProvider => ({
    id,
    live,
    top: remaining === null ? null : mostUrgent([bucket(id, remaining)], noPace),
  });

  it("orders live readings by urgency, then last-known ones, then tools without numbers", () => {
    const ranked = rankProviders([
      entry("codex", 82),
      entry("claude", 9),
      entry("cursor", null),
      entry("devin", 4, false),
      entry("opencode", 40),
    ]);
    expect(ranked.map((p) => p.id)).toEqual(["claude", "opencode", "codex", "devin", "cursor"]);
  });

  it("keeps the incoming order between equals", () => {
    expect(rankProviders([entry("codex", 50), entry("claude", 50), entry("cursor", null), entry("devin", null)]).map((p) => p.id))
      .toEqual(["codex", "claude", "cursor", "devin"]);
  });
});
