import { invoke } from "@tauri-apps/api/core";
import type { ResetEvent } from "../../types/codex";
import {
  canPostInBackground,
  getNotificationStatus,
  postUsageNotification,
  requestNotificationPermission,
} from "../../lib/notificationDelivery";

// Reset notifications are chosen, worded and recorded by the backend
// (src-tauri/src/reset_feed/notify.rs). Older builds did that here and kept
// the delivered ids under this key, next to two copies of the feed.
const NOTIFIED_KEY = "codex-meter.notified-events.v1";
const RETIRED_KEYS = ["codex-meter.feed-cache.v1", "codex-meter.shared-reset-events.v1"];

let handover: Promise<boolean> | null = null;

/**
 * Hands the ids an older build delivered to the backend, once, so an
 * upgrade never repeats a notification. The key stays until the backend has
 * saved them; until then, nothing is sent from here either.
 */
function handOverNotifiedIds(): Promise<boolean> {
  handover ??= (async () => {
    // Missing or unreadable, there is nothing to hand over: the backend then
    // marks what is due at its first poll as delivered instead.
    let ids: string[] | null = null;
    try {
      const value: unknown = JSON.parse(localStorage.getItem(NOTIFIED_KEY) ?? "null");
      if (Array.isArray(value)) ids = value.filter((id): id is string => typeof id === "string");
    } catch {
      /* As above. */
    }
    if (ids !== null) {
      try {
        await invoke("import_notified_reset_ids", { ids });
      } catch {
        handover = null;
        return false;
      }
    }
    try {
      for (const key of [NOTIFIED_KEY, ...RETIRED_KEYS]) localStorage.removeItem(key);
    } catch {
      /* Nothing reads them any more. */
    }
    return true;
  })();
  return handover;
}

/**
 * Passes the resets detected on the accounts on screen to the backend, which
 * notifies the fresh ones like announcements: same record, same permission
 * rule, same reset-alert switch.
 */
export async function notifyDetectedResets(events: ResetEvent[]): Promise<void> {
  if (!(await handOverNotifiedIds())) return;
  const detected = events.filter((event) => event.source === "detected" && !event.sample);
  if (detected.length === 0) return;
  await invoke("notify_detected_resets", { events: detected }).catch(() => undefined);
}

/** "Plus, Pro" or "All paid plans", when the post said who it covers. */
export function planSummary(event: ResetEvent): string | null {
  return event.plansAffected?.length ? event.plansAffected.join(", ") : null;
}

export type TestNotificationResult = "sent" | "denied" | "failed" | "unavailable";

/**
 * Sends a sample alert so a muted or denied permission shows up now, not on
 * reset day. "sent" means the system accepted it; Focus can still hide it.
 * This is an explicit user action, so it may ask for permission.
 */
export async function sendTestNotification(): Promise<TestNotificationResult> {
  if (!("__TAURI_INTERNALS__" in window)) return "unavailable";
  let { permission } = await getNotificationStatus();
  if (permission === "notDetermined") permission = (await requestNotificationPermission()).permission;
  if (permission === "unavailable") return "unavailable";
  if (!canPostInBackground(permission)) return "denied";
  try {
    await postUsageNotification(
      "test",
      "UsageBar notifications work",
      "You'll hear about Tibo's resets and your usage alerts like this.",
    );
    return "sent";
  } catch {
    return "failed";
  }
}
