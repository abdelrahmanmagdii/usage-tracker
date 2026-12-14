import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { BellRing, Check, Settings2, X } from "lucide-react";
import { sendTestNotification, type TestNotificationResult } from "../features/tibo-watch/notifications";
import {
  AUTO_WINDOW,
  DEFAULT_PREFS,
  PROVIDER_CATALOG,
  alertThresholds,
  isVisible,
  normalizePrefs,
  trayWindow,
  withTrayWindow,
  withVisible,
  type AppPrefs,
  type ProviderId,
} from "../lib/providers";
import {
  getNotificationStatus,
  requestNotificationPermission,
  type NotificationStatus,
} from "../lib/notificationDelivery";
import { deviceName, isWindows, notificationSettings, trayName } from "../lib/platform";
import { useDialogFocus } from "./useDialogFocus";
import { AccountSettings } from "./AccountSettings";
import { CursorKeySetting } from "./CursorKeySetting";

/** Optional live updates: Connect puts UsageBar in a tool's status line (the
 * tool's user refresh does that), and Disconnect puts back the status line
 * the user had before. */
function StatusLineSetting({
  tool,
  provider,
  disconnectCommand,
}: {
  tool: string;
  provider: ProviderId;
  disconnectCommand: string;
}) {
  const [note, setNote] = useState<string | null>(null);
  const run = (command: string, args: Record<string, unknown> | undefined, done: string, failed: string) => {
    if (!inTauri()) return;
    void invoke(command, args).then(
      () => setNote(done),
      (reason) => setNote(typeof reason === "string" && reason ? reason : failed),
    );
  };
  return (
    <div className="setting-group">
      <span className="setting-label">{tool} status line</span>
      <p className="setting-hint">
        {tool} can update the meter live through its status line while you use it. Any status
        line you already have keeps working, and Disconnect puts it back.
      </p>
      <div className="setting-actions">
        <button
          className="secondary-button"
          onClick={() =>
            run("refresh_provider", { provider }, `Connected to ${tool}'s status line.`, "Could not connect.")
          }
        >
          Connect
        </button>
        <button
          className="secondary-button"
          onClick={() =>
            run(disconnectCommand, undefined, `Disconnected from ${tool}'s status line.`, "Could not disconnect.")
          }
        >
          Disconnect
        </button>
      </div>
      {note ? <p className="setting-hint" role="status">{note}</p> : null}
    </div>
  );
}

type TrayWindow = {
  id: string;
  label: string;
  usedPercent: number;
  durationMins?: number | null;
};

type TrayWindows = Record<ProviderId, TrayWindow[]>;

const PREVIEW_WINDOWS: TrayWindows = {
  codex: [
    { id: "codex:primary", label: "5-hour", usedPercent: 18 },
    { id: "codex:secondary", label: "Weekly", usedPercent: 36 },
  ],
  claude: [
    { id: "session:primary", label: "5-hour", usedPercent: 8 },
    { id: "weekly-all:secondary", label: "Weekly", usedPercent: 57 },
    { id: "weekly-scoped-fable:secondary", label: "Fable", usedPercent: 92 },
  ],
  cursor: [
    { id: "plan:primary", label: "Monthly", usedPercent: 41 },
    { id: "auto:secondary", label: "Auto", usedPercent: 12 },
  ],
  opencode: [
    { id: "rolling:primary", label: "5-hour", usedPercent: 18 },
    { id: "weekly:secondary", label: "Weekly", usedPercent: 27 },
    { id: "monthly:secondary", label: "Monthly", usedPercent: 11 },
  ],
  devin: [
    { id: "daily:primary", label: "Daily", usedPercent: 28 },
    { id: "weekly:secondary", label: "Weekly", usedPercent: 55 },
  ],
  antigravity: [
    { id: "gemini-5h:primary", label: "Gemini 5-hour", usedPercent: 15 },
    { id: "gemini-weekly:secondary", label: "Gemini weekly", usedPercent: 42 },
    { id: "3p-5h:primary", label: "Claude and GPT 5-hour", usedPercent: 8 },
    { id: "3p-weekly:secondary", label: "Claude and GPT weekly", usedPercent: 27 },
  ],
};

