export function relativeTime(isoDate?: string, nowMs = Date.now()): string {
  if (!isoDate) return "No reset sightings yet";
  const at = Date.parse(isoDate);
  // A malformed timestamp (hand-edited feed entry, corrupt cache) used to
  // render as "NaNm ago"; treat it like a missing one.
  if (!Number.isFinite(at)) return "No reset sightings yet";
  const elapsed = Math.max(0, nowMs - at);
  const hours = Math.floor(elapsed / 3_600_000);
  const days = Math.floor(hours / 24);
  if (days > 0) return `${days}d ${hours % 24}h ago`;
  if (hours > 0) return `${hours}h ago`;
  const minutes = Math.max(1, Math.floor(elapsed / 60_000));
  return `${minutes}m ago`;
}

/**
 * How long ago a meter last got real numbers, from a unix timestamp in seconds
 * (what the backend stores in `updatedAt`). Used to say plainly when a tile is
 * showing last-known usage rather than current usage.
 */
export function describeAge(updatedAtSeconds?: number | null, nowMs = Date.now()): string | null {
  if (typeof updatedAtSeconds !== "number" || !Number.isFinite(updatedAtSeconds)) return null;
  const elapsed = Math.max(0, nowMs / 1_000 - updatedAtSeconds);
  const minutes = Math.floor(elapsed / 60);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

/** Compact human lead time, e.g. "45m", "2h 15m", "2 days". */
export function formatLeadTime(ms: number): string {
  // Callers subtract parsed timestamps; never print "NaNm" for a bad one.
  if (!Number.isFinite(ms)) return "soon";
  const minutes = Math.max(1, Math.round(ms / 60_000));
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  if (hours < 24) return rest > 0 ? `${hours}h ${rest}m` : `${hours}h`;
  const days = Math.floor(hours / 24);
  return days === 1 ? "1 day" : `${days} days`;
}

/** Matches the tray's stale marker (`TRAY_STALE_AFTER_SECS`): two
 * background intervals, so a healthy meter waiting for its next check every
 * 15 minutes never reads as stale. */
export const STALE_AFTER_SECS = 30 * 60;

/**
 * Whether a provider's numbers describe usage right now: it is connected and
 * its last reading is not stale. A pace projection from anything else
 * extrapolates a burn rate the app can no longer see (a failing refresh, a
 * signed-out tool, a reading from an hour ago) and would read as a warning
 * about the present.
 */
export function isLiveReading(
  connection: string,
  updatedAtSeconds: number | null | undefined,
  nowMs: number,
): boolean {
  if (connection !== "connected") return false;
  const age = freshness(updatedAtSeconds, nowMs);
  return age !== null && !age.stale;
}

/** "Updated 2m ago", flagged stale once a reading is older than 30 minutes. */
export function freshness(
  updatedAtSeconds?: number | null,
  nowMs = Date.now(),
): { label: string; stale: boolean } | null {
  const age = describeAge(updatedAtSeconds, nowMs);
  if (!age || typeof updatedAtSeconds !== "number") return null;
  const stale = nowMs / 1_000 - updatedAtSeconds >= STALE_AFTER_SECS;
  return { label: age === "just now" ? "Updated just now" : `Updated ${age}`, stale };
}
