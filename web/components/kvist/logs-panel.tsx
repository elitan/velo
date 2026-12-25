import { useDeferredValue, useEffect, useState, type ReactNode } from "react";
import { useIsFetching, useQueryClient } from "@tanstack/react-query";
import { FileTextIcon, RadioIcon, RefreshCwIcon, WrapTextIcon } from "lucide-react";
import { api, type LogEntry } from "northstack";
import { Button } from "@/components/ui/button";
import { formatCount, hidePasswords, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { PanelBoundary } from "./panel-boundary";
import { Segmented } from "./segmented";
import {
  DayDivider,
  groupRuns,
  Highlight,
  KeyHints,
  StreamBody,
  StreamEmpty,
  StreamFooter,
  StreamPanel,
  StreamProgress,
  streamRow,
  StreamSearch,
  ToggleChip,
} from "./stream";
import { StreamSkeleton } from "./stream-skeleton";

const LOGS_KEY = ["observability", "logs"];
const LIMIT = 300;
const FOLLOW_MS = 3_000;

const LEVELS = [
  { value: "ALL", label: "All" },
  { value: "FATAL", label: "Fatal" },
  { value: "ERROR", label: "Error" },
  { value: "WARNING", label: "Warning" },
  { value: "LOG", label: "Log" },
] as const;
type Level = (typeof LEVELS)[number]["value"];

const HINTS: ReadonlyArray<[string, string]> = [
  ["↑↓", "move"],
  ["/", "search"],
  ["esc", "clear"],
];

/** Logs are a file on disk, so they load without waking the branch. */
export function LogsPanel({ branchId }: { branchId: string }) {
  const queryClient = useQueryClient();
  const isFetching = useIsFetching({ queryKey: LOGS_KEY }) > 0;
  const [level, setLevel] = useState<Level>("ALL");
  const [text, setText] = useState("");
  const [wrap, setWrap] = useState(true);
  const [follow, setFollow] = useState(false);
  const settled = useSettled(text.trim(), 200);
  // Old lines stay up while new ones load.
  const shownLevel = useDeferredValue(level);
  const shownSearch = useDeferredValue(settled);
  const stale = shownLevel !== level || shownSearch !== text.trim();

  return (
    <StreamPanel
      toolbar={
        <>
          <Segmented aria-label="Severity" value={level} options={LEVELS} onChange={setLevel} />
          <StreamSearch value={text} onChange={setText} label="Search logs" />
          <div className="flex items-center gap-2">
            <ToggleChip pressed={wrap} onPressedChange={setWrap} title="Wrap long lines">
              <WrapTextIcon />
              Wrap
            </ToggleChip>
            <ToggleChip
              pressed={follow}
              onPressedChange={setFollow}
              title={`Check for new lines every ${FOLLOW_MS / 1000} seconds`}
            >
              {follow ? <LiveDot /> : <RadioIcon />}
              Follow
            </ToggleChip>
            <Button
              variant="outline"
              size="icon-sm"
              aria-label="Refresh logs"
              title="Refresh"
              disabled={isFetching}
              onClick={() => queryClient.invalidateQueries({ queryKey: LOGS_KEY })}
            >
              <RefreshCwIcon className={cn(isFetching && !follow && "animate-spin")} />
            </Button>
          </div>
        </>
      }
    >
      <StreamProgress active={stale} />
      <PanelBoundary fallback={<StreamSkeleton />}>
        <LogStream
          branchId={branchId}
          level={shownLevel}
          search={shownSearch}
          wrap={wrap}
          follow={follow}
        />
      </PanelBoundary>
    </StreamPanel>
  );
}

function LiveDot() {
  return (
    <span aria-hidden="true" className="relative flex size-2">
      <span className="absolute inline-flex size-full animate-ping rounded-full bg-live opacity-60" />
      <span className="relative inline-flex size-2 rounded-full bg-live" />
    </span>
  );
}

/** The value once it has stopped changing. */
function useSettled(value: string, delayMs: number): string {
  const [settled, setSettled] = useState(value);
  useEffect(
    function settle() {
      const timer = setTimeout(() => setSettled(value), delayMs);
      return () => clearTimeout(timer);
    },
    [value, delayMs],
  );
  return settled;
}

type LogGroup = { entry: LogEntry; details: LogEntry[] };

// Postgres writes these on their own lines, right after the message they belong to.
const DETAIL_LEVELS = new Set(["DETAIL", "HINT", "STATEMENT", "INFO", "CONTEXT", "QUERY"]);

/** Newest first, with each message's detail lines under it in the order they were written. */
function groupEntries(newestFirst: LogEntry[]): LogGroup[] {
  const groups: LogGroup[] = [];
  let details: LogEntry[] = [];
  let previousLine: number | undefined;

  // A search can match a detail without its message.
  function flushOrphans() {
    for (const entry of details) groups.push({ entry, details: [] });
    details = [];
  }

  for (const entry of newestFirst) {
    if (previousLine !== entry.lineNumber + 1) flushOrphans();
    previousLine = entry.lineNumber;
    if (DETAIL_LEVELS.has(entry.level)) {
      details.push(entry);
    } else {
      groups.push({ entry, details: details.reverse() });
      details = [];
    }
  }
  flushOrphans();
  return groups;
}

type Stamp = { day: string; time: string; zone: string };

/** Postgres writes `2026-12-25 14:03:27.123 UTC`. Shown as written, in the server's zone. */
function parseStamp(timestamp: string | null): Stamp | null {
  const match = timestamp?.match(/^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}:\d{2}:\d{2})(\.\d+)?\s*(.*)$/);
  if (!match) return null;
  const [, year, month, day, clock, fraction, zone] = match;
  const date = new Date(Date.UTC(Number(year), Number(month) - 1, Number(day)));
  const thisYear = new Date().getUTCFullYear() === Number(year);
  return {
    day: date.toLocaleDateString(undefined, {
      timeZone: "UTC",
      weekday: "short",
      month: "short",
      day: "numeric",
      year: thisYear ? undefined : "numeric",
    }),
    time: `${clock}${fraction ? fraction.slice(0, 4) : ""}`,
    zone: zone ?? "",
  };
}

