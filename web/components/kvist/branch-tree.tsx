import { memo, useDeferredValue, useMemo, useState, type ReactNode } from "react";
import {
  ClockIcon,
  EllipsisIcon,
  GitBranchPlusIcon,
  KeyRoundIcon,
  PlayIcon,
  RotateCcwIcon,
  SearchIcon,
  ShieldCheckIcon,
  ShieldIcon,
  ShieldOffIcon,
  SnowflakeIcon,
  SquareIcon,
  Trash2Icon,
  ZapIcon,
} from "lucide-react";
import { call, type BranchListItem, type BranchStatus } from "northstack";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { formatCount, formatDateTime, formatDuration, plural, strategyLabel } from "@/lib/format";
import { flattenTree, withAncestors, type TreeNode } from "@/lib/tree";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { useOpenDialog } from "./dialogs";
import { MicroBar, Ms } from "./latency";
import { matches } from "./search-list";
import { COLUMN_HEAD } from "./section";
import { Segmented } from "./segmented";
import { StatusDot, StatusText, statusLabel } from "./status";
import { TimeAgo, useNow } from "./time";
import { useBranchList } from "./use-active-project";
import { PROTECTED_HINT, useBranchActions } from "./use-branch-actions";
import { useRowWindow } from "./use-row-window";

type StatusFilter = "all" | BranchStatus;

// Trouble first, then by how awake a branch is.
const FILTER_ORDER: BranchStatus[] = ["error", "creating", "running", "frozen", "stopped"];

/** The project's branches as a tree, with a way to narrow it down. */
export function BranchTree({ branches }: { branches: BranchListItem[] }) {
  // Asked here and handed down: a row that asks would refetch the list as it scrolls into view.
  const { hasPasswords } = useBranchList();
  const [query, setQuery] = useState("");
  const [status, setStatus] = useState<StatusFilter>("all");

  // The text box answers at once. A long list follows when there is time to draw it.
  const text = useDeferredValue(query.trim());
  const isFiltered = text !== "" || status !== "all";

  const counts = useMemo(() => {
    const counts = new Map<BranchStatus, number>();
    for (const { branch } of branches) {
      counts.set(branch.status, (counts.get(branch.status) ?? 0) + 1);
    }
    return counts;
  }, [branches]);
  const { rows, matchIds } = useMemo(() => {
    const { branches: shown, matchIds } = withAncestors(
      branches,
      ({ branch }) =>
        (status === "all" || branch.status === status) && matches(text, branch.name, branch.slug),
    );
    return { rows: flattenTree(shown), matchIds };
  }, [branches, text, status]);

  if (branches.length <= 1) return <BranchTable rows={rows} hasPasswords={hasPasswords} />;

  const options = [
    { value: "all" as StatusFilter, label: `All ${formatCount(branches.length)}` },
    // The chosen state stays listed after its last branch leaves it.
    ...FILTER_ORDER.filter((s) => counts.has(s) || s === status).map((s) => ({
      value: s as StatusFilter,
      label: `${statusLabel(s)} ${formatCount(counts.get(s) ?? 0)}`,
    })),
  ];

  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-2 border-b p-2">
        <Segmented
          aria-label="Filter by state"
          value={status}
          options={options}
          onChange={setStatus}
        />
        <div className="relative w-full sm:w-56">
          <SearchIcon
            aria-hidden="true"
            className="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground"
          />
          <Input
            type="search"
            aria-label="Filter branches by name"
            placeholder="Filter by name"
            autoComplete="off"
            spellCheck={false}
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            className="h-8 pl-8"
          />
        </div>
      </div>
      <p role="status" className="sr-only">
        {isFiltered ? `${plural(matchIds.size, "branch", "branches")} shown` : ""}
      </p>
      {matchIds.size === 0 ? (
        <div className="flex flex-col items-center gap-3 px-4 py-12 text-center">
          <p className="text-sm text-muted-foreground">No branches match this filter.</p>
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              setQuery("");
              setStatus("all");
            }}
          >
            Clear filter
          </Button>
        </div>
      ) : (
        <BranchTable
          rows={rows}
          matchIds={isFiltered ? matchIds : undefined}
          hasPasswords={hasPasswords}
        />
      )}
    </>
  );
}

