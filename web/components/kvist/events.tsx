import { useDeferredValue, useState, type ReactNode } from "react";
import {
  ArchiveIcon,
  CameraIcon,
  ChevronRightIcon,
  FlameIcon,
  GitBranchPlusIcon,
  GitMergeIcon,
  HistoryIcon,
  KeyRoundIcon,
  PlayIcon,
  RotateCcwIcon,
  SnowflakeIcon,
  SquareIcon,
  Trash2Icon,
  ZapIcon,
  type LucideIcon,
} from "lucide-react";
import { api, type BranchEvent, type BranchEventType } from "northstack";
import { Button } from "@/components/ui/button";
import { formatDateTime, plural, strategyLabel } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { MICRO_BAR_MAX_MS, MicroBar, Ms } from "./latency";
import { PanelBoundary } from "./panel-boundary";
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
  StreamProgress,
  streamRow,
  StreamSearch,
  useToggleSet,
} from "./stream";
import { StreamSkeleton } from "./stream-skeleton";
import { TimeAgo } from "./time";

type Tone = { text: string; rail: string };
const LIVE: Tone = { text: "text-live", rail: "bg-live" };
const FROZEN: Tone = { text: "text-frozen", rail: "bg-frozen" };
const IDLE: Tone = { text: "text-idle", rail: "bg-idle" };
const MUTED: Tone = { text: "text-muted-foreground", rail: "bg-muted-foreground/60" };
const WARN: Tone = { text: "text-warn", rail: "bg-warn" };
const DANGER: Tone = { text: "text-destructive", rail: "bg-destructive" };

/** Some events refine a base type using their strategy/detail. */
type EventKind = BranchEventType | "backed_up" | "recovered" | "restored";

function kindOf({ eventType, strategy, detail }: BranchEvent): EventKind {
  if (eventType === "merged" || (eventType === "reset" && strategy === "kvistdb_3way_merge")) {
    return "merged";
  }
  if (eventType === "snapshotted" && (strategy === "backup_archive" || strategy === "kvistdb_backup")) {
    return "backed_up";
  }
  if (eventType === "created" && detail?.startsWith("Recovered")) return "recovered";
  if (eventType === "rolled_back" && detail?.startsWith("Restored")) return "restored";
  return eventType;
}

const EVENTS: Record<EventKind, { label: string; icon: LucideIcon; tone: Tone }> = {
  created: { label: "Created", icon: GitBranchPlusIcon, tone: LIVE },
  warm_promoted: { label: "Created from standby", icon: ZapIcon, tone: LIVE },
  frozen: { label: "Frozen", icon: SnowflakeIcon, tone: FROZEN },
  thawed: { label: "Thawed", icon: FlameIcon, tone: LIVE },
  stopped: { label: "Stopped", icon: SquareIcon, tone: IDLE },
  cold_woken: { label: "Cold start", icon: PlayIcon, tone: LIVE },
  snapshotted: { label: "Snapshot", icon: CameraIcon, tone: MUTED },
  rolled_back: { label: "Rolled back", icon: HistoryIcon, tone: WARN },
  reset: { label: "Reset", icon: RotateCcwIcon, tone: WARN },
  deleted: { label: "Deleted", icon: Trash2Icon, tone: DANGER },
  merged: { label: "Merged", icon: GitMergeIcon, tone: MUTED },
  password_rotated: { label: "Password rotated", icon: KeyRoundIcon, tone: WARN },
  backed_up: { label: "Backup", icon: ArchiveIcon, tone: MUTED },
  recovered: { label: "Recovered", icon: HistoryIcon, tone: LIVE },
  restored: { label: "Restored in place", icon: HistoryIcon, tone: WARN },
};

type EventFilter = "all" | "branches" | "compute" | "copies" | "rewrites";

const EVENT_FILTERS: ReadonlyArray<{ value: EventFilter; label: string }> = [
  { value: "all", label: "All" },
  { value: "branches", label: "Branches" },
  { value: "compute", label: "Wake & freeze" },
  { value: "copies", label: "Snapshots & backups" },
  { value: "rewrites", label: "Merges & resets" },
];

const FILTER_OF: Record<EventKind, Exclude<EventFilter, "all">> = {
  created: "branches",
  warm_promoted: "branches",
  deleted: "branches",
  password_rotated: "branches",
  frozen: "compute",
  thawed: "compute",
  stopped: "compute",
  cold_woken: "compute",
  recovered: "branches",
  snapshotted: "copies",
  backed_up: "copies",
  merged: "rewrites",
  rolled_back: "rewrites",
  reset: "rewrites",
  restored: "rewrites",
};

