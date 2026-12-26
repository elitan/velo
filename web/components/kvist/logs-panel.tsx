import { useState, type ReactNode } from "react";
import { CheckIcon, ChevronRightIcon } from "lucide-react";
import { api, type BranchView, type LogEntry } from "northstack";
import { Button } from "@/components/ui/button";
import { formatDateTime, formatMs, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { LiveBadge } from "./live-badge";
import { matches } from "./search-list";
import { Segmented } from "./segmented";
import {
  clockTime,
  DayDivider,
  dayLabel,
  groupRuns,
  Highlight,
  KeyHints,
  StreamBody,
  StreamEmpty,
  StreamFooter,
  StreamPanel,
  streamRow,
  StreamSearch,
  useToggleSet,
} from "./stream";
import { TimeAgo } from "./time";

const POLL_MS = 3_000;

const LEVELS = [
  { value: "ALL", label: "All" },
  { value: "SLOW", label: "Slow" },
  { value: "ERROR", label: "Failed" },
] as const;
type Level = (typeof LEVELS)[number]["value"];

const HINTS: ReadonlyArray<[string, string]> = [
  ["↑↓", "move"],
  ["↵", "details"],
  ["/", "search"],
];

/** The latest slow and failed queries. The server keeps a few hundred, so all of them are here. */
export function LogsPanel({ view }: { view: BranchView }) {
  const { id: branchId, projectId, slug } = view.branch;
  const { entries, slowQueryMs } = api.observability.logs.useQuery(
    { projectId, branchId },
    { refetchInterval: POLL_MS },
  );
  const [level, setLevel] = useState<Level>("ALL");
  const [text, setText] = useState("");
  const { open, toggle } = useToggleSet();

  const query = text.trim();
  const shown = entries.filter(
    (e) =>
      (level === "ALL" || e.level === level) &&
      matches(query, e.query, e.message, e.sqlstate ?? "", e.applicationName, e.username, e.database),
  );
  const failed = shown.filter((e) => e.level === "ERROR").length;
  const slow = slowQueryMs === null ? null : formatMs(slowQueryMs);
  const days = groupRuns(shown, (e) => dayLabel(new Date(e.timestamp)));

  return (
    <StreamPanel
      toolbar={
        <>
          <Segmented aria-label="Kind" value={level} options={LEVELS} onChange={setLevel} />
          <StreamSearch
            value={text}
            onChange={setText}
            label="Search query or error"
            className="sm:ml-auto sm:max-w-72"
          />
          <LiveBadge title={`Updates every ${POLL_MS / 1000} seconds`} />
        </>
      }
    >
      {entries.length === 0 ? (
        <StreamEmpty>
          <CheckIcon aria-hidden="true" className="size-5 opacity-60" />
          <p>
            {slow
              ? `No query on ${slug} failed or took ${slow} or longer.`
              : `No query on ${slug} failed. Slow queries aren't logged on this server.`}
          </p>
        </StreamEmpty>
      ) : shown.length === 0 ? (
        <StreamEmpty>
          <p>None of {plural(entries.length, "entry", "entries")} matches.</p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => {
              setLevel("ALL");
              setText("");
            }}
          >
            Clear filters
          </Button>
        </StreamEmpty>
      ) : (
        <StreamBody label="Slow and failed queries, newest first" className="@container">
          {days.map((day) => (
            <Day key={day.key} label={day.key} count={plural(day.rows.length, "query", "queries")}>
              {day.rows.map((entry) => (
                <LogRow
                  key={entry.id}
                  entry={entry}
                  query={query}
                  expanded={open.has(String(entry.id))}
                  onToggle={() => toggle(String(entry.id))}
                />
              ))}
            </Day>
          ))}
        </StreamBody>
      )}
      <StreamFooter>
        <p role="status" className="flex flex-wrap gap-x-3">
          <span>{plural(shown.length, "query", "queries")}</span>
          {failed > 0 ? <span className="text-destructive">{failed} failed</span> : null}
          {slow ? <span>Slow is {slow} or longer</span> : null}
        </p>
        <KeyHints hints={HINTS} />
      </StreamFooter>
    </StreamPanel>
  );
}

