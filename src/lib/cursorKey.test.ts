import { describe, expect, it } from "vitest";
import { asKeyStatus, errorText, isValidKey, keyView } from "./cursorKey";

describe("cursor key status", () => {
  it("reads only the two flags and defaults them to false", () => {
    expect(asKeyStatus({ saved: true, fromEnvironment: false })).toEqual({ saved: true, fromEnvironment: false });
    expect(asKeyStatus({ saved: "yes", key: "crsr_x" })).toEqual({ saved: false, fromEnvironment: false });
    expect(asKeyStatus(null)).toEqual({ saved: false, fromEnvironment: false });
  });

  it("shows the environment key over a saved one", () => {
    expect(keyView({ saved: true, fromEnvironment: true })).toBe("environment");
    expect(keyView({ saved: true, fromEnvironment: false })).toBe("saved");
    expect(keyView({ saved: false, fromEnvironment: false })).toBe("missing");
  });
});

describe("isValidKey", () => {
  it("follows the backend rule", () => {
    expect(isValidKey("  crsr_abc123\n")).toBe(true);
    expect(isValidKey("older_format_key")).toBe(true);
    expect(isValidKey("k".repeat(512))).toBe(true);
    for (const bad of ["", "   ", "two words", "tab\there", "café", "k".repeat(513)]) {
      expect(isValidKey(bad)).toBe(false);
    }
  });
});

describe("errorText", () => {
  it("uses a backend message when there is one", () => {
    expect(errorText("That does not look like an API key.", "x")).toBe("That does not look like an API key.");
    expect(errorText(new Error("boom"), "Could not save.")).toBe("Could not save.");
    expect(errorText("", "Could not save.")).toBe("Could not save.");
  });
});