function inTauri(): boolean {
  return "__TAURI_INTERNALS__" in window;
}

function WindowPicker({
  title,
  windows,
  selected,
  onSelect,
}: {
  title: string;
  windows: TrayWindow[];
  selected: string;
  onSelect: (id: string) => void;
}) {
  if (windows.length === 0) return null;
  const options = [{ id: AUTO_WINDOW, label: "Most used", usedPercent: -1 }, ...windows];
  return (
    <div className="setting-group">
      <span className="setting-label">{title}</span>
      <div className="window-picker" role="radiogroup" aria-label={`${title} ${trayName} window`}>
        {options.map((option) => {
          const active = option.id === selected;
          return (
            <button
              key={option.id}
              className={`window-option${active ? " selected" : ""}`}
              role="radio"
              aria-checked={active}
              onClick={() => onSelect(option.id)}
            >
              <span className="window-option-name">{option.label}</span>
              {option.usedPercent >= 0 ? (
                <span className="window-option-value">{Math.round(100 - option.usedPercent)}% left</span>
              ) : (
                <span className="window-option-value muted">auto</span>
              )}
              {active ? <Check size={14} aria-hidden="true" /> : null}
            </button>
          );
        })}
      </div>
    </div>
  );
}

/**
 * A draft threshold as the backend accepts it: a whole percent from 1 to
 * 100. parseInt would read "12.5" as 12 and "1e2" as 1 and save a level the
 * user never typed, so anything that is not exactly a whole number is null.
 */
export function parseThreshold(draft: string): number | null {
  const trimmed = draft.trim();
  if (!/^\d{1,3}$/.test(trimmed)) return null;
  const value = Number(trimmed);
  return value >= 1 && value <= 100 ? value : null;
}

/**
 * The full threshold list with one level replaced, deduped and ascending,
 * as `set_usage_alert_thresholds` stores it. The other levels are kept: the
 * backend allows up to four, and rebuilding from just the two fields shown
 * here used to drop any level in between.
 */
export function replaceThreshold(current: number[], index: number, value: number): number[] {
  const next = [...current];
  next[index] = value;
  return [...new Set(next)].sort((a, b) => a - b);
}

/** A percent field that commits on blur/Enter, so typing "9" mid-edit does
 * not persist a stray threshold. Invalid drafts are simply discarded. */