function Day({ label, count, children }: { label: string; count: string; children: ReactNode }) {
  return (
    <>
      <DayDivider label={label} count={count} />
      {children}
    </>
  );
}

function LogRow({
  entry,
  query,
  expanded,
  onToggle,
}: {
  entry: LogEntry;
  query: string;
  expanded: boolean;
  onToggle: () => void;
}) {
  const isError = entry.level === "ERROR";
  const tone = isError ? "text-destructive" : "text-warn";
  return (
    <li className={cn("border-b border-border/60 last:border-b-0", expanded && "bg-muted/40")}>
      <div className="group relative">
        <span
          aria-hidden="true"
          className={cn("absolute inset-y-0 left-0 w-0.5", isError ? "bg-destructive" : "bg-warn")}
        />
        <button
          type="button"
          {...streamRow}
          aria-expanded={expanded}
          aria-label={`${isError ? `Failed: ${entry.message}` : "Slow"}, ${entry.query}`}
          onClick={onToggle}
          className="absolute inset-0 outline-none group-hover:bg-muted/50 focus-visible:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:ring-inset"
        />
        <div className="pointer-events-none relative grid grid-cols-[3rem_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-0.5 px-4 py-2 text-xs @2xl:grid-cols-[4.5rem_3rem_minmax(0,1fr)_5rem_1rem]">
          <time
            dateTime={entry.timestamp}
            title={formatDateTime(entry.timestamp)}
            className="hidden font-mono text-muted-foreground tabular-nums @2xl:block"
          >
            {clockTime(new Date(entry.timestamp))}
          </time>
          <span className={cn("font-medium", tone)}>{isError ? "Failed" : "Slow"}</span>
          <span className="min-w-0">
            <code className="block truncate font-mono">
              <Highlight text={entry.query || "Empty query"} query={query} />
            </code>
            {isError ? (
              <span className="block truncate text-muted-foreground">
                <Highlight text={entry.message} query={query} />
              </span>
            ) : null}
          </span>
          <span className="text-right font-mono tabular-nums">{formatMs(entry.durationMs)}</span>
          <ChevronRightIcon
            aria-hidden="true"
            className={cn(
              "hidden size-3.5 opacity-40 transition-transform group-hover:opacity-80 @2xl:block",
              expanded && "rotate-90 opacity-80",
            )}
          />
        </div>
      </div>
      {expanded ? <LogDetails entry={entry} /> : null}
    </li>
  );
}

function LogDetails({ entry }: { entry: LogEntry }) {
  return (
    <dl className="grid grid-cols-[5rem_minmax(0,1fr)] gap-x-4 gap-y-1.5 border-t border-dashed border-border/60 px-4 py-3 text-xs [&>dt]:text-muted-foreground">
      <dt>When</dt>
      <dd className="tabular-nums">
        {formatDateTime(entry.timestamp)}{" "}
        <span className="text-muted-foreground">
          (<TimeAgo iso={entry.timestamp} />)
        </span>
      </dd>
      {entry.sqlstate ? (
        <>
          <dt>Error</dt>
          <dd className="break-words">
            {entry.message} <span className="font-mono text-muted-foreground">{entry.sqlstate}</span>
          </dd>
        </>
      ) : null}
      <dt>Query</dt>
      <dd className="flex items-start gap-1">
        <code className="min-w-0 font-mono break-words whitespace-pre-wrap">{entry.query}</code>
        <CopyButton value={entry.query} label="query" className="size-6 shrink-0" />
      </dd>
      <dt>Session</dt>
      <dd className="font-mono break-words">
        {entry.username} / {entry.database}
        <span className="text-muted-foreground">
          {" "}
          pid {entry.pid}
          {entry.applicationName ? `, ${entry.applicationName}` : ""}
        </span>
      </dd>
    </dl>
  );
}