function LogStream({
  branchId,
  level,
  search,
  wrap,
  follow,
}: {
  branchId: string;
  level: Level;
  search: string;
  wrap: boolean;
  follow: boolean;
}) {
  const { entries } = api.observability.logs.useQuery(
    {
      branchId,
      limit: LIMIT,
      level: level === "ALL" ? undefined : level,
      search: search || undefined,
    },
    { refetchInterval: follow ? FOLLOW_MS : undefined },
  );

  if (entries.length === 0) {
    const kind = level === "ALL" ? "" : `${level.toLowerCase()} `;
    return (
      <StreamEmpty>
        <FileTextIcon aria-hidden="true" className="size-5 opacity-60" />
        <p>
          {search
            ? `No ${kind}lines contain "${search}".`
            : kind
              ? `No ${kind}lines in this log.`
              : "The log is empty."}
        </p>
      </StreamEmpty>
    );
  }

  const groups = groupEntries(entries).map((group) => ({
    ...group,
    stamp: parseStamp(group.entry.timestamp),
  }));
  const days = groupRuns(groups, (group) => group.stamp?.day ?? "");
  const errors = entries.filter((e) => e.level === "ERROR" || e.level === "FATAL" || e.level === "PANIC").length;
  const warnings = entries.filter((e) => e.level === "WARNING").length;

  return (
    <>
      <StreamBody label="Log lines, newest first" className="font-mono text-xs leading-5">
        {days.map((day, index) => (
          <LogDay key={`${day.key}-${index}`} label={day.key} count={plural(day.rows.length, "message")}>
            {day.rows.map((group) => (
              <LogLine key={group.entry.lineNumber} {...group} search={search} wrap={wrap} />
            ))}
          </LogDay>
        ))}
      </StreamBody>
      <StreamFooter>
        <p role="status" className="flex flex-wrap items-center gap-x-3">
          <span>
            {entries.length >= LIMIT
              ? `Newest ${formatCount(LIMIT)} lines. Search to go further back.`
              : `${plural(entries.length, "line")}, newest first`}
          </span>
          {errors > 0 ? <span className="text-destructive">{plural(errors, "error")}</span> : null}
          {warnings > 0 ? <span className="text-warn">{plural(warnings, "warning")}</span> : null}
        </p>
        <KeyHints hints={HINTS} />
      </StreamFooter>
    </>
  );
}

