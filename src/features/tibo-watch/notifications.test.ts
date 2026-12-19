// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ResetEvent } from "../../types/codex";
import type { NotificationPermissionState } from "../../lib/notificationDelivery";

const delivery = vi.hoisted(() => ({
  permission: "granted" as NotificationPermissionState,
  getNotificationStatus: vi.fn(),
  requestNotificationPermission: vi.fn(),
  postUsageNotification: vi.fn(),
}));
vi.mock("../../lib/notificationDelivery", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/notificationDelivery")>()),
  getNotificationStatus: delivery.getNotificationStatus,
  requestNotificationPermission: delivery.requestNotificationPermission,
  postUsageNotification: delivery.postUsageNotification,
}));
const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

// Choosing, wording and recording reset notifications is the backend's
// (src-tauri/src/reset_feed/notify.rs); this covers the hand-over to it.

const NOTIFIED_KEY = "codex-meter.notified-events.v1";

function event(partial: Partial<ResetEvent> & { id: string }): ResetEvent {
  return { announcedAt: "2026-08-13T11:30:00Z", source: "tibo", ...partial };
}

const calls = (command: string) => invoke.mock.calls.filter(([name]) => name === command).map(([, args]) => args);

/** The hand-over happens once per page, so each test gets a fresh module. */
async function load() {
  vi.resetModules();
  return import("./notifications");
}

describe("notifyDetectedResets", () => {
  beforeEach(() => {
    localStorage.clear();
    invoke.mockReset().mockResolvedValue(undefined);
  });

  it("passes on only real local detections", async () => {
    const { notifyDetectedResets } = await load();
    const detected = event({ id: "detected-1", source: "detected", provider: "codex", scopeId: "s" });
    await notifyDetectedResets([event({ id: "tibo-1" }), detected, event({ id: "s", source: "detected", sample: true })]);
    expect(calls("notify_detected_resets")).toEqual([{ events: [detected] }]);
  });

  it("asks nothing of the backend when nothing was detected", async () => {
    const { notifyDetectedResets } = await load();
    await notifyDetectedResets([event({ id: "tibo-1" })]);
    expect(invoke).not.toHaveBeenCalled();
  });

  it("hands an older build's delivered ids over once, then forgets them and the old feed copies", async () => {
    localStorage.setItem(NOTIFIED_KEY, JSON.stringify(["tibo-1", 7, "announced:2026-08-13T11:30:00.000Z"]));
    localStorage.setItem("codex-meter.feed-cache.v1", "[]");
    localStorage.setItem("codex-meter.shared-reset-events.v1", "[]");
    const { notifyDetectedResets } = await load();
    await notifyDetectedResets([]);
    await notifyDetectedResets([event({ id: "detected-1", source: "detected" })]);
    expect(calls("import_notified_reset_ids")).toEqual([{ ids: ["tibo-1", "announced:2026-08-13T11:30:00.000Z"] }]);
    // The ids are in before any detection is passed on.
    expect(invoke.mock.calls.map(([name]) => name)).toEqual(["import_notified_reset_ids", "notify_detected_resets"]);
    expect(Object.keys(localStorage)).toEqual([]);
  });

  it("keeps the ids, and sends nothing, until the backend has saved them", async () => {
    localStorage.setItem(NOTIFIED_KEY, JSON.stringify(["tibo-1"]));
    invoke.mockRejectedValueOnce("Could not save delivered reset alerts");
    const { notifyDetectedResets } = await load();
    const detected = event({ id: "detected-1", source: "detected" });
    await notifyDetectedResets([detected]);
    expect(calls("notify_detected_resets")).toEqual([]);
    expect(localStorage.getItem(NOTIFIED_KEY)).toBe('["tibo-1"]');
    await notifyDetectedResets([detected]);
    expect(calls("import_notified_reset_ids")).toHaveLength(2);
    expect(calls("notify_detected_resets")).toHaveLength(1);
    expect(localStorage.getItem(NOTIFIED_KEY)).toBeNull();
  });

  it("hands nothing over when there is no readable record, so the backend seeds its own", async () => {
    localStorage.setItem(NOTIFIED_KEY, "{ not json");
    const { notifyDetectedResets } = await load();
    await notifyDetectedResets([]);
    expect(calls("import_notified_reset_ids")).toEqual([]);
    expect(localStorage.getItem(NOTIFIED_KEY)).toBeNull();
  });
});

describe("test notification", () => {
  beforeEach(() => {
    delivery.permission = "granted";
    delivery.getNotificationStatus.mockReset().mockImplementation(async () => ({
      permission: delivery.permission,
      lastError: null,
    }));
    delivery.requestNotificationPermission.mockReset().mockImplementation(async () => ({
      permission: delivery.permission,
      lastError: null,
    }));
    delivery.postUsageNotification.mockReset().mockResolvedValue(undefined);
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  });

  afterEach(() => {
    Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
  });

  it("is denied without posting when permission is denied", async () => {
    const { sendTestNotification } = await load();
    delivery.permission = "denied";
    expect(await sendTestNotification()).toBe("denied");
    expect(delivery.requestNotificationPermission).not.toHaveBeenCalled();
    expect(delivery.postUsageNotification).not.toHaveBeenCalled();
  });

  it("asks once when permission is undetermined, then reports a refusal as denied", async () => {
    const { sendTestNotification } = await load();
    delivery.permission = "notDetermined";
    delivery.requestNotificationPermission.mockResolvedValueOnce({ permission: "denied", lastError: null });
    expect(await sendTestNotification()).toBe("denied");
    expect(delivery.requestNotificationPermission).toHaveBeenCalledTimes(1);
    expect(delivery.postUsageNotification).not.toHaveBeenCalled();
  });

  it("posts after a grant and reports acceptance", async () => {
    const { sendTestNotification } = await load();
    delivery.permission = "notDetermined";
    delivery.requestNotificationPermission.mockResolvedValueOnce({ permission: "granted", lastError: null });
    expect(await sendTestNotification()).toBe("sent");
    expect(delivery.postUsageNotification.mock.calls[0][0]).toBe("test");
  });

  it("reports a failed post and an unavailable build", async () => {
    const { sendTestNotification } = await load();
    delivery.postUsageNotification.mockRejectedValueOnce("nope");
    expect(await sendTestNotification()).toBe("failed");
    delivery.permission = "unavailable";
    expect(await sendTestNotification()).toBe("unavailable");
  });
});
