// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import App, { HeaderSummary } from "./App";
import { NowProvider } from "./hooks/useNow";
import type { AppPrefs } from "./lib/providers";
import type { CodexBackendState } from "./types/codex";

const ipc = vi.hoisted(() => ({
  states: {} as Record<string, unknown>,
  /** What `get_provider_state` / `refresh_provider` return, by provider id. */
  meters: {} as Record<string, unknown>,
  invoke: vi.fn(),
  handlers: new Map<string, Array<(event: { payload: unknown }) => void>>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc.invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    ipc.handlers.set(name, [...(ipc.handlers.get(name) ?? []), handler]);
    return () => {
      ipc.handlers.set(name, (ipc.handlers.get(name) ?? []).filter((entry) => entry !== handler));
    };
  }),
}));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => ({ startDragging: vi.fn() }) }));
// The reset feed polls the network; the popover only needs its list.
vi.mock("./features/tibo-watch/useResetEvents", () => ({ useResetEvents: () => [] }));
// The popover calls useProviderMeters once per render, so counting the calls
// counts how often the whole shell re-renders.
const renders = vi.hoisted(() => ({ popover: 0 }));
vi.mock("./hooks/useProviderMeters", async (importOriginal) => {
  const original = await importOriginal<typeof import("./hooks/useProviderMeters")>();
  return {
    useProviderMeters: () => {
      renders.popover += 1;
      return original.useProviderMeters();
    },
  };
});

const now = Date.parse("2026-11-05T12:00:00Z");
const prefs: AppPrefs = {
  usageAlerts: true,
  paceAlerts: true,
  resetAlerts: true,
  denseLayout: false,
  combinedTray: true,
  onboardingComplete: true,
  // Devin is off until turned on; these tests cover a user who did.
  providers: { devin: { visible: true } },
};

function reading(usedPercent: number, resetInSecs = 3_600): CodexBackendState {
  return {
    connection: "connected",
    updatedAt: now / 1000,
    rateLimits: {
      rateLimitsByLimitId: {
        main: { limitId: "main", primary: { usedPercent, windowDurationMins: 300, resetsAt: now / 1000 + resetInSecs } },
      },
    },
  };
}

const absent: CodexBackendState = { connection: "cli_not_found" };
const PROVIDERS = ["codex", "claude", "cursor", "opencode", "devin", "antigravity"];

/** The mocked backend: provider reads by id, everything else by command. */
async function backend(command: string, args?: { provider?: string }) {
  if (command === "get_provider_state" || command === "refresh_provider") {
    return ipc.meters[args?.provider ?? ""];
  }
  return ipc.states[command];
}

function emit(event: string, payload: unknown) {
  act(() => {
    for (const handler of ipc.handlers.get(event) ?? []) handler({ payload });
  });
}

async function renderApp() {
  const view = render(<App />);
  // Let every mocked IPC promise, and the state it sets, settle.
  await act(async () => {
    for (let tick = 0; tick < 10; tick += 1) await Promise.resolve();
    // React schedules work set from a resolved promise on a 0ms timer.
    await vi.advanceTimersByTimeAsync(0);
  });
  return view;
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "setTimeout", "clearTimeout", "Date"] });
  vi.setSystemTime(now);
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  renders.popover = 0;
  ipc.states = {
    get_app_prefs: prefs,
    get_tray_windows: Object.fromEntries(PROVIDERS.map((id) => [id, []])),
    get_autostart: false,
    is_demo_mode: false,
  };
  ipc.meters = {
    codex: reading(30, 2 * 3_600),
    claude: reading(60),
    cursor: absent,
    opencode: absent,
    devin: reading(20),
    antigravity: reading(10),
  };
  ipc.invoke.mockImplementation(backend);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.clearAllMocks();
  ipc.handlers.clear();
  localStorage.clear();
  Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
});

