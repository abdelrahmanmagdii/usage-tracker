import { Diamond, Gem, MousePointer2, Sparkle, Sparkles, Terminal, type LucideIcon } from "lucide-react";
import type { CodexBackendState } from "../types/codex";
import { deviceName } from "./platform";

export const PROVIDER_IDS = ["codex", "claude", "cursor", "opencode", "devin", "antigravity", "gemini"] as const;
export type ProviderId = (typeof PROVIDER_IDS)[number];

export type ProviderPref = {
  visible?: boolean;
  trayWindow?: string;
};

export type AppPrefs = {
  usageAlerts: boolean;
  /**
   * "Runs out before it resets at this pace" notifications. Only fire while
   * `usageAlerts` is on too. The backend omits the key while it is on.
   */
  paceAlerts: boolean;
  /** Notifications when Tibo announces a reset. */
  resetAlerts: boolean;
  /** One-row quota cards instead of the roomy default. */
  denseLayout: boolean;
  combinedTray: boolean;
  onboardingComplete: boolean;
  /** Percent-used levels that fire a usage alert (ascending). */
  usageAlertThresholds?: number[];
  providers: Record<string, ProviderPref>;
};

export const AUTO_WINDOW = "auto";

export const DEFAULT_PREFS: AppPrefs = {
  usageAlerts: true,
  paceAlerts: true,
  resetAlerts: true,
  denseLayout: false,
  combinedTray: true,
  onboardingComplete: false,
  usageAlertThresholds: [80, 95],
  providers: {},
};

export function normalizePrefs(raw: Partial<AppPrefs> | null | undefined): AppPrefs {
  return {
    ...DEFAULT_PREFS,
    ...raw,
    // Serialized sparsely: missing means on, as in prefs.rs.
    paceAlerts: raw?.paceAlerts !== false,
    providers: raw?.providers ?? {},
  };
}

/** Alert levels as the settings UI wants them: ascending, finite, in range. */
export function alertThresholds(prefs: AppPrefs): number[] {
  const list = (prefs.usageAlertThresholds ?? [80, 95])
    .filter((t) => Number.isInteger(t) && t >= 1 && t <= 100)
    .sort((a, b) => a - b);
  return list.length ? [...new Set(list)] : [80, 95];
}

export type ProviderInfo = {
  id: ProviderId;
  label: string;
  accent: string;
  /** Glyph beside the section label. Codex has none: its section leads the
   * popover and carries the plain uppercase label. */
  icon: LucideIcon | null;
  /** The step that puts this tool on the popover ("Don't see your provider?"). */
  setup: string;
  /** Finishes "Showing the last known usage — …" once the stored login has
   * expired. Codex has none: ConnectionStateView owns its signed-out copy. */
  signedOutHint: string | null;
  /** Setup-guide status line: what UsageBar reads once connected, and the
   * step to take when the backend gave no diagnostic. */
  onboarding: { connected: string; signIn: string };
  /** Set for tools that are off until turned on: why, shown in Settings. */
  optInWarning?: string;
};

/**
 * Every provider the popover knows, in display order. App.tsx renders the
 * sections, the refresh-all button, the setup guide and the missing list
 * from this one table, so a new provider is one entry here plus its hook.
 */
export const PROVIDER_CATALOG: readonly ProviderInfo[] = [
  {
    id: "codex",
    label: "Codex",
    accent: "codex",
    icon: null,
    setup: "Install the Codex CLI, sign in, and leave codex on your PATH.",
    signedOutHint: null,
    onboarding: {
      connected: "Connected through the Codex app server",
      signIn: "Sign in with the codex CLI, then retry",
    },
  },
  {
    id: "claude",
    label: "Claude Code",
    accent: "claude",
    icon: Sparkles,
    setup: "Install Claude Code, then click Connect so its status line passes your usage to UsageBar.",
    signedOutHint: "Claude Code has not reported usage yet. Send a message in Claude Code and the meter updates on its own.",
    onboarding: {
      connected: "Updated by Claude Code's status line while you use it",
      signIn: "Click Connect to add UsageBar to Claude Code's status line",
    },
  },
  {
    id: "cursor",
    label: "Cursor",
    accent: "cursor",
    icon: MousePointer2,
    // deviceName, not "Mac": the Windows build shows this list too.
    setup: `Sign in through the Cursor app on this ${deviceName}.`,
    signedOutHint: "the stored Cursor login was rejected. Sign in through the Cursor app, then retry.",
    optInWarning:
      "Off by default. Turning it on sends the login the Cursor app keeps to Cursor's internal dashboard API. Cursor's terms forbid accessing internal parts of its service; no bans are known for this, but the risk is yours.",
    onboarding: {
      connected: "Reading the login kept by the Cursor app",
      signIn: "Sign in through the Cursor app",
    },
  },
  {
    id: "opencode",
    label: "OpenCode Go",
    accent: "opencode",
    icon: Terminal,
    setup: "In OpenCode, run /connect and choose OpenCode Go.",
    signedOutHint: "the stored OpenCode Go key was rejected. Sign in again with `/connect` and choose OpenCode Go.",
    onboarding: {
      connected: "Reading the OpenCode Go key from auth.json",
      signIn: "Sign in with /connect and choose OpenCode Go",
    },
  },
  {
    id: "devin",
    label: "Devin",
    accent: "devin",
    icon: Diamond,
    setup: `Sign in to the Devin CLI (devin auth login) or the Devin Desktop app on this ${deviceName}, then pick that source in Settings › Accounts. The CLI is the default.`,
    signedOutHint: "the Devin login you chose was rejected. Sign in again in that app (the Devin Desktop app, or `devin auth login` for the CLI).",
    optInWarning:
      "Off by default. Turning it on sends the key the Devin CLI keeps to an undocumented Cognition status endpoint. No rule against this is known, but it is not an official API.",
    onboarding: {
      connected: "Reading the login of the Devin source chosen in Settings",
      signIn: "Sign in to the Devin source chosen in Settings (CLI or Desktop)",
    },
  },
  {
    id: "antigravity",
    label: "Antigravity",
    accent: "antigravity",
    icon: Sparkle,
    setup: "Install Google's agy CLI 1.5.22 or newer and sign in. Click Connect for live updates from its status line while agy runs.",
    signedOutHint: "the agy CLI has not reported quota yet. Run agy update and sign in with Google, then click Retry.",
    onboarding: {
      connected: "Checked with agy usage every few minutes, and live from its status line",
      signIn: "Update agy to 1.5.22 or newer and sign in",
    },
  },
  {
    id: "gemini",
    label: "Gemini CLI",
    accent: "gemini",
    // Antigravity already wears the Sparkle, and two identical glyphs in one
    // popover read as one tool. The gem nods at the name instead.
    icon: Gem,
    setup: "UsageBar no longer reads Gemini CLI quota. Turn on Antigravity to track Gemini models.",
    signedOutHint: "UsageBar no longer reads Gemini CLI quota. Turn on Antigravity to track Gemini models.",
    optInWarning:
      "No longer reads quota: the only source is your Gemini CLI login sent to a private Google API, which Google forbids for third-party tools. Use Antigravity to track Gemini models.",
    onboarding: {
      connected: "Gemini CLI quota is no longer read; use Antigravity",
      signIn: "Turn on Antigravity to track Gemini models",
    },
  },
];

