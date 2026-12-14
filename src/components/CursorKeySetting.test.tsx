// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

const ipc = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc }));

import { CursorKeySetting } from "./CursorKeySetting";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

/** A backend with an in-memory key flag, like the simulator's. */
function backend(initial: { saved: boolean; fromEnvironment: boolean }) {
  let saved = initial.saved;
  ipc.mockImplementation(async (command: string, args?: { key?: string }) => {
    if (command === "cursor_api_key_status") return { saved, fromEnvironment: initial.fromEnvironment };
    if (command === "set_cursor_api_key") {
      if (args?.key?.includes(" ")) throw "That does not look like an API key.";
      saved = true;
      return null;
    }
    if (command === "clear_cursor_api_key") {
      saved = false;
      return null;
    }
    return null;
  });
}

describe("CursorKeySetting", () => {
  it("saves with Enter, clears the field and never shows the key", async () => {
    backend({ saved: false, fromEnvironment: false });
    render(<CursorKeySetting />);
    const input = (await screen.findByLabelText("Cursor API key")) as HTMLInputElement;
    expect(input.type).toBe("password");
    expect(input.autocomplete).toBe("off");
    fireEvent.change(input, { target: { value: "crsr_secret_value" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(await screen.findByText("API key saved")).toBeTruthy();
    expect(ipc).toHaveBeenCalledWith("set_cursor_api_key", { key: "crsr_secret_value" });
    expect(document.body.textContent).not.toContain("crsr_secret_value");
    expect(document.querySelector("input")).toBeNull();
  });

  it("shows the backend's error for an invalid key", async () => {
    backend({ saved: false, fromEnvironment: false });
    render(<CursorKeySetting />);
    const input = await screen.findByLabelText("Cursor API key");
    fireEvent.change(input, { target: { value: "not a key" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect((await screen.findByRole("alert")).textContent).toBe("That does not look like an API key.");
  });

  it("removes a saved key and asks for one again", async () => {
    backend({ saved: true, fromEnvironment: false });
    render(<CursorKeySetting />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove" }));
    await waitFor(() => expect(ipc).toHaveBeenCalledWith("clear_cursor_api_key", undefined));
    expect(await screen.findByLabelText("Cursor API key")).toBeTruthy();
  });

  it("offers no input when the environment supplies the key", async () => {
    backend({ saved: true, fromEnvironment: true });
    render(<CursorKeySetting />);
    expect(await screen.findByText("Using CURSOR_API_KEY from the environment")).toBeTruthy();
    expect(document.querySelector("input")).toBeNull();
  });
});