const BranchTable = memo(function BranchTable({
  rows,
  matchIds,
  hasPasswords,
}: {
  rows: TreeNode[];
  matchIds?: Set<string>;
  hasPasswords: boolean;
}) {
  const [focusedId, setFocusedId] = useState<string>();
  const focused = rows.findIndex((node) => node.view.branch.id === focusedId);
  const { ref, pieces, rowHeight, isPartial } = useRowWindow<HTMLTableSectionElement>({
    count: rows.length,
    estimate: 57,
    // Its neighbours too, so Tab goes on from a row that was scrolled away.
    keep: focused === -1 ? [] : [focused - 1, focused, focused + 1],
  });
  // Columns fit what is drawn. Without a floor they would shift while you scroll.
  const atLeast = (width: string) => isPartial && width;
  return (
    <Table aria-rowcount={isPartial ? rows.length + 1 : undefined}>
      <TableHeader>
        <TableRow className="hover:bg-transparent" aria-rowindex={isPartial ? 1 : undefined}>
          <TableHead className={cn(COLUMN_HEAD, "pl-5")}>Branch</TableHead>
          <TableHead className={cn(COLUMN_HEAD, "hidden px-4 sm:table-cell", atLeast("min-w-22"))}>
            State
          </TableHead>
          <TableHead className={cn(COLUMN_HEAD, "hidden px-4 md:table-cell", atLeast("min-w-30"))}>
            Created
          </TableHead>
          <TableHead className={cn(COLUMN_HEAD, "hidden px-4 lg:table-cell", atLeast("min-w-24"))}>
            Last wake
          </TableHead>
          <TableHead className={cn(COLUMN_HEAD, "hidden px-4 text-right lg:table-cell")}>
            Connections
          </TableHead>
          <TableHead className={cn(COLUMN_HEAD, "hidden px-4 text-right xl:table-cell")}>
            Snapshots
          </TableHead>
          <TableHead className={cn(COLUMN_HEAD, "w-0")}>
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody ref={ref}>
        {pieces.map((piece): ReactNode => {
          if ("rows" in piece) {
            return (
              <tr
                key={`gap-${piece.before}`}
                aria-hidden="true"
                style={{ height: piece.rows * rowHeight }}
              >
                <td className="p-0" />
              </tr>
            );
          }
          const node = rows[piece.row];
          if (!node) return null;
          const { id } = node.view.branch;
          return (
            <BranchRow
              key={id}
              node={node}
              isContext={matchIds !== undefined && !matchIds.has(id)}
              hasPassword={hasPasswords}
              rowIndex={isPartial ? piece.row + 2 : undefined}
              onFocus={setFocusedId}
            />
          );
        })}
      </TableBody>
    </Table>
  );
});