describe("App", () => {
  it("folds each signed-in tool into an overview row, most pressing first", async () => {
    const { container } = await renderApp();
    const sections = [...container.querySelectorAll("section.provider-block.is-overview")];
    // Claude has the lowest window (40% left), so it leads; the rest are equal and keep catalog order.
    expect(sections.map((section) => section.getAttribute("data-provider"))).toEqual(["claude", "codex", "devin", "antigravity"]);
    expect(screen.getByRole("region", { name: "Devin" })).toBeTruthy();
    // Rows start closed: no cards until one is opened.
    expect(container.querySelectorAll(".quota-section")).toHaveLength(0);
    const glyph = (id: string) => container.querySelector(`[data-provider="${id}"] .overview-name svg`)?.getAttribute("class");
    expect(glyph("devin")).toContain("lucide-diamond");
    expect(glyph("antigravity")).toContain("lucide-sparkle");
    // The header shows the tool closest to running out: Claude, 40% left.
    expect(container.querySelector(".available-value strong")?.textContent).toBe("40");
  });

  it("opens a row's cards on click and closes them on a second click", async () => {
    const { container } = await renderApp();
    const row = container.querySelector<HTMLButtonElement>('[aria-controls="claude-overview-body"]')!;
    expect(row.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(row);
    expect(row.getAttribute("aria-expanded")).toBe("true");
    expect(container.querySelectorAll("#claude-overview-body .quota-section").length).toBeGreaterThan(0);
    fireEvent.click(row);
    expect(container.querySelector("#claude-overview-body")).toBeNull();
  });

  it("folds every row again once the popover is hidden", async () => {
    localStorage.setItem("codex-meter.expanded-providers.v1", JSON.stringify(["claude"]));
    const { container } = await renderApp();
    // An earlier build's saved open rows are ignored and cleared.
    expect(container.querySelector("#claude-overview-body")).toBeNull();
    expect(localStorage.getItem("codex-meter.expanded-providers.v1")).toBeNull();
    fireEvent.click(container.querySelector<HTMLButtonElement>('[aria-controls="claude-overview-body"]')!);
    expect(container.querySelector("#claude-overview-body")).not.toBeNull();
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
    visibility.mockRestore();
    expect(container.querySelector("#claude-overview-body")).toBeNull();
  });

  it("ticks the countdowns without re-rendering the rest of the popover", async () => {
    const { container } = await renderApp();
    const header = () => container.querySelector(".status-copy strong")?.textContent;
    expect(header()).toBe("Renews in 1h 0m");
    const before = renders.popover;
    act(() => {
      vi.advanceTimersByTime(61_000);
    });
    expect(header()).toBe("Renews in 58m 59s");
    expect(renders.popover).toBe(before);
  });

  it("refreshes only the tools that are shown", async () => {
    ipc.states.get_app_prefs = { ...prefs, providers: { claude: { visible: false }, devin: { visible: true } } };
    await renderApp();
    ipc.invoke.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Refresh usage data" }));
    const refreshed = ipc.invoke.mock.calls
      .filter(([command]) => command === "refresh_provider")
      .map(([, args]) => (args as { provider: string }).provider);
    expect(refreshed).toContain("codex");
    expect(refreshed).toContain("devin");
    expect(refreshed).not.toContain("claude");
  });

  it("keeps a prefs change that lands before the initial prefs read", async () => {
    let resolvePrefs!: (value: AppPrefs) => void;
    ipc.invoke.mockImplementation(async (command: string, args?: { provider?: string }) => {
      if (command === "get_app_prefs") return new Promise((done) => { resolvePrefs = done; });
      return backend(command, args);
    });
    const { container } = await renderApp();
    emit("usagebar://prefs", { ...prefs, providers: { devin: { visible: false } } });
    await act(async () => resolvePrefs(prefs));
    expect(container.querySelector('[data-provider="devin"]')).toBeNull();
  });

  it("says Connecting while a shown tool is still starting, even with Codex hidden", async () => {
    ipc.states.get_app_prefs = { ...prefs, providers: { codex: { visible: false } } };
    ipc.meters.claude = { connection: "starting" };
    ipc.meters.antigravity = absent;
    ipc.meters.devin = absent;
    await renderApp();
    expect(screen.getByText("Connecting…")).toBeTruthy();
    emit("claude://state", absent);
    expect(screen.getByText("Offline")).toBeTruthy();
  });

  it("lists the setup guide entries from the catalog", async () => {
    ipc.states.get_app_prefs = { ...prefs, onboardingComplete: false };
    await renderApp();
    const guide = screen.getByRole("dialog", { name: "UsageBar setup" });
    fireEvent.click(within(guide).getByRole("button", { name: /Next/ }));
    expect(within(guide).getByText("Codex")).toBeTruthy();
    expect(within(guide).getByText("Claude Code")).toBeTruthy();
    expect(within(guide).getByText("Devin")).toBeTruthy();
    expect(within(guide).queryByText("Cursor")).toBeNull();
  });

  describe("ready signal", () => {
    const readyCalls = () => ipc.invoke.mock.calls.filter(([command]) => command === "popover_ready").length;

    it("waits for prefs and every meter's first reading, then says so once", async () => {
      let resolveCursor!: (value: CodexBackendState) => void;
      ipc.invoke.mockImplementation(async (command: string, args?: { provider?: string }) => {
        if (command === "get_provider_state" && args?.provider === "cursor") {
          return new Promise((done) => { resolveCursor = done; });
        }
        return backend(command, args);
      });
      await renderApp();
      // The backend's own "starting" is a reading; only the unanswered read holds it back.
      expect(readyCalls()).toBe(0);
      await act(async () => resolveCursor({ connection: "starting" }));
      expect(readyCalls()).toBe(1);
      emit("claude://state", reading(70));
      expect(readyCalls()).toBe(1);
    });

    it("opens the setup guide when the tray asked for it while the page loaded", async () => {
      ipc.states.popover_ready = true;
      await renderApp();
      expect(screen.getByRole("dialog", { name: "UsageBar setup" })).toBeTruthy();
    });
  });

  describe("Escape", () => {
    it("closes settings first, then hides the window", async () => {
      await renderApp();
      fireEvent.click(screen.getByRole("button", { name: /Settings/ }));
      expect(screen.getByRole("dialog")).toBeTruthy();
      ipc.invoke.mockClear();
      fireEvent.keyDown(window, { key: "Escape" });
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(ipc.invoke).not.toHaveBeenCalledWith("hide_window");
      fireEvent.keyDown(window, { key: "Escape" });
      expect(ipc.invoke).toHaveBeenCalledWith("hide_window");
    });

    it("closes one layer per press, not every layer while the key is held", async () => {
      await renderApp();
      fireEvent.click(screen.getByRole("button", { name: /Settings/ }));
      ipc.invoke.mockClear();
      fireEvent.keyDown(window, { key: "Escape" });
      fireEvent.keyDown(window, { key: "Escape", repeat: true });
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(ipc.invoke).not.toHaveBeenCalledWith("hide_window");
    });

    it("leaves a press a control already handled", async () => {
      await renderApp();
      ipc.invoke.mockClear();
      const event = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
      event.preventDefault();
      act(() => {
        window.dispatchEvent(event);
      });
      expect(ipc.invoke).not.toHaveBeenCalledWith("hide_window");
    });

    it("finishes onboarding when it dismisses the guide", async () => {
      ipc.states.get_app_prefs = { ...prefs, onboardingComplete: false };
      await renderApp();
      expect(screen.getByRole("dialog", { name: "UsageBar setup" })).toBeTruthy();
      fireEvent.keyDown(window, { key: "Escape" });
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(ipc.invoke).toHaveBeenCalledWith("complete_onboarding");
      expect(ipc.invoke).not.toHaveBeenCalledWith("hide_window");
    });
  });
});

describe("HeaderSummary", () => {
  const bucket = (remaining: number, mins = 300) => ({
    id: `b-${remaining}`,
    limitId: "x",
    windowKind: "primary" as const,
    usedPercent: 100 - remaining,
    remainingPercent: remaining,
    windowDurationMins: mins,
    reached: false,
  });
  const now = Date.parse("2026-10-03T12:00:00Z");
  const fresh = Math.floor(now / 1000) - 30;
  const stale = Math.floor(now / 1000) - 3 * 3600;

  it("names the provider and window, and prefers a live reading over a lower stale one", () => {
    render(
      <NowProvider value={now}>
        <HeaderSummary
          entries={[
            { provider: "Claude Code", bucket: bucket(5, 10_080), connection: "connected", updatedAt: stale },
            { provider: "Devin", bucket: bucket(60, 10_080), connection: "connected", updatedAt: fresh },
          ]}
        />
      </NowProvider>,
    );
    expect(screen.getByText(/Left · Devin · Weekly/)).toBeTruthy();
    expect(screen.queryByText(/Claude Code/)).toBeNull();
  });

  it("says last known when nothing is live", () => {
    render(
      <NowProvider value={now}>
        <HeaderSummary
          entries={[
            { provider: "Claude Code", bucket: bucket(5, 10_080), connection: "error", updatedAt: fresh },
            { provider: "Devin", bucket: bucket(60, 10_080), connection: "connected", updatedAt: stale },
          ]}
        />
      </NowProvider>,
    );
    expect(screen.getByText(/Last known · Claude Code · Weekly/)).toBeTruthy();
  });
});
