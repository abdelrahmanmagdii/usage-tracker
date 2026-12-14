import type { RateLimitBucket } from "../types/codex";

/**
 * How pressing a quota window is, most pressing first:
 * 0 — used up or nearly (≤5% left), 1 — low (≤30% left), 2 — still
 * healthy but runs out before it resets at the current pace, 3 — fine. The
 * percentage cut-offs are the meters' own tone thresholds (`meterTone`), so
 * a red or amber row is never listed below a calm one.
 */
export type UrgencyTier = 0 | 1 | 2 | 3;

export type BucketUrgency = {
  bucket: RateLimitBucket;
  tier: UrgencyTier;
  /** When the current pace uses the window up before it resets (epoch ms). */
  runOutAt: number | null;
};

export function bucketTier(bucket: RateLimitBucket, runOutAt: number | null): UrgencyTier {
  const remaining = Math.round(bucket.remainingPercent);
  if (bucket.reached || remaining <= 5) return 0;
  if (remaining <= 30) return 1;
  if (runOutAt !== null) return 2;
  return 3;
}

function compareBuckets(a: BucketUrgency, b: BucketUrgency): number {
  if (a.tier !== b.tier) return a.tier - b.tier;
  if (a.runOutAt !== null && b.runOutAt !== null && a.runOutAt !== b.runOutAt) {
    return a.runOutAt - b.runOutAt;
  }
  return a.bucket.remainingPercent - b.bucket.remainingPercent;
}

/** The provider's most pressing window, or null when it has none. */
export function mostUrgent(
  buckets: readonly RateLimitBucket[],
  runOutFor: (bucket: RateLimitBucket) => number | null,
): BucketUrgency | null {
  let best: BucketUrgency | null = null;
  for (const bucket of buckets) {
    const runOutAt = runOutFor(bucket);
    const entry = { bucket, tier: bucketTier(bucket, runOutAt), runOutAt };
    if (!best || compareBuckets(entry, best) < 0) best = entry;
  }
  return best;
}

export type RankedProvider = {
  id: string;
  /** A connected, recent reading. Stale numbers rank below live ones. */
  live: boolean;
  top: BucketUrgency | null;
};

/**
 * Providers ordered most pressing first: live readings by their worst
 * window, then last-known readings, then tools with no numbers at all
 * (signed out, failing, connecting). Ties keep the order they came in, so
 * the catalog order still decides between equals.
 */
export function rankProviders<T extends RankedProvider>(providers: readonly T[]): T[] {
  const group = (entry: T) => (entry.top ? (entry.live ? 0 : 1) : 2);
  return providers
    .map((entry, index) => ({ entry, index }))
    .sort((a, b) => {
      const byGroup = group(a.entry) - group(b.entry);
      if (byGroup) return byGroup;
      if (a.entry.top && b.entry.top) {
        const byUrgency = compareBuckets(a.entry.top, b.entry.top);
        if (byUrgency) return byUrgency;
      }
      return a.index - b.index;
    })
    .map(({ entry }) => entry);
}
