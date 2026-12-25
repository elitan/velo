import { api, type ActiveSession, type BranchObservability, type BranchView } from "northstack";
import { Badge } from "@/components/ui/badge";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatBytes, formatCount, formatMs, formatPercent, hidePasswords, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { Section, Stat } from "./section";
import { useLiveQuery } from "./use-live-query";

const POLL_MS = 3_000;

export function MetricsPanel({ view, database }: { view: BranchView; database: string }) {
  const { data } = useLiveQuery(
    api.observability.metrics,
    { branchId: view.branch.id, database },
    [view],
    { pollMs: POLL_MS },
  );
  const sessions = data.sessions.filter((session) => !isOwnSession(session));

  return (
    <div className="flex flex-col gap-4">
      <div className="grid gap-4 lg:grid-cols-2">
        <CacheHealth ratio={data.cacheHitRatio} />
        <Connections metrics={data} ownCount={data.sessions.length - sessions.length} />
      </div>
      <Counters metrics={data} />
      <Section
        title="Active sessions"
        description="Everyone connected right now, busiest first. This page's own connection is left out."
      >
        <Sessions sessions={sessions} />
      </Section>
    </div>
  );
}

/** Reading metrics takes a connection of its own, which would always show up as one busy session. */
function isOwnSession({ applicationName, query }: ActiveSession): boolean {
  return applicationName === "" && /^SELECT\s+pid,\s+coalesce\(usename, ''\)/.test(query);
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
      hint: "Some reads go to disk. Normal right after a wake or a big scan.",
    };
  }
  return {
    label: "Low",
    fill: "bg-destructive",
    text: "text-destructive",
    hint: "Many reads go to disk. A missing index or a cold start can cause this.",
  };
}

function CacheHealth({ ratio }: { ratio: number }) {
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
        <p className="text-xs text-muted-foreground">{hint}</p>
      </div>
    </Section>
  );
}

function Connections({ metrics, ownCount }: { metrics: BranchObservability; ownCount: number }) {
  const active = Math.max(0, metrics.activeBackends - ownCount);
  const idle = metrics.idleBackends;
  const max = metrics.maxConnections;
  const used = [
    { label: "active", count: active, dot: "bg-live" },
    { label: "idle", count: idle, dot: "bg-idle" },
  ];
  const free = { label: "free", count: Math.max(0, max - active - idle), dot: "bg-foreground/15" };
  return (
    <Section>
      <div className="flex h-full flex-col gap-3 p-4">
        <h3 className="text-xs text-muted-foreground">Connections</h3>
        <p className="flex items-baseline gap-2 tabular-nums">
          <span className="text-2xl font-semibold tracking-tight">{active + idle}</span>
          <span className="text-xs text-muted-foreground">of {formatCount(max)} max</span>
          {metrics.waitingBackends > 0 ? (
            <span className="text-xs text-warn">{metrics.waitingBackends} waiting</span>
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

function Counters({ metrics }: { metrics: BranchObservability }) {
  const { xactCommit, xactRollback, deadlocks, tempBytes } = metrics;
  const total = xactCommit + xactRollback;
  const count = (n: number) => <span className="tabular-nums">{formatCount(n)}</span>;
  return (
    <dl className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border bg-border md:grid-cols-4">
      <Stat
        label="Commits"
        detail={
          deadlocks > 0 ? (
            <span className="text-warn">{plural(deadlocks, "deadlock")}</span>
          ) : (
            "No deadlocks"
          )
        }
      >
        {count(xactCommit)}
      </Stat>
      <Stat
        label="Rollbacks"
        detail={total > 0 ? `${formatPercent((xactRollback / total) * 100)} of transactions` : null}
      >
        {count(xactRollback)}
      </Stat>
      <Stat
        label="Database size"
        detail={tempBytes > 0 ? `${formatBytes(tempBytes)} spilled to temp files` : "No temp files"}
      >
        <span className="tabular-nums">{formatBytes(metrics.databaseSizeBytes)}</span>
      </Stat>
      <Stat
        label="Current WAL LSN"
        detail={metrics.inRecovery ? "Replaying, read only" : "Write position"}
      >
        <span className="-my-1.5 flex items-center gap-1 font-mono">
          {metrics.walLsn}
          <CopyButton value={metrics.walLsn} label="WAL LSN" />
        </span>
      </Stat>
      <Stat label="Tuples inserted">{count(metrics.tupInserted)}</Stat>
      <Stat label="Tuples updated">{count(metrics.tupUpdated)}</Stat>
      <Stat label="Tuples deleted">{count(metrics.tupDeleted)}</Stat>
      <Stat label="Tuples fetched">{count(metrics.tupFetched)}</Stat>
    </dl>
  );
}

function Sessions({ sessions }: { sessions: ActiveSession[] }) {
  if (sessions.length === 0) {
    return (
      <p className="px-4 py-6 text-sm text-muted-foreground">
        Nobody is connected. Sessions show up here as soon as a client connects.
      </p>
    );
  }
  return (
    <Table>
      <TableHeader>
        <TableRow className="hover:bg-transparent [&>th]:text-xs [&>th]:font-normal [&>th]:text-muted-foreground">
          <TableHead className="pl-4">State</TableHead>
          <TableHead>Role</TableHead>
          <TableHead className="hidden md:table-cell">Database</TableHead>
          <TableHead className="hidden lg:table-cell">Client</TableHead>
          <TableHead className="w-full">Query</TableHead>
          <TableHead className="text-right">For</TableHead>
          <TableHead className="hidden pr-4 text-right sm:table-cell">PID</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {sessions.map((session) => (
          <TableRow key={session.pid} className="[&>td]:text-xs">
            <TableCell className="pl-4">
              <SessionState state={session.state} />
            </TableCell>
            <TableCell className="font-mono">{session.username}</TableCell>
            <TableCell className="hidden font-mono md:table-cell">{session.database}</TableCell>
            <TableCell className="hidden text-muted-foreground lg:table-cell">
              {session.applicationName || "–"}
            </TableCell>
            <TableCell className="w-full max-w-0">
              <code className="block truncate font-mono" title={hidePasswords(session.query)}>
                {hidePasswords(session.query).replace(/\s+/g, " ") || "–"}
              </code>
            </TableCell>
            <TableCell className="text-right font-mono tabular-nums">
              {formatMs(Math.max(0, session.durationMs))}
            </TableCell>
            <TableCell className="hidden pr-4 text-right font-mono text-muted-foreground tabular-nums sm:table-cell">
              {session.pid}
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

function sessionTone(state: string): string {
  // A transaction left open holds locks and blocks vacuum.
  if (state.startsWith("idle in transaction")) return "border-warn/25 bg-warn/10 text-warn";
  if (state === "active") return "border-live/25 bg-live/10 text-live";
  return "text-muted-foreground";
}

function SessionState({ state }: { state: string }) {
  return (
    <Badge variant="outline" className={cn("font-normal", sessionTone(state))}>
      {state}
    </Badge>
  );
}
