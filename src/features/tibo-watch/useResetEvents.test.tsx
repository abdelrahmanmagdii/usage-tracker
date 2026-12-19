// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";
import type { ResetEvent } from "../../types/codex";

const ipc = vi.hoisted(() => ({
  invoke: vi.fn(),
  handlers: [] as Array<(event: { payload: ResetEvent[] }) => void>,
  unlistened: 0,
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc.invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (_name: string, handler: (event: { payload: ResetEvent[] }) => void) => {
    ipc.handlers.push(handler);
    return () => void (ipc.unlistened += 1);
  },
}));

import { DETECTED_RESET_EVENT } from "../../lib/history";
import { useResetEvents } from "./useResetEvents";

const event = (id: string, announcedAt: string, extra: Partial<ResetEvent> = {}): ResetEvent => ({
  id,
  announcedAt,
  source: "tibo",
  ...extra,
});
const ids = (events: ResetEvent[]) => events.filter((entry) => !entry.sample).map((entry) => entry.id);

beforeEach(() => {
  localStorage.clear();
  ipc.invoke.mockReset();
  ipc.handlers.length = 0;
  ipc.unlistened = 0;
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
});

afterEach(() => {
  cleanup();
  Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
});

it("shows the backend's list with this machine's detections, newest first", async () => {
  ipc.invoke.mockResolvedValue([event("tibo-1", "2026-08-13T11:30:00.000Z")]);
  const detected = event("detected-1", "2026-08-13T11:45:00.000Z", { source: "detected" });
  localStorage.setItem("codex-meter.detected-events.v1", JSON.stringify([detected]));
  const { result } = renderHook(() => useResetEvents());
  await act(async () => {});
  expect(ipc.invoke).toHaveBeenCalledWith("get_reset_events");
  expect(ids(result.current)).toEqual(["detected-1", "tibo-1"]);
});

it("never lets the first read roll back a change broadcast while it was out", async () => {
  let answer: (events: ResetEvent[]) => void = () => undefined;
  ipc.invoke.mockReturnValue(new Promise<ResetEvent[]>((resolve) => (answer = resolve)));
  const { result } = renderHook(() => useResetEvents());
  await act(async () => {});
  act(() => ipc.handlers[0]({ payload: [event("newer", "2026-08-13T11:30:00.000Z")] }));
  await act(async () => answer([event("older", "2026-08-13T11:00:00.000Z")]));
  expect(ids(result.current)).toEqual(["newer"]);
});

it("picks up a detection as soon as it is recorded", async () => {
  ipc.invoke.mockResolvedValue([]);
  const { result } = renderHook(() => useResetEvents());
  await act(async () => {});
  expect(ids(result.current)).toEqual([]);
  const detected = event("detected-1", "2026-08-13T11:45:00.000Z", { source: "detected" });
  localStorage.setItem("codex-meter.detected-events.v1", JSON.stringify([detected]));
  act(() => {
    window.dispatchEvent(new Event(DETECTED_RESET_EVENT));
  });
  expect(ids(result.current)).toEqual(["detected-1"]);
});

it("stops listening after unmount", async () => {
  ipc.invoke.mockResolvedValue([]);
  const { unmount } = renderHook(() => useResetEvents());
  await act(async () => {});
  unmount();
  await act(async () => {});
  expect(ipc.unlistened).toBe(1);
});
