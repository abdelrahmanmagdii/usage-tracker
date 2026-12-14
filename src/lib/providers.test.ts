import { describe, expect, it } from "vitest";
import {
  DEFAULT_PREFS,
  PROVIDER_CATALOG,
  PROVIDER_IDS,
  PROVIDER_SETUP,
  missingProviders,
  normalizePrefs,
  onboardingStatus,
  providerChannels,
  isOptIn,
  isVisible,
  quotaAccess,
  stateAfterRefreshFailure,
  withTrayWindow,
  withVisible,
  type ProviderId,
} from "./providers";
import { deviceName } from "./platform";
import accessFile from "../../src-tauri/providers.json";

const providerById = (id: ProviderId) => PROVIDER_CATALOG.find((provider) => provider.id === id)!;

describe("stateAfterRefreshFailure", () => {
  it("hides a meter that has never shown usage", () => {
    expect(stateAfterRefreshFailure({ connection: "starting" }, new Error("nope")).connection).toBe(
      "cli_not_found",
    );
  });

  it("keeps a Codex history that only has usage", () => {
    const next = stateAfterRefreshFailure(
      { connection: "connected", usage: { summary: { lifetimeTokens: 10 } } },
      new Error("offline"),
    );
    expect(next.connection).toBe("error");
    expect(next.usage).toEqual({ summary: { lifetimeTokens: 10 } });
    expect(next.diagnostic).toBe("offline");
  });

  it("stays hidden after a missing provider throws", () => {
    const next = stateAfterRefreshFailure(
      { connection: "cli_not_found", updatedAt: 10, rateLimits: { ok: true } },
      new Error("status -25293"),
    );
    expect(next).toEqual({ connection: "cli_not_found" });
  });
});

describe("missingProviders", () => {
  it("lists a tool with no login and a tool turned off in Settings", () => {
    const prefs = withVisible(DEFAULT_PREFS, "devin", false);
    const missing = missingProviders(prefs, {
      codex: { connection: "connected" },
      claude: { connection: "cli_not_found" },
      cursor: { connection: "starting" },
      opencode: { connection: "connected" },
      devin: { connection: "connected" },
      antigravity: { connection: "error" },
    });
    // Cursor is off until turned on, so it is listed as turned off too.
    expect(missing.map((item) => item.id)).toEqual(["claude", "cursor", "devin"]);
    expect(missing[0]?.detail).toMatch(/Claude Code/);
    expect(missing[1]?.detail).toMatch(/Settings/);
  });
});

describe("missingProviders with a backend note", () => {
  it("leads with the selected source's own diagnostic and keeps the setup step", () => {
    const missing = missingProviders(withVisible(DEFAULT_PREFS, "devin", true), {
      devin: { connection: "cli_not_found", diagnostic: "Devin CLI not found" },
    });
    const devin = missing.find((item) => item.id === "devin");
    expect(devin?.detail.startsWith("Devin CLI not found. ")).toBe(true);
    expect(devin?.detail).toContain("devin auth login");
  });
});

describe("PROVIDER_CATALOG", () => {
  it("lists every provider once, in display order", () => {
    expect(PROVIDER_CATALOG.map((provider) => provider.id)).toEqual([...PROVIDER_IDS]);
  });

  it("takes opt-in and its note from the access file the backend reads", () => {
    const access = (accessFile as { providers: { id: string }[] }).providers.map((entry) => entry.id);
    expect(access).toEqual([...PROVIDER_IDS]);
    expect(PROVIDER_IDS.filter(isOptIn)).toEqual(["cursor", "devin"]);
    for (const provider of PROVIDER_CATALOG) {
      expect(Boolean(provider.offNote)).toBe(isOptIn(provider.id));
      // A tool whose quota read is unofficial is never on by default.
      if (quotaAccess(provider.id) === "unofficial") expect(isOptIn(provider.id)).toBe(true);
    }
    expect(quotaAccess("devin")).toBe("own-program");
    expect(providerById("devin").offNote).not.toMatch(/ban/i);
    expect(providerById("cursor").offNote).toMatch(/API key/);
    expect(providerById("cursor").offNote).toMatch(/account risk/);
    expect(isVisible(DEFAULT_PREFS, "cursor")).toBe(false);
    expect(isVisible(DEFAULT_PREFS, "opencode")).toBe(true);
  });

  it("gives every section a glyph of its own", () => {
    const icons = PROVIDER_CATALOG.flatMap((provider) => (provider.icon ? [provider.icon] : []));
    expect(icons).toHaveLength(PROVIDER_IDS.length - 1);
    expect(new Set(icons).size).toBe(icons.length);
  });

  it("has a signed-out hint for every tool that renders through ProviderSection", () => {
    for (const provider of PROVIDER_CATALOG) {
      if (provider.id === "codex") expect(provider.signedOutHint).toBeNull();
      else expect(provider.signedOutHint).toBeTruthy();
    }
  });

  it("names the device instead of assuming a Mac", () => {
    expect(PROVIDER_SETUP.devin).toContain(`on this ${deviceName}`);
  });
});