/** `isContext` marks an ancestor that is only here to place a match in the tree. */
const BranchRow = memo(function BranchRow({
  node,
  isContext,
  hasPassword,
  rowIndex,
  onFocus,
}: {
  node: TreeNode;
  isContext: boolean;
  hasPassword: boolean;
  /** Its place in the whole table, for screen readers, when only a part is drawn. */
  rowIndex: number | undefined;
  onFocus: (id: string) => void;
}) {
  const { view } = node;
  const { branch } = view;
  const openDialog = useOpenDialog();
  return (
    <TableRow
      aria-rowindex={rowIndex}
      // Also fires for the row's menu, which is drawn elsewhere on the page.
      onFocus={() => onFocus(branch.id)}
      className={cn(
        "relative border-0 [&>td]:border-t first:[&>td]:border-t-0",
        isContext && "[&>td>*]:opacity-50 hover:[&>td>*]:opacity-100 focus-within:[&>td>*]:opacity-100",
      )}
    >
      {/* Takes the spare width and truncates, so the actions never scroll out of view. */}
      <TableCell className="w-full max-w-0 py-0 pr-2 pl-3">
        <div className="flex h-14 items-stretch">
          <TreeGuides node={node} />
          <div className="flex min-w-0 flex-1 flex-col justify-center gap-0.5 pl-1">
            <div className="flex min-w-0 items-center gap-2">
              <a
                href={`/branches/${branch.id}`}
                title={branch.name}
                className="min-w-0 truncate rounded-sm font-medium outline-none after:absolute after:inset-0 focus-visible:after:ring-2 focus-visible:after:ring-ring focus-visible:after:ring-inset"
              >
                {branch.name}
              </a>
              {branch.protected ? <ProtectedBadge /> : null}
              {view.warmStandbyReady ? <StandbyBolt slug={branch.slug} /> : null}
              {branch.expiresAt ? <ExpiryPill iso={branch.expiresAt} /> : null}
            </div>
            <span className="truncate text-xs text-muted-foreground">
              <span className="sm:hidden">
                <StatusText status={branch.status} /> ·{" "}
              </span>
              {/* The slug is what you connect to. Repeat it only when it differs. */}
              {branch.slug !== branch.name ? (
                <span className="font-mono">{branch.slug} · </span>
              ) : null}
              {branch.isRoot
                ? "Root branch"
                : view.parentSlug
                  ? `from ${view.parentSlug}`
                  : "parent deleted"}
            </span>
          </div>
        </div>
      </TableCell>
      <TableCell className="hidden px-4 py-0 sm:table-cell">
        <StatusText status={branch.status} />
      </TableCell>
      <TableCell className="hidden px-4 py-0 md:table-cell">
        <div className="flex flex-col gap-0.5" title={strategyLabel(branch.cloneStrategy)}>
          <TimeAgo iso={branch.createdAt} className="tabular-nums" />
          {branch.lastCreateMs === null ? null : (
            <span className="text-xs text-muted-foreground">
              in <Ms value={branch.lastCreateMs} />
            </span>
          )}
        </div>
      </TableCell>
      <TableCell className="hidden px-4 py-0 lg:table-cell">
        <div className="flex flex-col gap-1.5">
          <Ms value={branch.lastWakeMs} className="text-xs" />
          <MicroBar value={branch.lastWakeMs} />
        </div>
      </TableCell>
      <TableCell className="hidden px-4 py-0 text-right tabular-nums lg:table-cell">
        <Quiet value={view.activeConnections} />
      </TableCell>
      <TableCell className="hidden px-4 py-0 text-right tabular-nums xl:table-cell">
        <Quiet value={view.snapshotCount} />
      </TableCell>
      <TableCell className="py-0 pr-3">
        <div className="relative z-10 flex items-center justify-end gap-0.5">
          <Tooltip>
            <TooltipTrigger asChild>
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label={`Branch from ${branch.name}`}
                className="hidden text-muted-foreground hover:text-foreground md:inline-flex"
                onClick={() =>
                  openDialog({
                    kind: "create-branch",
                    projectId: branch.projectId,
                    parentId: branch.id,
                  })
                }
              >
                <GitBranchPlusIcon />
              </Button>
            </TooltipTrigger>
            <TooltipContent>Branch from here</TooltipContent>
          </Tooltip>
          <CopyButton
            value={(signal) => loadConnectionUri(branch.id, signal)}
            label="connection URI"
            owner={branch.name}
            className="hidden sm:inline-flex"
          />
          <BranchMenu view={view} hasPassword={hasPassword} />
        </div>
      </TableCell>
    </TableRow>
  );
});

/** The list leaves connection strings out, since they hold passwords. */
async function loadConnectionUri(id: string, signal: AbortSignal): Promise<string> {
  return (await call("branches.get", { id }, { signal })).connection.uri;
}

function Quiet({ value }: { value: number }) {
  return <span className={cn(value === 0 && "text-muted-foreground")}>{formatCount(value)}</span>;
}

// The line into a branch takes the branch's own state, so a glance down the
// tree shows what is awake.
const GUIDE: Record<BranchStatus, string> = {
  creating: "border-warn/60",
  running: "border-live/60",
  frozen: "border-frozen/60",
  stopped: "border-dashed border-idle/60",
  error: "border-destructive/60",
};

function TreeGuides({ node }: { node: TreeNode }) {
  const { status } = node.view.branch;
  return (
    <div aria-hidden="true" className="flex shrink-0">
      {node.rails.map((continues, level) => (
        <span key={level} className="relative w-6">
          {continues ? <span className="absolute inset-y-0 left-1/2 w-px bg-foreground/15" /> : null}
        </span>
      ))}
      {node.depth > 0 ? (
        <span className="relative w-6">
          {node.isLast ? null : (
            <span className="absolute inset-y-0 left-1/2 w-px bg-foreground/15" />
          )}
          <span
            className={cn(
              "absolute top-0 right-0 bottom-1/2 left-1/2 rounded-bl-md border-b border-l",
              GUIDE[status],
            )}
          />
        </span>
      ) : null}
      <span className="relative flex w-6 items-center justify-center">
        {node.hasChildren ? (
          <span className="absolute top-1/2 bottom-0 left-1/2 w-px bg-foreground/15" />
        ) : null}
        <span className="z-[1] flex rounded-full bg-card p-0.5">
          <StatusDot status={status} />
        </span>
      </span>
    </div>
  );
}

export function StandbyBolt({ slug }: { slug: string }) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span className="relative z-10 inline-flex shrink-0 rounded-sm outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50" tabIndex={0} aria-label="Warm standby ready">
          <ZapIcon className="size-3.5 fill-live/25 text-live" />
        </span>
      </TooltipTrigger>
      <TooltipContent>
        Warm standby ready. The next branch from {slug} takes ~22 ms.
      </TooltipContent>
    </Tooltip>
  );
}