function LogDay({
  label,
  count,
  children,
}: {
  label: string;
  count: string;
  children: ReactNode;
}) {
  return (
    <>
      {label ? <DayDivider label={label} count={count} /> : null}
      {children}
    </>
  );
}

const TONES: Record<string, { rail: string; row: string; level: string }> = {
  PANIC: { rail: "bg-destructive", row: "bg-destructive/[0.06]", level: "text-destructive" },
  FATAL: { rail: "bg-destructive", row: "bg-destructive/[0.06]", level: "text-destructive" },
  ERROR: { rail: "bg-destructive", row: "bg-destructive/[0.04]", level: "text-destructive" },
  WARNING: { rail: "bg-warn", row: "bg-warn/[0.04]", level: "text-warn" },
};
const PLAIN = { rail: "bg-transparent", row: "", level: "text-muted-foreground" };

function LogLine({
  entry,
  details,
  stamp,
  search,
  wrap,
}: LogGroup & { stamp: Stamp | null; search: string; wrap: boolean }) {
  const tone = TONES[entry.level] ?? PLAIN;
  const raw = [entry, ...details].map((line) => hidePasswords(line.raw)).join("\n");
  const lineText = wrap ? "break-words whitespace-pre-wrap" : "truncate";

  return (
    <li
      {...streamRow}
      tabIndex={0}
      className={cn(
        "group relative grid grid-cols-[minmax(0,1fr)_auto] gap-x-3 border-b border-border/50 py-1.5 pr-2 pl-4 outline-none last:border-b-0 hover:bg-muted/50 focus-visible:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:ring-inset md:grid-cols-[7.5rem_4.5rem_minmax(0,1fr)_auto]",
        tone.row,
      )}
    >
      <span aria-hidden="true" className={cn("absolute inset-y-0 left-0 w-0.5", tone.rail)} />
      <span
        className="flex gap-3 whitespace-nowrap text-muted-foreground tabular-nums md:block"
        title={entry.timestamp ?? undefined}
      >
        {stamp ? stamp.time : <span className="opacity-70">#{entry.lineNumber}</span>}
        <span className={cn("font-medium md:hidden", tone.level)}>{entry.level}</span>
      </span>
      <span className={cn("hidden font-medium md:block", tone.level)}>{entry.level}</span>
      <div className="min-w-0">
        <p className={lineText}>
          <Highlight text={hidePasswords(entry.message)} query={search} />
        </p>
        {details.map((detail) => (
          <p
            key={detail.lineNumber}
            className={cn(
              "text-muted-foreground",
              lineText,
              detail.level === "STATEMENT" &&
                "mt-0.5 rounded-sm border-l-2 border-border bg-muted/50 py-0.5 pl-2 text-foreground/80",
            )}
          >
            {detail.level === "INFO" ? null : (
              <span className="mr-2 text-[0.625rem] tracking-wide uppercase opacity-70">
                {detail.level}
              </span>
            )}
            <Highlight text={hidePasswords(detail.message)} query={search} />
          </p>
        ))}
      </div>
      <CopyButton
        value={raw}
        label="log line"
        className="col-start-2 row-start-1 size-6 opacity-0 group-hover:opacity-100 group-focus-visible:opacity-100 focus-visible:opacity-100 md:col-start-auto md:row-start-auto"
      />
    </li>
  );
}