describe("providerChannels", () => {
  it("follows the backend's event names", () => {
    expect(providerChannels("opencode")).toEqual({ event: "opencode://state" });
  });
});

describe("onboardingStatus", () => {
  it("leaves out a tool that is not installed, except Codex", () => {
    expect(onboardingStatus(providerById("claude"), { connection: "cli_not_found" })).toBeNull();
    expect(onboardingStatus(providerById("codex"), { connection: "cli_not_found" })).toEqual({
      connected: false,
      detail: "Sign in with the codex CLI, then retry",
      action: "Retry",
    });
  });

  it("says what it reads once connected, else the diagnostic or the sign-in step", () => {
    const cursor = providerById("cursor");
    expect(onboardingStatus(cursor, { connection: "connected" })).toEqual({
      connected: true,
      detail: "Reading usage with your Cursor API key",
      action: "Retry",
    });
    expect(onboardingStatus(cursor, { connection: "error", diagnostic: "Quota API returned 403" })?.detail).toBe(
      "Quota API returned 403",
    );
    expect(onboardingStatus(cursor, { connection: "not_authenticated" })?.detail).toBe(
      "Add a Cursor API key in Settings",
    );
    expect(onboardingStatus(providerById("claude"), { connection: "disconnected" })?.action).toBe("Connect");
  });
});

describe("withTrayWindow", () => {
  it("leaves an opt-in tool off when it had no entry yet", () => {
    const prefs = withTrayWindow(DEFAULT_PREFS, "cursor", "requests:primary");
    expect(isVisible(prefs, "cursor")).toBe(false);
    expect(prefs.providers.cursor).toEqual({ visible: false, trayWindow: "requests:primary" });
  });

  it("keeps the stored visibility of a tool that has an entry", () => {
    const on = withTrayWindow(withVisible(DEFAULT_PREFS, "devin", true), "devin", "daily:primary");
    expect(isVisible(on, "devin")).toBe(true);
    const opencode = withTrayWindow(DEFAULT_PREFS, "opencode", "rolling:primary");
    expect(isVisible(opencode, "opencode")).toBe(true);
    expect(opencode.providers.opencode).toEqual({ trayWindow: "rolling:primary" });
  });
});

describe("normalizePrefs", () => {
  it("reads a missing paceAlerts as on, like the sparse prefs.rs output", () => {
    expect(normalizePrefs({ usageAlerts: true }).paceAlerts).toBe(true);
    expect(normalizePrefs(null).paceAlerts).toBe(true);
    expect(normalizePrefs({ paceAlerts: false }).paceAlerts).toBe(false);
  });

  it("ignores the entry an older build saved for the retired Gemini CLI meter", () => {
    const prefs = normalizePrefs({ providers: { gemini: { visible: true, trayWindow: "gemini-pro:primary" } } });
    expect(missingProviders(prefs, {}).map((item) => item.id)).toEqual(["cursor", "devin"]);
    expect(PROVIDER_CATALOG.some((provider) => (provider.id as string) === "gemini")).toBe(false);
  });
});