/** A shield, with the word next to it where there is room. */
export function ProtectedBadge({ label }: { label?: string }) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span
          tabIndex={0}
          aria-label="Protected"
          className={cn(
            "relative z-10 inline-flex shrink-0 items-center gap-1 rounded-full text-foreground outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50",
            label && "h-6 border bg-muted/50 px-2 text-xs font-medium",
          )}
        >
          <ShieldCheckIcon aria-hidden="true" className="size-3.5" />
          {label}
        </span>
      </TooltipTrigger>
      <TooltipContent>Protected. It can't be deleted or reset.</TooltipContent>
    </Tooltip>
  );
}

export function ExpiryPill({ iso }: { iso: string }) {
  const secs = (new Date(iso).getTime() - useNow()) / 1000;
  return (
    <span
      title={`Deleted ${formatDateTime(iso)}`}
      className={cn(
        "inline-flex h-5 shrink-0 items-center gap-1 rounded-full border px-1.5 text-xs whitespace-nowrap tabular-nums",
        secs < 3600 ? "border-warn/30 text-warn" : "text-muted-foreground",
      )}
    >
      <ClockIcon aria-hidden="true" className="size-3" />
      {secs > 0 ? `${formatDuration(secs)} left` : "Expiring"}
    </span>
  );
}

/** `inHeader` leaves out what the branch page already has as buttons. */
export function BranchMenu({
  view,
  hasPassword,
  inHeader,
}: {
  view: BranchListItem;
  hasPassword: boolean;
  inHeader?: boolean;
}) {
  const { branch } = view;
  const openDialog = useOpenDialog();
  const actions = useBranchActions(view);
  const isRunning = branch.status === "running";
  const isAsleep = branch.status === "frozen" || branch.status === "stopped";

  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <Button
          variant={inHeader ? "outline" : "ghost"}
          size="icon-sm"
          aria-label={`${inHeader ? "More actions" : "Actions"} for ${branch.name}`}
          className={inHeader ? undefined : "text-muted-foreground hover:text-foreground"}
        >
          <EllipsisIcon />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-48">
        {inHeader ? null : (
          <DropdownMenuItem
            onSelect={() =>
              openDialog({
                kind: "create-branch",
                projectId: branch.projectId,
                parentId: branch.id,
              })
            }
          >
            <GitBranchPlusIcon />
            Branch from here
          </DropdownMenuItem>
        )}
        {isAsleep && !inHeader ? (
          <DropdownMenuItem disabled={actions.isPending} onSelect={actions.wake}>
            <PlayIcon />
            Wake
          </DropdownMenuItem>
        ) : null}
        {isRunning && !branch.isRoot ? (
          <DropdownMenuItem disabled={actions.isPending} onSelect={actions.freeze}>
            <SnowflakeIcon />
            Freeze
          </DropdownMenuItem>
        ) : null}
        {!branch.isRoot && branch.status !== "stopped" ? (
          <DropdownMenuItem disabled={actions.isPending} onSelect={actions.stop}>
            <SquareIcon />
            Stop
          </DropdownMenuItem>
        ) : null}
        <DropdownMenuItem disabled={actions.isPending} onSelect={actions.toggleProtected}>
          {branch.protected ? <ShieldOffIcon /> : <ShieldIcon />}
          {branch.protected ? "Unprotect" : "Protect"}
        </DropdownMenuItem>
        {hasPassword ? (
          <DropdownMenuItem onSelect={() => openDialog({ kind: "rotate-password", view })}>
            <KeyRoundIcon />
            Rotate password
          </DropdownMenuItem>
        ) : null}
        {branch.isRoot ? null : (
          <>
            <DropdownMenuSeparator />
            {branch.protected ? (
              <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">
                {PROTECTED_HINT}
              </DropdownMenuLabel>
            ) : null}
            {view.parentSlug ? (
              <DropdownMenuItem
                disabled={branch.protected}
                onSelect={() => openDialog({ kind: "reset-branch", view })}
              >
                <RotateCcwIcon />
                Reset from {view.parentSlug}
              </DropdownMenuItem>
            ) : null}
            <DropdownMenuItem
              variant="destructive"
              disabled={branch.protected}
              onSelect={() => openDialog({ kind: "delete-branch", view })}
            >
              <Trash2Icon />
              Delete
            </DropdownMenuItem>
          </>
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
