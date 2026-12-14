import type { ReactNode } from "react";
import type { ProviderMeter } from "../hooks/useProviderMeter";
import { QuotaSection } from "./QuotaSection";
import { OverviewRow } from "./OverviewRow";
import { Freshness } from "./Freshness";
import { AccountChip } from "./AccountChip";
import { useNow } from "../hooks/useNow";
import { isRecord } from "../lib/rateLimits";
import { describeAge, isLiveReading } from "../lib/time";
import { retryLabel } from "../lib/providers";
import type { BucketUrgency } from "../lib/urgency";
import type { CodexBackendState } from "../types/codex";

/** Set when several tools are on screen: the section folds into one row. */
export type OverviewState = {
  top: BucketUrgency | null;
  live: boolean;
  expanded: boolean;
  onToggle: () => void;
};

function planLabel(account: unknown): string | null {
  if (!isRecord(account) || typeof account.planType !== "string" || !account.planType) {
    return null;
  }
  return account.planType;
}

/** Data this old while refreshes keep failing usually means the provider
 * changed its usage API rather than a transient outage — the note then
 * points at updating instead of just retrying. */
const PROLONGED_FAILURE_SECS = 60 * 60;

function unavailableNote(
  label: string,
  signedOutHint: string,
  state: CodexBackendState,
  showingUsage: boolean,
  nowMs: number,
): string {
  const expired = state.connection === "not_authenticated";
  if (!showingUsage) {
    return state.diagnostic ?? (expired ? `${label} is signed out.` : `${label} usage is unavailable right now.`);
  }
  const reason = expired ? signedOutHint : `${state.diagnostic ?? `${label} usage could not be refreshed`}.`;
  const age = describeAge(state.updatedAt, nowMs);
  let note = `Showing the last known usage — ${reason}${age ? ` Last updated ${age}.` : ""}`;
  if (
    !expired &&
    state.connection === "error" &&
    typeof state.updatedAt === "number" &&
    nowMs / 1_000 - state.updatedAt >= PROLONGED_FAILURE_SECS
  ) {
    note += " If this keeps failing, check for updates — the provider may have changed its usage API.";
  }
  return note;
}

export function ProviderSection({
  id,
  label,
  icon,
  meter,
  now: pinnedNow,
  signedOutHint,
  dense = false,
  overview,
}: {
  id: string;
  label: string;
  icon: ReactNode;
  meter: ProviderMeter;
  /** Pins the clock (tests). Live sections follow the shared NowProvider. */
  now?: number;
  signedOutHint: string;
  dense?: boolean;
  overview?: OverviewState;
}) {
  const ticking = useNow();
  const now = pinnedNow ?? ticking;
  const { state, buckets, refresh } = meter;
  if (state.connection === "cli_not_found" || state.connection === "starting") return null;

  const plan = planLabel(state.account);
  const meta = (
    <>
      {plan ? <span className="provider-plan">{plan}</span> : null}
      <AccountChip sourceLabel={meter.sourceLabel} maskedIdentity={meter.maskedIdentity} />
      {state.connection === "connected" ? <Freshness updatedAt={state.updatedAt} now={now} /> : null}
    </>
  );
  const content = (
    <>
      {buckets.length ? (
        <div className="quota-list provider-quota-list">
          {buckets.map((bucket) => (
            <QuotaSection
              key={bucket.id}
              provider={id}
              bucket={bucket}
              now={now}
              dense={dense}
              live={isLiveReading(state.connection, state.updatedAt, now)}
              scopeId={meter.scopeId}
              historyAllowed={meter.historyAllowed}
            />
          ))}
        </div>
      ) : null}
      {state.connection !== "connected" ? (
        <div className="provider-note glass-tile" role="status">
          <p>{unavailableNote(label, signedOutHint, state, buckets.length > 0, now)}</p>
          <button className="secondary-button" onClick={() => void refresh()}>
            {retryLabel(state)}
          </button>
        </div>
      ) : null}
    </>
  );

  if (overview) {
    return (
      <section className="provider-block is-overview" data-provider={id} aria-label={label}>
        <OverviewRow
          id={id}
          label={label}
          icon={icon}
          state={state}
          buckets={buckets}
          top={overview.top}
          live={overview.live}
          expanded={overview.expanded}
          onToggle={overview.onToggle}
        />
        {overview.expanded ? (
          <div id={`${id}-overview-body`} className="overview-body">
            <div className="section-label provider-meta">{meta}</div>
            {content}
          </div>
        ) : null}
      </section>
    );
  }

  return (
    <section className="provider-block" data-provider={id} aria-labelledby={`${id}-heading`}>
      <div className="section-label provider-label">
        {icon}
        <span id={`${id}-heading`}>{label}</span>
        {meta}
      </div>
      {content}
    </section>
  );
}
