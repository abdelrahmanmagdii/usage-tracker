import { describe, expect, it } from "vitest";
import tauriConfig from "../../src-tauri/tauri.conf.json";

// The webview's Content Security Policy only lets the page reach the hosts
// listed here (dev runs without a policy so Vite's hot reload works).
const csp: Record<string, string> = tauriConfig.app.security.csp;
const connectSources = csp["connect-src"].split(/\s+/);

describe("content security policy", () => {
  it("lets the page reach no remote host: the backend fetches the reset feeds", () => {
    expect(connectSources.filter((source) => /^https?:/.test(source))).toEqual(["http://ipc.localhost"]);
  });

  it("keeps the Tauri IPC channel reachable on every platform", () => {
    expect(connectSources).toContain("ipc:");
    expect(connectSources).toContain("http://ipc.localhost");
  });

  it("allows no inline or remote code", () => {
    expect(csp["script-src"]).toBe("'self'");
    expect(csp["default-src"]).toBe("'self'");
    expect(csp["object-src"]).toBe("'none'");
  });
});
