import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { ResetEvent } from "../../types/codex";
import { DETECTED_RESET_EVENT } from "../../lib/history";
import { combineEvents, localResetEvents } from "./provider";

/** Carries the backend's whole list whenever it changes (reset_feed/mod.rs). */
const RESET_EVENTS = "usagebar://reset-events";

/**
 * Announced resets, kept current by the backend, plus the ones detected on
 * this machine. The backend polls on its own and again when the popover
 * opens, so this only reads and listens.
 */
export function useResetEvents(): ResetEvent[] {
  const [announced, setAnnounced] = useState<ResetEvent[]>([]);
  const [local, setLocal] = useState<ResetEvent[]>(localResetEvents);

  useEffect(() => {
    const reread = () => setLocal(localResetEvents());
    window.addEventListener(DETECTED_RESET_EVENT, reread);
    if (!("__TAURI_INTERNALS__" in window)) {
      return () => window.removeEventListener(DETECTED_RESET_EVENT, reread);
    }
    let active = true;
    // A change can be broadcast while the first read is out; the broadcast
    // is newer, so the read must not roll it back.
    let heard = false;
    const unlisten = listen<ResetEvent[]>(RESET_EVENTS, (event) => {
      if (!active) return;
      heard = true;
      setAnnounced(event.payload);
    });
    // Subscribe first, so no change falls between the read and the listener.
    void unlisten
      .then(() => invoke<ResetEvent[]>("get_reset_events"))
      .then((events) => {
        if (active && !heard) setAnnounced(events);
      })
      .catch(() => undefined);
    return () => {
      active = false;
      window.removeEventListener(DETECTED_RESET_EVENT, reread);
      void unlisten.then((off) => off());
    };
  }, []);

  return useMemo(() => combineEvents([announced, local]), [announced, local]);
}