function ThresholdField({
  label,
  percent,
  onCommit,
}: {
  label: string;
  percent: number;
  onCommit: (next: number) => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const commit = () => {
    if (draft === null) return;
    setDraft(null);
    const parsed = parseThreshold(draft);
    if (parsed !== null && parsed !== percent) onCommit(parsed);
  };
  return (
    <label className="threshold-field">
      <span className="threshold-field-label">{label}</span>
      <input
        type="number"
        min={1}
        max={100}
        step={1}
        value={draft ?? String(percent)}
        onChange={(event) => setDraft(event.target.value)}
        onBlur={commit}
        onKeyDown={(event) => {
          if (event.key === "Enter") event.currentTarget.blur();
        }}
      />
      <span className="threshold-field-unit" aria-hidden="true">%</span>
    </label>
  );
}

function Toggle({
  label,
  detail,
  checked,
  onChange,
}: {
  label: string;
  detail: string;
  checked: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <button
      className={`setting-toggle${checked ? " is-on" : ""}`}
      role="switch"
      aria-checked={checked}
      onClick={() => onChange(!checked)}
    >
      <span>
        <strong>{label}</strong>
        <small>{detail}</small>
      </span>
      <span className="switch-track" aria-hidden="true">
        <i />
      </span>
    </button>
  );
}

export function SettingsModal({
  onClose,
  onShowGuide,
}: {
  onClose: () => void;
  onShowGuide: () => void;
}) {
  const [prefs, setPrefs] = useState<AppPrefs>(DEFAULT_PREFS);
  const [windows, setWindows] = useState<TrayWindows>(() =>
    inTauri()
      ? { codex: [], claude: [], cursor: [], opencode: [], devin: [], antigravity: [] }
      : PREVIEW_WINDOWS,
  );
  const [autostart, setAutostart] = useState(false);
  const [testResult, setTestResult] = useState<TestNotificationResult | "sending" | null>(null);
  const [notification, setNotification] = useState<NotificationStatus | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const dialogRef = useRef<HTMLElement>(null);
  useDialogFocus(dialogRef);

  const refreshNotification = useCallback(() => {
    if (!inTauri()) return;
    void getNotificationStatus().then(setNotification);
  }, []);

  // The permission lives in System Settings, so re-read it whenever the user
  // comes back to this window.
  useEffect(() => {
    refreshNotification();
    window.addEventListener("focus", refreshNotification);
    return () => window.removeEventListener("focus", refreshNotification);
  }, [refreshNotification]);

  useEffect(() => {
    if (!inTauri()) {
      setWindows(PREVIEW_WINDOWS);
      return;
    }
    // A prefs broadcast is always newer than the initial read, so a read that
    // resolves after one must not roll the sheet back to the older snapshot.
    let broadcastSeen = false;
    void invoke<AppPrefs>("get_app_prefs")
      .then((next) => {
        if (!broadcastSeen) setPrefs(normalizePrefs(next));
      })
      .catch(() => undefined);
    void invoke<TrayWindows>("get_tray_windows")
      .then(setWindows)
      .catch(() => undefined);
    void invoke<boolean>("get_autostart").then(setAutostart).catch(() => undefined);
    const unlisten = listen<AppPrefs>("usagebar://prefs", (event) => {
      broadcastSeen = true;
      setPrefs(normalizePrefs(event.payload));
      // Launch at Login lives with the OS, not in the prefs payload, but the
      // tray menu's toggle also broadcasts prefs: re-read it so an open sheet
      // follows a change made from the menu bar.
      void invoke<boolean>("get_autostart").then(setAutostart).catch(() => undefined);
    });
    // The tray menu can fail to save too; the backend re-broadcasts the
    // stored prefs (which flips the switch back) and sends this note.
    const unlistenError = listen<unknown>("usagebar://prefs-error", (event) => {
      if (typeof event.payload === "string") setSaveError(event.payload);
    });
    return () => {
      void unlisten.then((off) => off());
      void unlistenError.then((off) => off());
    };
  }, []);

  // Every control updates optimistically, then saves. A save the backend
  // rejects (or an IPC failure) re-reads the stored prefs, so the sheet
  // never keeps showing a choice that was not saved.
  const save = useCallback((command: string, args: Record<string, unknown>) => {
    if (!inTauri()) return;
    setSaveError(null);
    void invoke(command, args).catch((reason) => {
      setSaveError(
        typeof reason === "string" && reason ? reason : "Could not save the change. Your previous setting is still in effect.",
      );
      return invoke<AppPrefs>("get_app_prefs")
        .then((stored) => setPrefs(normalizePrefs(stored)))
        .catch(() => undefined);
    });
  }, []);

  const chooseWindow = useCallback((provider: ProviderId, window: string) => {
    setPrefs((current) => withTrayWindow(current, provider, window));
    save("set_tray_window", { provider, window });
  }, [save]);

  const setToolVisible = useCallback((provider: ProviderId, visible: boolean) => {
    setPrefs((current) => withVisible(current, provider, visible));
    save("set_provider_visible", { provider, visible });
  }, [save]);

  const commitThreshold = useCallback((current: number[], index: number, value: number) => {
    const next = replaceThreshold(current, index, value);
    setPrefs((prefsNow) => ({ ...prefsNow, usageAlertThresholds: next }));
    save("set_usage_alert_thresholds", { thresholds: next });
  }, [save]);

  const setPref = useCallback(
    (
      key: "resetAlerts" | "denseLayout" | "usageAlerts" | "paceAlerts" | "combinedTray",
      command: string,
      next: boolean,
    ) => {
      setPrefs((current) => ({ ...current, [key]: next }));
      save(command, { enabled: next });
    },
    [save],
  );

  const testMessage: Record<TestNotificationResult | "sending", string> = {
    sending: "Sending…",
    sent: isWindows
      ? "Accepted by Windows. Focus Assist can still hide the banner."
      : "Accepted by macOS. Focus can still hide the banner.",
    denied: `Notifications are off for UsageBar. Turn them on in ${notificationSettings}.`,
    failed: "The system did not accept the test notification.",
    unavailable: "Couldn't send a notification from this build.",
  };

  const permissionMessage: Record<NotificationStatus["permission"], string | null> = {
    granted: "Notifications are allowed for UsageBar.",
    notDetermined: "Notifications are not enabled yet.",
    denied: `Notifications are blocked. Turn them on in ${notificationSettings} › UsageBar.`,
    unavailable: "Notifications are unavailable in this build.",
    unknown: "This system does not report notification permission.",
  };

  const visibleCount = PROVIDER_CATALOG.filter((tool) => isVisible(prefs, tool.id)).length;
  const thresholds = alertThresholds(prefs);
  // A single stored level fills both fields; editing one then adds a level
  // beside it instead of replacing the only one.
  const thresholdSlots = thresholds.length === 1 ? [thresholds[0], thresholds[0]] : thresholds;
  const levels = thresholds.map((t) => `${t}%`);
  const levelList = levels.length > 1 ? `${levels.slice(0, -1).join(", ")} and ${levels[levels.length - 1]}` : levels[0];
  const alertDetail = `Get notified at ${levelList} used, and when a limit resets.`;

  return (
    <div
      className="modal-scrim"
      role="presentation"
      onMouseDown={(event) => event.target === event.currentTarget && onClose()}
    >
      <section
        ref={dialogRef}
        className="sheet-modal settings-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="settings-title"
        tabIndex={-1}
      >
        <header>
          <div>
            <span className="eyebrow">PREFERENCES</span>
            <h2 id="settings-title">
              <Settings2 size={15} aria-hidden="true" /> Settings
            </h2>
          </div>
          <button className="icon-button" onClick={onClose} aria-label="Close settings">
            <X size={17} />
          </button>
        </header>

        <div className="settings-body">
          {saveError ? (
            <p className="setting-hint is-warning" role="alert">
              {saveError}
            </p>
          ) : null}
          <p className="settings-intro">
            Choose which tools to track. Hidden tools stay off the {trayName} and
            are not polled. Each visible meter can follow a specific quota
            window, or whichever one you are closest to using up.
          </p>

          <div className="setting-group">
            <span className="setting-label">Tools</span>
            {PROVIDER_CATALOG.map((tool) => {
              const on = isVisible(prefs, tool.id);
              const found = windows[tool.id].length > 0;
              const detail = on
                ? found
                  ? `Shown in the popover and ${trayName}.`
                  : tool.id === "cursor"
                    ? "On. Reads usage with the API key below."
                    : `On — looking for a login on this ${deviceName}.`
                : tool.offNote ?? "Hidden. Turn on to track this tool.";
              return (
                <Fragment key={tool.id}>
                  <Toggle
                    label={tool.label}
                    detail={detail}
                    checked={on}
                    onChange={(next) => setToolVisible(tool.id, next)}
                  />
                  {tool.id === "cursor" && on ? <CursorKeySetting /> : null}
                </Fragment>
              );
            })}
          </div>

          <AccountSettings />

          {isVisible(prefs, "claude") ? (
            <StatusLineSetting
              tool="Claude Code"
              provider="claude"
              disconnectCommand="disconnect_claude_statusline"
            />
          ) : null}
          {isVisible(prefs, "antigravity") ? (
            <StatusLineSetting
              tool="Antigravity CLI"
              provider="antigravity"
              disconnectCommand="disconnect_antigravity_statusline"
            />
          ) : null}

          {PROVIDER_CATALOG.map((tool) =>
            isVisible(prefs, tool.id) ? (
              <WindowPicker
                key={`${tool.id}-windows`}
                title={`${tool.label} meter`}
                windows={windows[tool.id]}
                selected={trayWindow(prefs, tool.id)}
                onSelect={(id) => chooseWindow(tool.id, id)}
              />
            ) : null,
          )}

          <div className="setting-group">
            <span className="setting-label">Menu bar</span>
            <div className="layout-choice" role="radiogroup" aria-label="Menu bar layout">
              {[
                { value: true, name: "Compact", detail: "Every visible meter in one icon." },
                { value: false, name: "Extended", detail: "One icon per tool." },
              ].map((option) => {
                const active = prefs.combinedTray === option.value;
                return (
                  <button
                    key={option.name}
                    className={`layout-option${active ? " selected" : ""}`}
                    role="radio"
                    aria-checked={active}
                    onClick={() => setPref("combinedTray", "set_combined_tray", option.value)}
                  >
                    <strong>{option.name}</strong>
                    <small>{option.detail}</small>
                    {active ? <Check size={14} aria-hidden="true" /> : null}
                  </button>
                );
              })}
            </div>
            <Toggle
              label="Compact cards"
              detail="One row per quota window, so several tools fit without scrolling."
              checked={prefs.denseLayout}
              onChange={(next) => setPref("denseLayout", "set_dense_layout", next)}
            />
            <p className="setting-hint">
              {visibleCount > 2
                ? `With several tools on, Compact is much less likely to be hidden when the ${trayName} is crowded.`
                : `Compact is less likely to be hidden when the ${trayName} is crowded.`}
            </p>
          </div>

          <div className="setting-group">
            <span className="setting-label">General</span>
            <Toggle
              label="Usage alerts"
              detail={alertDetail}
              checked={prefs.usageAlerts}
              onChange={(next) => setPref("usageAlerts", "set_usage_alerts", next)}
            />
            {prefs.usageAlerts ? (
              <div className="threshold-editor">
                <ThresholdField
                  label="Warn at"
                  percent={thresholdSlots[0]}
                  onCommit={(value) => commitThreshold(thresholdSlots, 0, value)}
                />
                <ThresholdField
                  label="Last call at"
                  percent={thresholdSlots[thresholdSlots.length - 1]}
                  onCommit={(value) => commitThreshold(thresholdSlots, thresholdSlots.length - 1, value)}
                />
              </div>
            ) : null}
            {prefs.usageAlerts ? (
              <Toggle
                label="Pace alerts"
                detail="Get notified when your recent pace would use up a limit well before it resets."
                checked={prefs.paceAlerts}
                onChange={(next) => setPref("paceAlerts", "set_pace_alerts", next)}
              />
            ) : null}
            <Toggle
              label="Reset alerts"
              detail="Get notified when Tibo announces a Codex reset, and again when it lands."
              checked={prefs.resetAlerts}
              onChange={(next) => setPref("resetAlerts", "set_reset_alerts", next)}
            />
            <div className="test-notification">
              {notification ? (
                <p
                  className={`setting-hint${notification.permission === "denied" ? " is-warning" : ""}`}
                  role="status"
                >
                  {permissionMessage[notification.permission]}
                </p>
              ) : null}
              {notification?.permission === "notDetermined" ? (
                <button
                  className="secondary-button"
                  onClick={() => void requestNotificationPermission().then(setNotification)}
                >
                  <BellRing size={13} aria-hidden="true" /> Enable notifications
                </button>
              ) : null}
              <button
                className="secondary-button"
                disabled={testResult === "sending"}
                onClick={() => {
                  setTestResult("sending");
                  void sendTestNotification()
                    .then(setTestResult)
                    .finally(refreshNotification);
                }}
              >
                <BellRing size={13} aria-hidden="true" /> Send test notification
              </button>
              {notification?.lastError ? (
                <p className="setting-hint is-warning" role="status">
                  Last alert failed: {notification.lastError.message}
                </p>
              ) : null}
              {testResult ? (
                <p
                  className={`setting-hint${testResult === "denied" || testResult === "failed" ? " is-warning" : ""}`}
                  role="status"
                >
                  {testMessage[testResult]}
                </p>
              ) : null}
            </div>
            <Toggle
              label="Launch at login"
              detail="Start UsageBar when you log in."
              checked={autostart}
              onChange={(next) => {
                setAutostart(next);
                if (inTauri()) {
                  void invoke("set_autostart", { enabled: next }).catch(() => setAutostart(!next));
                }
              }}
            />
          </div>

          <button className="secondary-button settings-guide" onClick={onShowGuide}>
            Open setup guide
          </button>
        </div>
      </section>
    </div>
  );
}