/** Claude reports "disconnected" until UsageBar is in its status line; its
 * Retry then connects it. */
export function retryLabel(state: CodexBackendState): string {
  return state.connection === "disconnected" ? "Connect" : "Retry";
}

/** The backend's command and event names, which follow one scheme per tool. */
export function providerChannels(id: ProviderId) {
  return {
    getCommand: `get_${id}_state`,
    refreshCommand: `refresh_${id}`,
    event: `${id}://state`,
  };
}

/**
 * The setup guide's line for one tool, or null when the tool is absent from
 * this machine. Codex is always listed: the guide is built around it, so a
 * missing Codex login is itself the step to show.
 */
export function onboardingStatus(
  info: ProviderInfo,
  state: CodexBackendState,
): { connected: boolean; detail: string; action: string } | null {
  if (info.id !== "codex" && state.connection === "cli_not_found") return null;
  const connected = state.connection === "connected";
  return {
    connected,
    detail: connected ? info.onboarding.connected : state.diagnostic ?? info.onboarding.signIn,
    action: retryLabel(state),
  };
}

/** Off until turned on in Settings (matching `OPT_IN` in prefs.rs): the tools
 * whose catalog entry carries an `optInWarning`. */
export function isVisible(prefs: AppPrefs, id: ProviderId): boolean {
  const pref = prefs.providers[id];
  const optIn = PROVIDER_CATALOG.some((info) => info.id === id && info.optInWarning);
  return optIn ? pref !== undefined && pref.visible !== false : pref?.visible !== false;
}

export function trayWindow(prefs: AppPrefs, id: ProviderId): string {
  return prefs.providers[id]?.trayWindow ?? AUTO_WINDOW;
}

export function withVisible(prefs: AppPrefs, id: ProviderId, visible: boolean): AppPrefs {
  return {
    ...prefs,
    providers: {
      ...prefs.providers,
      [id]: { ...prefs.providers[id], visible },
    },
  };
}

export function withTrayWindow(prefs: AppPrefs, id: ProviderId, window: string): AppPrefs {
  return {
    ...prefs,
    providers: {
      ...prefs.providers,
      [id]: { ...prefs.providers[id], trayWindow: window },
    },
  };
}

export function isPresent(state: CodexBackendState): boolean {
  return state.connection !== "cli_not_found" && state.connection !== "starting";
}

export function hasShownUsage(state: CodexBackendState): boolean {
  return state.updatedAt != null || state.rateLimits != null || state.usage != null;
}

/** A tool the user does not have must stay hidden. A refresh failure is not a new meter. */
export function stateAfterRefreshFailure(current: CodexBackendState, error: unknown): CodexBackendState {
  if (current.connection === "cli_not_found" || !hasShownUsage(current)) {
    return { connection: "cli_not_found" };
  }
  return {
    ...current,
    connection: "error",
    diagnostic: error instanceof Error ? error.message : String(error),
  };
}

export const PROVIDER_SETUP = Object.fromEntries(
  PROVIDER_CATALOG.map((provider) => [provider.id, provider.setup]),
) as Record<ProviderId, string>;

export type MissingProvider = {
  id: ProviderId;
  label: string;
  detail: string;
};

/** Providers the popover is not showing, with the step that brings each one back. */
export function missingProviders(
  prefs: AppPrefs,
  states: Partial<Record<ProviderId, CodexBackendState>>,
): MissingProvider[] {
  return PROVIDER_CATALOG.flatMap((provider) => {
    if (!isVisible(prefs, provider.id)) {
      return [{ id: provider.id, label: provider.label, detail: "Turn this meter on in Settings." }];
    }
    const state = states[provider.id];
    if (state?.connection === "cli_not_found") {
      // The backend knows which source is selected and why it came up empty,
      // so its note leads; the generic setup step follows.
      const note = state.diagnostic?.trim().replace(/\.?$/, ".");
      return [{ id: provider.id, label: provider.label, detail: note ? `${note} ${provider.setup}` : provider.setup }];
    }
    return [];
  });
}