/** The most the server returns in one call. */
const PROJECT_LIMIT = 200;
const BRANCH_LIMIT = 100;

const HINTS: ReadonlyArray<[string, string]> = [
  ["↑↓", "move"],
  ["↵", "details"],
  ["/", "search"],
];

/** Freeze events carry a fixed duration from the server, not a measurement. Zero means the same. */
function measuredMs(event: BranchEvent): number | null {
  return event.eventType === "frozen" || event.durationMs === 0 ? null : event.durationMs;
}

/**
 * The part of the detail a row doesn't already say. The event, its duration and
 * its method have their own columns, and the full text is one click away.
 */
function summarize(detail: string): string {
  return detail
    .replace(/^Tier-\d [^(]*\((.*)\)$/, "$1")
    .replace(/^Woke branch in .*$/, "")
    .replace(/^Deleted branch and reclaimed .*$/, "")
    .replace(/ via [a-z0-9_]+/, "")
    .replace(/ in [\d.]+ ?ms/, "")
    .replace(/ \([\d.]+ ?ms\)/, "")
    .replace(/ \((?:zero connection-string change|O\(1\)[^)]*)\)/, "")
    .replace(/^Atomically reset (?:'[^']*' to|from) '?([^']*)'?$/, "From $1")
    .replace(/^(?:Created|Recovered branch) from /, "From ")
    .replace(/^(?:Captured COW snapshot|Created (?:compressed|KvistDB CoW page) backup) '([^']*)'/, "$1")
    .replace(/^Rolled back '[^']*' to snapshot '([^']*)'$/, "To $1")
    .replace(/^Restored '[^']*' in-place from /, "From ")
    .replace(/^3-way merged '([^']*)' into '[^']*'/, "From $1")
    .replace(/, 0 (?:schema|column) merges/g, "")
    .replace(/\bcow_snapshot:/, "snapshot ")
    .replace(/\bbackup_archive:/, "backup ")
    .replace(/\bkvistdb_commit_dag\b/, "the commit history")
    .replace(" -> ", " → ");
}

/** The smallest round scale that fits every row, so a fast engine's bars still differ. */
function barScale(events: BranchEvent[]): number {
  const slowest = Math.max(0, ...events.map((event) => measuredMs(event) ?? 0));
  return [1, 10].find((max) => slowest <= max) ?? MICRO_BAR_MAX_MS;
}

type Scope = { projectId: string } | { branchId: string };

/**
 * Branch operations newest first, grouped by day, with filters and search.
 * Pass a project for the whole project, or a branch for one branch's history.
 */
export function EventStream({ scope }: { scope: Scope }) {
  const [filter, setFilter] = useState<EventFilter>("all");
  const [query, setQuery] = useState("");
  const shownQuery = useDeferredValue(query.trim());
  const showBranch = "projectId" in scope;

  return (
    <StreamPanel
      toolbar={
        <>
          <Segmented
            aria-label="Event type"
            value={filter}
            options={EVENT_FILTERS}
            onChange={setFilter}
          />
          <StreamSearch
            value={query}
            onChange={setQuery}
            label={showBranch ? "Search branch or event" : "Search events"}
            className="sm:ml-auto sm:max-w-72"
          />
        </>
      }
    >
      <PanelBoundary fallback={<StreamSkeleton />}>
        <EventRows
          scope={scope}
          showBranch={showBranch}
          filter={filter}
          query={shownQuery}
          stale={shownQuery !== query.trim()}
          onClearFilters={() => {
            setFilter("all");
            setQuery("");
          }}
        />
      </PanelBoundary>
    </StreamPanel>
  );
}

function EventRows({
  scope,
  showBranch,
  filter,
  query,
  stale,
  onClearFilters,
}: {
  scope: Scope;
  showBranch: boolean;
  filter: EventFilter;
  query: string;
  stale: boolean;
  onClearFilters: () => void;
}) {
  const limit = showBranch ? PROJECT_LIMIT : BRANCH_LIMIT;
  const { events } = api.branches.events.useQuery({ ...scope, limit });
  const { open, toggle } = useToggleSet();

  if (events.length === 0) {
    return (
      <StreamEmpty>
        <HistoryIcon aria-hidden="true" className="size-5 opacity-60" />
        <p>
          {showBranch
            ? "Creates, wakes and snapshots show up here with their latency."
            : "Nothing has happened on this branch yet."}
        </p>
      </StreamEmpty>
    );
  }

  const shown = events.filter(
    (event) =>
      (filter === "all" || FILTER_OF[kindOf(event)] === filter) &&
      matches(
        query,
        showBranch ? event.branchSlug : "",
        EVENTS[kindOf(event)].label,
        event.detail ?? "",
        event.strategy ? strategyLabel(event.strategy) : "",
      ),
  );
  const total =
    events.length < limit ? plural(events.length, "event") : `the latest ${limit} events`;
  const scale = barScale(events);
  const days = groupRuns(shown, (event) => dayLabel(new Date(event.createdAt)));

  return (
    <>
      <StreamProgress active={stale} />
      {shown.length === 0 ? (
        <StreamEmpty>
          <p>Nothing in {total} matches.</p>
          <Button type="button" variant="outline" size="sm" onClick={onClearFilters}>
            Clear filters
          </Button>
        </StreamEmpty>
      ) : (
        <StreamBody label="Events, newest first" className="@container">
          {days.map((day) => (
            <DaySection key={day.key} label={day.key} count={plural(day.rows.length, "event")}>
              {day.rows.map((event) => (
                <EventRow
                  key={event.id}
                  event={event}
                  showBranch={showBranch}
                  query={query}
                  scale={scale}
                  expanded={open.has(event.id)}
                  onToggle={() => toggle(event.id)}
                />
              ))}
            </DaySection>
          ))}
        </StreamBody>
      )}
      <StreamFooter>
        <p role="status">
          {shown.length === events.length ? total : `${shown.length} of ${total}`}
        </p>
        <div className="flex items-center gap-4">
          <KeyHints hints={HINTS} />
          <p>Bars 0–{scale} ms</p>
        </div>
      </StreamFooter>
    </>
  );
}

function DaySection({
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
      <DayDivider label={label} count={count} />
      {children}
    </>
  );
}

// Columns line up across rows once the panel is wide enough.
const WIDE_COLUMNS =
  "@3xl:grid-cols-[4.5rem_1rem_10rem_minmax(0,1fr)_3rem_4.5rem] @3xl:grid-rows-1 @3xl:gap-x-4";
const WIDE_COLUMNS_WITH_BRANCH =
  "@3xl:grid-cols-[4.5rem_1rem_10rem_minmax(8rem,14rem)_minmax(0,1fr)_3rem_4.5rem] @3xl:grid-rows-1 @3xl:gap-x-4";

function EventRow({
  event,
  showBranch,
  query,
  scale,
  expanded,
  onToggle,
}: {
  event: BranchEvent;
  showBranch: boolean;
  query: string;
  /** Full width of the latency bars, in ms. */
  scale: number;
  expanded: boolean;
  onToggle: () => void;
}) {
  const { label, icon: Icon, tone } = EVENTS[kindOf(event)];
  const summary = summarize(event.detail ?? "");
  const durationMs = measuredMs(event);
  const date = new Date(event.createdAt);
  const time = clockTime(date);

  return (
    <li className={cn("border-b border-border/60 last:border-b-0", expanded && "bg-muted/40")}>
      <div className="group relative">
        <span
          aria-hidden="true"
          className={cn(
            "absolute inset-y-0 left-0 w-0.5 opacity-0 transition-opacity group-hover:opacity-100",
            tone.rail,
            expanded && "opacity-100",
          )}
        />
        <button
          type="button"
          {...streamRow}
          aria-expanded={expanded}
          aria-label={`${label}${showBranch ? ` on ${event.branchSlug}` : ""}, ${formatDateTime(event.createdAt)}`}
          onClick={onToggle}
          className="absolute inset-0 outline-none group-hover:bg-muted/50 focus-visible:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:ring-inset"
        />
        <div
          className={cn(
            "pointer-events-none relative grid grid-cols-[1rem_minmax(0,1fr)_auto] grid-rows-[auto_auto] items-center gap-x-3 gap-y-0.5 py-2 pr-4 pl-4 text-xs text-muted-foreground",
            showBranch ? WIDE_COLUMNS_WITH_BRANCH : WIDE_COLUMNS,
          )}
        >
          <time
            dateTime={event.createdAt}
            className="hidden font-mono tabular-nums @3xl:block"
            title={formatDateTime(event.createdAt)}
          >
            {time}
          </time>
          <Icon aria-hidden="true" className={cn("row-span-2 size-3.5 @3xl:row-span-1", tone.text)} />
          <span className="flex min-w-0 items-center gap-2 text-foreground">
            <span className="truncate text-sm font-medium @3xl:text-xs @3xl:font-normal">
              {showBranch ? (
                <span className="@3xl:hidden">
                  <BranchName event={event} query={query} />
                </span>
              ) : null}
              <span className={cn(showBranch && "hidden @3xl:inline")}>
                <Highlight text={label} query={query} />
              </span>
            </span>
          </span>
          {showBranch ? (
            <span className="hidden min-w-0 truncate text-sm font-medium text-foreground @3xl:block">
              <BranchName event={event} query={query} />
            </span>
          ) : null}
          <span className="col-start-2 row-start-2 flex min-w-0 items-center gap-2 @3xl:col-start-auto @3xl:row-start-auto">
            <span className="shrink-0 @3xl:hidden">
              {showBranch ? `${label} · ` : ""}
              <span className="font-mono tabular-nums">{time}</span>
            </span>
            {event.strategy ? (
              <span className="hidden shrink-0 rounded-sm border px-1.5 text-[0.6875rem] leading-4 @3xl:inline">
                {strategyLabel(event.strategy)}
              </span>
            ) : null}
            {summary ? (
              <span className="hidden min-w-0 truncate @xl:inline">
                <Highlight text={summary} query={query} />
              </span>
            ) : null}
          </span>
          <span className="col-start-3 row-start-2 justify-self-end @3xl:col-start-auto @3xl:row-start-auto">
            <MicroBar value={durationMs} max={scale} />
          </span>
          <span className="col-start-3 row-start-1 flex items-center justify-end gap-1 @3xl:col-start-auto @3xl:row-start-auto">
            <Ms value={durationMs} className="text-foreground" />
            <ChevronRightIcon
              aria-hidden="true"
              className={cn(
                "size-3.5 shrink-0 opacity-40 transition-transform group-hover:opacity-80",
                expanded && "rotate-90 opacity-80",
              )}
            />
          </span>
        </div>
      </div>
      {expanded ? <EventDetails event={event} /> : null}
    </li>
  );
}

function BranchName({ event, query }: { event: BranchEvent; query: string }) {
  const text = <Highlight text={event.branchSlug} query={query} />;
  if (!event.branchId) return <span className="text-muted-foreground line-through">{text}</span>;
  return (
    <a
      href={`/branches/${event.branchId}`}
      onClick={(e) => e.stopPropagation()}
      className="pointer-events-auto relative rounded-sm hover:underline focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none"
    >
      {text}
    </a>
  );
}

function EventDetails({ event }: { event: BranchEvent }) {
  const durationMs = measuredMs(event);
  return (
    <dl className="grid grid-cols-[6rem_minmax(0,1fr)] gap-x-4 gap-y-1.5 border-t border-dashed border-border/60 py-3 pr-4 pl-11 text-xs @3xl:pl-[calc(4.5rem+1rem+2rem+1rem)]">
      <dt className="text-muted-foreground">When</dt>
      <dd className="tabular-nums">
        {formatDateTime(event.createdAt)}{" "}
        <span className="text-muted-foreground">
          (<TimeAgo iso={event.createdAt} />)
        </span>
      </dd>
      <dt className="text-muted-foreground">Duration</dt>
      <dd>
        {durationMs === null ? (
          <span className="text-muted-foreground">
            Not measured
          </span>
        ) : (
          <Ms value={durationMs} />
        )}
      </dd>
      {event.strategy ? (
        <>
          <dt className="text-muted-foreground">Strategy</dt>
          <dd>{strategyLabel(event.strategy)}</dd>
        </>
      ) : null}
      {event.detail ? (
        <>
          <dt className="text-muted-foreground">Detail</dt>
          <dd className="font-mono break-words whitespace-pre-wrap">{event.detail}</dd>
        </>
      ) : null}
      <dt className="text-muted-foreground">Event ID</dt>
      <dd className="flex min-w-0 items-center gap-1 font-mono text-muted-foreground">
        <span className="truncate">{event.id}</span>
        <CopyButton value={event.id} label="event ID" className="size-6" />
      </dd>
    </dl>
  );
}
