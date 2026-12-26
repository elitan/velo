import type { BranchCloneStrategy, PhaseTimings } from "northstack";

// Keeps a number and its unit on one line.
const NBSP = "\u00a0";

/** `27 µs`, `1.62 ms`, `22.4 ms`, `184 ms`, `1.24 s`. */
export function formatMs(ms: number): string {
  // The native engine is this fast, and "0.03 ms" hides most of the number.
  if (ms > 0 && ms < 0.1) return `${Number((ms * 1000).toPrecision(2))}${NBSP}µs`;
  // Each step starts where rounding reaches it, so this never says "1000 ms".
  if (ms >= 999.5) return `${(ms / 1000).toFixed(2)}${NBSP}s`;
  if (ms >= 99.95) return `${Math.round(ms)}${NBSP}ms`;
  if (ms >= 9.995) return `${ms.toFixed(1)}${NBSP}ms`;
  return `${ms.toFixed(2)}${NBSP}ms`;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["kB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1023.5 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value < 9.95 ? value.toFixed(1) : Math.round(value)} ${units[unit]}`;
}

export function formatCount(n: number): string {
  return n.toLocaleString("en-US");
}

/** `99.6%`, `100%`. Rounds down, so a near miss never reads as perfect. */
export function formatPercent(pct: number): string {
  // Clear the noise of floating point first: 0.57 * 100 is 56.99999999999999.
  const floored = Math.floor(Number((pct * 10).toFixed(6))) / 10;
  return `${Number.isInteger(floored) ? floored : floored.toFixed(1)}%`;
}

export function plural(n: number, one: string, many = `${one}s`): string {
  return `${formatCount(n)} ${n === 1 ? one : many}`;
}

/** `45s`, `5m`, `1h 20m`, `6d 23h`. Two units at most. */
export function formatDuration(totalSecs: number): string {
  const secs = Math.max(0, Math.round(totalSecs));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return mins % 60 ? `${hours}h ${mins % 60}m` : `${hours}h`;
  const days = Math.floor(hours / 24);
  return hours % 24 ? `${days}d ${hours % 24}h` : `${days}d`;
}

/** One coarse unit for long spans: `45 seconds`, `10 days`, `6 months`, `2 years`. */
export function formatSpan(totalSecs: number): string {
  const secs = Math.max(0, Math.round(totalSecs));
  if (secs < 60) return plural(secs, "second");
  if (secs < 3600) return plural(Math.floor(secs / 60), "minute");
  if (secs < 48 * 3600) return plural(Math.floor(secs / 3600), "hour");
  const days = Math.floor(secs / 86_400);
  if (days < 60) return plural(days, "day");
  if (days < 730) return plural(Math.round(days / 30.44), "month");
  return plural(Math.round(days / 365.25), "year");
}

/** `just now`, `10 days ago`, `6 months ago`. */
export function formatAge(secs: number): string {
  return secs < 10 ? "just now" : `${formatSpan(secs)} ago`;
}

/** `77% saved`, or null when there is nothing to compare. */
export function formatSavings(compressed: number, logical: number): string | null {
  if (logical <= 0 || compressed >= logical) return null;
  return `${Math.round((1 - compressed / logical) * 100)}% saved`;
}

/** Time to the second, local unless given a zone. The year shows only when it isn't this one. */
export function formatDateTime(iso: string, timeZone?: string): string {
  const date = new Date(iso);
  const yearOf = (d: Date) => d.toLocaleDateString("en-US", { timeZone, year: "numeric" });
  return date.toLocaleString(undefined, {
    timeZone,
    year: yearOf(date) === yearOf(new Date()) ? undefined : "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

const STRATEGY_LABELS: Record<BranchCloneStrategy, string> = {
  warm_standby: "Warm standby",
  clean_snapshot: "Clean snapshot",
  checkpoint_cow: "Checkpoint COW",
  crash_cow: "Crash COW",
};

/**
 * How an operation was done, as the server names it in events and benchmark steps.
 * `event_labels` on the server has the same names, for the search.
 */
const METHOD_LABELS: Record<string, string> = {
  tier1_sigstop: "Tier 1",
  tier1_sigcont: "Tier 1",
  tier2_clean_stop: "Tier 2",
  tier2_cold_start: "Tier 2",
  snapshot_cow: "COW clone",
  backup_archive: "Compressed copy",
  pitr_cow_snapshot: "Snapshot + WAL",
  pitr_backup_archive: "Backup + WAL",
  kvistdb_cow_dag: "Commit pointer",
  kvistdb_cow_snapshot: "Commit pointer",
  kvistdb_snapshot: "Commit pointer",
  kvistdb_rollback: "Commit pointer",
  kvistdb_zero_replay_pitr: "Commit history",
  kvistdb_merkle_diff: "Page diff",
  kvistdb_3way_merge: "3-way merge",
  kvistdb_backup: "Page copy",
  kvistdb_backup_restore: "Page copy",
  scram_sha_256: "SCRAM-SHA-256",
};

export function strategyLabel(strategy: string): string {
  return STRATEGY_LABELS[strategy as BranchCloneStrategy] ?? METHOD_LABELS[strategy] ?? strategy;
}

/** The phases that took time, e.g. `quiesce 1.20 ms, ready 20.9 ms`. */
export function describePhases(timings: PhaseTimings): string {
  const phases: Array<[string, number]> = [
    ["quiesce", timings.quiesce_ms],
    ["clone", timings.clone_ms],
    ["prepare", timings.prepare_ms],
    ["spawn", timings.spawn_ms],
    ["ready", timings.ready_ms],
  ];
  return phases
    .filter(([, ms]) => ms >= 0.01)
    .map(([name, ms]) => `${name} ${formatMs(ms)}`)
    .join(", ");
}

/** Mirrors the server's slug rule closely enough for a live preview. */
export function previewSlug(name: string): string {
  return name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_-]/gu, "-");
}

/** `postgres (PostgreSQL) 18.6 (Homebrew)` becomes `18.6`. */
export function shortPgVersion(raw: string): string {
  return raw.match(/\d+(?:\.\d+)*/)?.[0] ?? raw;
}
