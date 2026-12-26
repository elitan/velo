import type { ReactNode } from "react";
import {
  ActivityIcon,
  ArchiveIcon,
  CameraIcon,
  ChevronRightIcon,
  DatabaseIcon,
  FolderIcon,
  GaugeIcon,
  GitBranchIcon,
  KeyRoundIcon,
  ScrollTextIcon,
  ServerIcon,
  TerminalIcon,
  UsersIcon,
  type LucideIcon,
} from "lucide-react";
import { api, type AuditLogView } from "northstack";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectLabel,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { formatDateTime, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { Pager } from "./pager";
import { PanelBoundary } from "./panel-boundary";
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
import { PAGE_SIZE, useUrlFilters, useUrlSearch } from "./use-url-filters";

/** Actions are named `group.verb`. */
const GROUPS: Record<string, { label: string; icon: LucideIcon }> = {
  api_keys: { label: "API keys", icon: KeyRoundIcon },
  backups: { label: "Backups", icon: ArchiveIcon },
  branches: { label: "Branches", icon: GitBranchIcon },
  databases: { label: "Databases", icon: DatabaseIcon },
  explorer: { label: "SQL editor", icon: TerminalIcon },
  projects: { label: "Projects", icon: FolderIcon },
  query_stats: { label: "Query statistics", icon: GaugeIcon },
  roles: { label: "Roles", icon: UsersIcon },
  sessions: { label: "Sessions", icon: ActivityIcon },
  snapshots: { label: "Snapshots", icon: CameraIcon },
  system: { label: "System", icon: ServerIcon },
};

const LABELS: Record<string, string> = {
  "explorer.sql_protected": "Wrote to a protected branch",
  "sessions.cancel_query": "Canceled a query",
  "sessions.terminate": "Ended a session",
  "query_stats.reset": "Reset query statistics",
};

function groupOf(action: string): string {
  return action.split(".", 1)[0] ?? action;
}

function groupLabel(group: string): string {
  return GROUPS[group]?.label ?? words(group);
}

function words(name: string): string {
  const text = name.replaceAll("_", " ");
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function actionLabel(action: string): string {
  const verb = action.slice(groupOf(action).length + 1);
  return LABELS[action] ?? (verb ? `${groupLabel(groupOf(action))}: ${words(verb).toLowerCase()}` : words(action));
}

const isDestructive = (action: string) => /\.(delete|revoke|terminate)/.test(action);

const ANY = "any";
const HINTS: ReadonlyArray<[string, string]> = [
  ["↑↓", "move"],
  ["↵", "details"],
  ["/", "search"],
];

/** Who did what, newest first. Without a project, the whole server. */
export function AuditLog({ projectId, toolbar }: { projectId?: string; toolbar?: ReactNode }) {
  const { params, set } = useUrlFilters();
  const { text, setText, query, settling } = useUrlSearch();
  const action = params.get("action") ?? undefined;

  return (
    <StreamPanel
      toolbar={
        <>
          {toolbar}
          <PanelBoundary fallback={<ActionSelect actions={[]} value={action} />}>
            <ActionFilter projectId={projectId} value={action} />
          </PanelBoundary>
          <StreamSearch
            value={text}
            onChange={setText}
            label="Search person, target or detail"
            className="sm:ml-auto sm:max-w-72"
          />
        </>
      }
    >
      <StreamProgress active={settling} />
      <PanelBoundary fallback={<StreamSkeleton />}>
        <AuditRows
          projectId={projectId}
          action={action}
          query={query}
          onClearFilters={() => {
            setText("");
            set({ action: undefined, q: undefined });
          }}
        />
      </PanelBoundary>
    </StreamPanel>
  );
}

function ActionFilter({ projectId, value }: { projectId?: string; value?: string }) {
  const { actions } = api.system.auditActions.useQuery({ projectId });
  return <ActionSelect actions={actions} value={value} />;
}

function ActionSelect({ actions, value }: { actions: string[]; value?: string }) {
  const { set } = useUrlFilters();
  const groups = groupRuns(actions, groupOf);
  const known = value === undefined || actions.includes(value) || groups.some((g) => `${g.key}.` === value);
  return (
    <Select
      value={value ?? ANY}
      onValueChange={(next) => set({ action: next === ANY ? undefined : next })}
    >
      <SelectTrigger size="sm" aria-label="Action" className="min-w-36 text-xs">
        <SelectValue />
      </SelectTrigger>
      <SelectContent position="popper">
        <SelectItem value={ANY}>All actions</SelectItem>
        {/* From a link, for something that isn't in this log. */}
        {known ? null : <SelectItem value={value}>{value}</SelectItem>}
        {groups.map(({ key, rows }) => (
          <SelectGroup key={key}>
            <SelectLabel>{groupLabel(key)}</SelectLabel>
            {rows.length > 1 ? (
              <SelectItem value={`${key}.`}>All {groupLabel(key).toLowerCase()}</SelectItem>
            ) : null}
            {rows.map((action) => (
              <SelectItem key={action} value={action}>
                {actionLabel(action)}
              </SelectItem>
            ))}
          </SelectGroup>
        ))}
      </SelectContent>
    </Select>
  );
}

function AuditRows({
  projectId,
  action,
  query,
  onClearFilters,
}: {
  projectId?: string;
  action?: string;
  query: string;
  onClearFilters: () => void;
}) {
  const { offset } = useUrlFilters();
  const { logs, total } = api.system.auditLogs.useQuery({
    projectId,
    action,
    search: query || undefined,
    limit: PAGE_SIZE,
    offset,
  });
  const { open, toggle } = useToggleSet();
  const isFiltered = action !== undefined || query !== "";

  if (total === 0 && !isFiltered) {
    return (
      <StreamEmpty>
        <ScrollTextIcon aria-hidden="true" className="size-5 opacity-60" />
        <p>
          {projectId
            ? "Nobody has changed anything in this project yet."
            : "Nobody has changed anything yet."}
        </p>
      </StreamEmpty>
    );
  }

  const days = groupRuns(logs, (log) => dayLabel(new Date(log.createdAt)));
  return (
    <>
      {logs.length === 0 ? (
        <StreamEmpty>
          <p>{total === 0 ? "No entry matches." : "There is nothing on this page."}</p>
          <Button type="button" variant="outline" size="sm" onClick={onClearFilters}>
            {isFiltered ? "Clear filters" : "Show the newest"}
          </Button>
        </StreamEmpty>
      ) : (
        <StreamBody key={offset} label="Audit log, newest first" className="@container">
          {days.map((day) => (
            <Day key={day.key} label={day.key} count={plural(day.rows.length, "entry", "entries")}>
              {day.rows.map((log) => (
                <AuditRow
                  key={log.id}
                  log={log}
                  showProject={projectId === undefined}
                  query={query}
                  expanded={open.has(log.id)}
                  onToggle={() => toggle(log.id)}
                />
              ))}
            </Day>
          ))}
        </StreamBody>
      )}
      <StreamFooter>
        <Pager shown={logs.length} total={total} noun="action" />
        <KeyHints hints={HINTS} />
      </StreamFooter>
    </>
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

function AuditRow({
  log,
  showProject,
  query,
  expanded,
  onToggle,
}: {
  log: AuditLogView;
  showProject: boolean;
  query: string;
  expanded: boolean;
  onToggle: () => void;
}) {
  const Icon = GROUPS[groupOf(log.action)]?.icon ?? ScrollTextIcon;
  const label = actionLabel(log.action);
  const time = clockTime(new Date(log.createdAt));
  const project = showProject ? log.projectName : null;

  return (
    <li className={cn("border-b border-border/60 last:border-b-0", expanded && "bg-muted/40")}>
      <div className="group relative">
        <button
          type="button"
          {...streamRow}
          aria-expanded={expanded}
          aria-label={`${label}, ${log.target}, by ${log.actor}, ${formatDateTime(log.createdAt)}`}
          onClick={onToggle}
          className="absolute inset-0 outline-none group-hover:bg-muted/50 focus-visible:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:ring-inset"
        />
        <div className="pointer-events-none relative grid grid-cols-[1rem_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-0.5 px-4 py-2 text-xs text-muted-foreground @3xl:grid-cols-[4.5rem_1rem_14rem_minmax(0,1fr)_minmax(0,14rem)_1rem] @3xl:gap-x-4">
          <time
            dateTime={log.createdAt}
            title={formatDateTime(log.createdAt)}
            className="hidden font-mono tabular-nums @3xl:block"
          >
            {time}
          </time>
          <Icon
            aria-hidden="true"
            className={cn(
              "row-span-2 size-3.5 @3xl:row-span-1",
              isDestructive(log.action) && "text-destructive",
            )}
          />
          <span className="truncate text-sm font-medium text-foreground @3xl:text-xs @3xl:font-normal">
            {label}
          </span>
          <span className="col-start-2 row-start-2 flex min-w-0 items-baseline gap-2 @3xl:col-start-auto @3xl:row-start-auto">
            <span className="shrink-0 font-mono tabular-nums @3xl:hidden">{time}</span>
            <span className="truncate text-foreground">
              {project && project !== log.target ? (
                <span className="text-muted-foreground">{project} / </span>
              ) : null}
              <Highlight text={log.target} query={query} />
            </span>
            {log.detail ? (
              <span className="hidden min-w-0 flex-1 truncate @xl:inline">
                <Highlight text={log.detail} query={query} />
              </span>
            ) : null}
          </span>
          <span className="col-start-2 row-start-3 truncate @3xl:col-start-auto @3xl:row-start-auto @3xl:text-right">
            <Highlight text={log.actor} query={query} />
          </span>
          <ChevronRightIcon
            aria-hidden="true"
            className={cn(
              "col-start-3 row-start-1 size-3.5 opacity-40 transition-transform group-hover:opacity-80 @3xl:col-start-auto @3xl:row-start-auto",
              expanded && "rotate-90 opacity-80",
            )}
          />
        </div>
      </div>
      {expanded ? <AuditDetails log={log} /> : null}
    </li>
  );
}

function AuditDetails({ log }: { log: AuditLogView }) {
  return (
    <dl className="grid grid-cols-[6rem_minmax(0,1fr)] gap-x-4 gap-y-1.5 border-t border-dashed border-border/60 py-3 pr-4 pl-11 text-xs @3xl:pl-[calc(4.5rem+1rem+3rem)] [&>dt]:text-muted-foreground">
      <dt>When</dt>
      <dd className="tabular-nums">
        {formatDateTime(log.createdAt)}{" "}
        <span className="text-muted-foreground">
          (<TimeAgo iso={log.createdAt} />)
        </span>
      </dd>
      <dt>By</dt>
      <dd className="break-words">{log.actor}</dd>
      <dt>Action</dt>
      <dd className="font-mono">{log.action}</dd>
      <dt>Target</dt>
      <dd className="break-words">{log.target}</dd>
      {log.projectId ? (
        <>
          <dt>Project</dt>
          <dd>{log.projectName ?? <Gone id={log.projectId} />}</dd>
        </>
      ) : null}
      {log.branchId ? (
        <>
          <dt>Branch</dt>
          <dd>
            {log.branchSlug ? (
              <a href={`/branches/${log.branchId}`} className="underline-offset-2 hover:underline">
                {log.branchSlug}
              </a>
            ) : (
              <Gone id={log.branchId} />
            )}
          </dd>
        </>
      ) : null}
      {log.detail ? (
        <>
          <dt>Detail</dt>
          <dd className="font-mono break-words whitespace-pre-wrap">{log.detail}</dd>
        </>
      ) : null}
      <dt>Entry ID</dt>
      <dd className="flex min-w-0 items-center gap-1 font-mono text-muted-foreground">
        <span className="truncate">{log.id}</span>
        <CopyButton value={log.id} label="entry ID" className="size-6" />
      </dd>
    </dl>
  );
}

function Gone({ id }: { id: string }) {
  return (
    <span className="text-muted-foreground">
      Deleted <span className="font-mono">({id})</span>
    </span>
  );
}
