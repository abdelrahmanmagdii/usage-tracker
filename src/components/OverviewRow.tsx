import type { CSSProperties, ReactNode } from "react";
import { ChevronDown } from "lucide-react";
import { meterTone } from "./EdgeMeter";
import { useNow } from "../hooks/useNow";
import { formatCountdown, windowDurationLabel } from "../lib/rateLimits";
import { formatLeadTime } from "../lib/time";
import type { BucketUrgency } from "../lib/urgency";
import type { CodexBackendState, RateLimitBucket } from "../types/codex";

function statusWord(state: CodexBackendState): string {
  switch (state.connection) {
    case "starting":
      return "Connecting…";
    case "not_authenticated":
      return "Signed out";
    case "connected":
      return "No quota reported";
    default:
      return "Not updating";
  }
}

/**
 * One line per provider in the overview: its most pressing window's
 * percentage and when that window resets (or runs out at the current pace),
 * a small bar per window, and a chevron that opens the full cards.
 */
export function OverviewRow({
  id,
  label,
  icon,
  state,
  buckets,
  top,
  live,
  expanded,
  onToggle,
}: {
  id: string;
  label: string;
  icon: ReactNode;
  state: CodexBackendState;
  buckets: readonly RateLimitBucket[];
  top: BucketUrgency | null;
  live: boolean;
  expanded: boolean;
  onToggle: () => void;
}) {
  const now = useNow();
  const bodyId = `${id}-overview-body`;
  const tone = top ? meterTone(top.bucket) : "neutral";
  const window = top ? (top.bucket.windowLabel ?? windowDurationLabel(top.bucket.windowDurationMins)) : "";
  const pacing = live && top !== null && top.runOutAt !== null && !top.bucket.reached;
  // The deadline leads: a long window name may be cut off, the time may not.
  const detail = !top
    ? state.diagnostic && state.connection !== "connected"
      ? state.diagnostic
      : "Open for details"
    : !live
      ? `Last known · ${window}`
      : pacing
        ? `Runs out in ${formatLeadTime((top.runOutAt ?? now) - now)} · ${window}`
        : `${window} · ${formatCountdown(top.bucket.resetsAt, now)}`;
  const remaining = top ? Math.round(top.bucket.remainingPercent) : null;

  return (
    <button
      type="button"
      className={`overview-row glass-tile tone-${tone}${live ? "" : " is-stale"}${pacing ? " is-pacing" : ""}${expanded ? " is-expanded" : ""}`}
      title={pacing ? `${label}: ${window} runs out before it resets at the current pace` : undefined}
      aria-expanded={expanded}
      aria-controls={bodyId}
      onClick={onToggle}
    >
      <span className="overview-name">
        {icon}
        <span>{label}</span>
      </span>
      <span className="overview-detail">
        {detail}
      </span>
      {buckets.length ? (
        <span className="overview-bars" aria-hidden="true">
          {buckets.slice(0, 4).map((bucket) => (
            <i
              key={bucket.id}
              className={`tone-${meterTone(bucket)}`}
              style={{ "--progress": bucket.remainingPercent / 100 } as CSSProperties}
            />
          ))}
        </span>
      ) : null}
      <span className="overview-value">
        {remaining !== null ? (
          <>
            <strong>{remaining}</strong>% left
          </>
        ) : (
          <em>{statusWord(state)}</em>
        )}
      </span>
      <ChevronDown className="overview-chevron" size={14} strokeWidth={2.2} aria-hidden="true" />
    </button>
  );
}
