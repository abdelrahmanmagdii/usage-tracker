import { useCallback, useEffect, useState } from "react";

/** Where an earlier build kept open rows between opens; cleared on start. */
const LEGACY_EXPANDED_KEY = "codex-meter.expanded-providers.v1";

/**
 * Open/closed state of the overview rows. Every row starts folded each time
 * the popover opens: the overview is the point, and the user opens what they
 * want to read. The popover window is hidden rather than closed, so React
 * state outlives it; fold everything when the page goes hidden.
 */
export function useExpandedProviders() {
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());

  useEffect(() => {
    try {
      localStorage.removeItem(LEGACY_EXPANDED_KEY);
    } catch {
      // Storage blocked: nothing to clear.
    }
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        setExpanded((current) => (current.size === 0 ? current : new Set()));
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, []);

  const toggle = useCallback((id: string) => {
    setExpanded((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);
  return { expanded, toggle };
}
