import { api, type BranchObservability, type BranchView } from "northstack";
import { formatBytes, formatCount, formatDateTime, formatPercent, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { Section, Stat } from "./section";
import { TimeAgo } from "./time";

const POLL_MS = 3_000;

/** The server stops counting commits here. */
const MAX_COUNTED_COMMITS = 10_000;

export function MetricsPanel({ view }: { view: BranchView }) {
  const { id: branchId, projectId, slug } = view.branch;
  const metrics = api.observability.metrics.useQuery(
    { projectId, branchId },
    { refetchInterval: POLL_MS },
  );

  return (
    <div className="flex flex-col gap-4">
      <div className="grid gap-4 lg:grid-cols-2">
        <Connections metrics={metrics} />
        <CacheHealth ratio={metrics.cacheHitRatio} />
      </div>
      <Section
        title="Work done"
        description={
          metrics.countersSince ? (
            <>
              By everyone connected to {slug} since{" "}
              <time dateTime={metrics.countersSince}>{formatDateTime(metrics.countersSince)}</time>.
            </>
          ) : (
            `Nobody has connected to ${slug} since Kvist started.`
          )
        }
      >
        <Counters metrics={metrics} />
      </Section>
      <Section
        title="Storage"
        description={`Branches share their pages, so sizes are for all of ${view.projectSlug}.`}
      >
        <Storage metrics={metrics} />
      </Section>
    </div>
  );
}

function cacheVerdict(ratio: number) {
  if (ratio >= 99) {
    return {
      label: "Healthy",
      fill: "bg-live",
      text: "text-live",
      hint: "Nearly every read is served from memory.",
    };
  }
  if (ratio >= 90) {
    return {
      label: "Fair",
      fill: "bg-warn",
      text: "text-warn",
      hint: "Some reads go to disk. Normal right after a restart or a big scan.",
    };
  }
  return {
    label: "Low",
    fill: "bg-destructive",
    text: "text-destructive",
    hint: "Many reads go to disk. A missing index or a cold start can cause this.",
  };
}

function CacheHealth({ ratio }: { ratio: number | null }) {
  if (ratio === null) {
    return (
      <Section>
        <div className="flex h-full flex-col gap-3 p-4">
          <h3 className="text-xs text-muted-foreground">Cache hit ratio</h3>
          <p className="text-sm text-muted-foreground">
            Nothing has been read yet. The ratio shows up after the first query.
          </p>
        </div>
      </Section>
    );
  }
  const { label, fill, text, hint } = cacheVerdict(ratio);
  return (
    <Section>
      <div className="flex h-full flex-col gap-3 p-4">
        <h3 className="text-xs text-muted-foreground">Cache hit ratio</h3>
        <p className="flex items-baseline gap-2.5">
          <span className="text-2xl font-semibold tracking-tight tabular-nums">
            {formatPercent(ratio)}
          </span>
          <span className={cn("text-xs font-medium", text)}>{label}</span>
        </p>
        <div
          role="meter"
          aria-label="Cache hit ratio"
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={ratio}
          aria-valuetext={`${formatPercent(ratio)}, ${label}`}
          className="h-2 overflow-hidden rounded-full bg-foreground/10"
        >
          <div
            className={cn("h-full rounded-full transition-[width] duration-500", fill)}
            style={{ width: `${Math.min(100, ratio)}%` }}
          />
        </div>
        <p className="text-xs text-muted-foreground">{hint} Counts the whole project.</p>
      </div>
    </Section>
  );
}

function Connections({ metrics }: { metrics: BranchObservability }) {
  const { activeBackends, idleBackends, idleInTransactionBackends, maxConnections: max } = metrics;
  const used = [
    { label: "active", count: activeBackends, dot: "bg-live" },
    { label: "idle in transaction", count: idleInTransactionBackends, dot: "bg-warn" },
    { label: "idle", count: idleBackends, dot: "bg-idle" },
  ];
  const open = activeBackends + idleBackends + idleInTransactionBackends;
  const free = { label: "free", count: Math.max(0, max - open), dot: "bg-foreground/15" };
  return (
    <Section>
      <div className="flex h-full flex-col gap-3 p-4">
        <div className="flex items-baseline justify-between gap-2">
          <h3 className="text-xs text-muted-foreground">Connections</h3>
          <a
            href="?tab=monitoring&view=sessions"
            className="text-xs text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
          >
            Show sessions
          </a>
        </div>
        <p className="flex items-baseline gap-2 tabular-nums">
          <span className="text-2xl font-semibold tracking-tight">{formatCount(open)}</span>
          <span className="text-xs text-muted-foreground">of {formatCount(max)} max</span>
          {metrics.waitingBackends > 0 ? (
            <span className="text-xs text-warn">
              {metrics.waitingBackends} waiting for a lock
            </span>
          ) : null}
        </p>
        <div
          aria-hidden="true"
          className="flex h-2 gap-0.5 overflow-hidden rounded-full bg-foreground/10"
        >
          {used.map(({ label, count, dot }) =>
            count > 0 && max > 0 ? (
              <span
                key={label}
                className={cn("h-full min-w-1 transition-[width] duration-500", dot)}
                style={{ width: `${Math.min(100, (count / max) * 100)}%` }}
              />
            ) : null,
          )}
        </div>
        <ul className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground tabular-nums">
          {[...used, free].map(({ label, count, dot }) => (
            <li key={label} className="flex items-center gap-1.5">
              <span aria-hidden="true" className={cn("size-2 rounded-full", dot)} />
              <span className="text-foreground">{formatCount(count)}</span> {label}
            </li>
          ))}
        </ul>
      </div>
    </Section>
  );
}

const STATS = "grid grid-cols-2 gap-px bg-border md:grid-cols-4";
const count = (n: number) => <span className="tabular-nums">{formatCount(n)}</span>;

function Counters({ metrics }: { metrics: BranchObservability }) {
  const { xactCommit, xactRollback, deadlocks, conflicts } = metrics;
  const total = xactCommit + xactRollback;
  return (
    <dl className={STATS}>
      <Stat label="Transactions committed">{count(xactCommit)}</Stat>
      <Stat
        label="Rolled back"
        detail={total > 0 ? `${formatPercent((xactRollback / total) * 100)} of transactions` : null}
      >
        {count(xactRollback)}
      </Stat>
      <Stat
        label="Failed queries"
        detail={
          <a
            href="?tab=monitoring&view=logs"
            className="underline-offset-2 hover:text-foreground hover:underline"
          >
            Show the latest
          </a>
        }
      >
        {count(metrics.errors)}
      </Stat>
      <Stat label="Write conflicts" detail={deadlocks > 0 ? plural(deadlocks, "deadlock") : "No deadlocks"}>
        {count(conflicts)}
      </Stat>
      <Stat label="Rows returned">{count(metrics.tupFetched)}</Stat>
      <Stat label="Rows inserted">{count(metrics.tupInserted)}</Stat>
      <Stat label="Rows updated">{count(metrics.tupUpdated)}</Stat>
      <Stat label="Rows deleted">{count(metrics.tupDeleted)}</Stat>
    </dl>
  );
}

function Storage({ metrics }: { metrics: BranchObservability }) {
  const { commitCount, lastCommitAt } = metrics;
  return (
    <dl className={STATS}>
      <Stat
        label="Data file"
        detail={metrics.freeBytes > 0 ? `${formatBytes(metrics.freeBytes)} free inside` : null}
      >
        <span className="tabular-nums">{formatBytes(metrics.databaseSizeBytes)}</span>
      </Stat>
      <Stat label="Write-ahead log" detail="Since the last checkpoint">
        <span className="tabular-nums">{formatBytes(metrics.walBytes)}</span>
      </Stat>
      <Stat label="Current WAL LSN" detail="Write position">
        <span className="-my-1.5 flex items-center gap-1 font-mono">
          {metrics.walLsn}
          <CopyButton value={metrics.walLsn} label="WAL LSN" />
        </span>
      </Stat>
      <Stat
        label="Commits on this branch"
        detail={
          lastCommitAt ? (
            <>
              Last one <TimeAgo iso={lastCommitAt} />
            </>
          ) : null
        }
      >
        {count(commitCount)}
        {commitCount >= MAX_COUNTED_COMMITS ? "+" : ""}
      </Stat>
    </dl>
  );
}
