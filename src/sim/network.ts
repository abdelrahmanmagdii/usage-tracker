/**
 * Browser-boundary stubs: `fetch` and `Notification` (what
 * @tauri-apps/plugin-notification uses on desktop). Nothing leaves the page:
 * any cross-origin request is refused and logged, so a simulation is offline
 * and repeatable. (The reset feeds are fetched by the backend, so the
 * simulated backend serves them: `resetFeedFixture` in backend.ts.)
 */

export function installFetch(log: (message: string) => void): void {
  const realFetch = window.fetch.bind(window);
  window.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url, location.href);
    if (url.origin === location.origin) return realFetch(input, init);
    log(`blocked network request: ${url.href}`);
    throw new TypeError(`UsageBar simulator blocked ${url.host}`);
  };
}

export type SimNotification = { title: string; body?: string };

/** A desktop `Notification` that records instead of showing. */
export function installNotifications(
  permission: NotificationPermission,
  record: (notification: SimNotification) => void,
): void {
  let current: NotificationPermission = permission;
  class SimNotificationImpl extends EventTarget {
    static get permission(): NotificationPermission {
      return current;
    }
    static async requestPermission(): Promise<NotificationPermission> {
      if (current === "default") current = "granted";
      return current;
    }
    readonly title: string;
    readonly body: string;
    constructor(title: string, options?: NotificationOptions) {
      super();
      this.title = title;
      this.body = options?.body ?? "";
      record({ title, body: this.body });
    }
    close(): void {}
  }
  Object.defineProperty(window, "Notification", { value: SimNotificationImpl, configurable: true, writable: true });
}
