import {
  ClockIcon,
  EllipsisIcon,
  GitBranchPlusIcon,
  PlayIcon,
  RotateCcwIcon,
  ShieldCheckIcon,
  ShieldIcon,
  ShieldOffIcon,
  SnowflakeIcon,
  SquareIcon,
  Trash2Icon,
  ZapIcon,
} from "lucide-react";
import type { BranchStatus, BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { formatCount, formatDateTime, formatDuration, strategyLabel } from "@/lib/format";
import { flattenTree, type TreeNode } from "@/lib/tree";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { useOpenDialog } from "./dialogs";
import { MicroBar, Ms } from "./latency";
import { StatusDot, StatusPill, statusLabel } from "./status";
import { useNow } from "./time";
import { PROTECTED_HINT, useBranchActions } from "./use-branch-actions";

export function BranchTree({ branches }: { branches: BranchView[] }) {
  const rows = flattenTree(branches);
  return (
    <Table>
      <TableHeader>
        <TableRow className="text-xs hover:bg-transparent">
          <TableHead className="pl-5 text-xs font-normal text-muted-foreground">Branch</TableHead>
          <TableHead className="hidden text-xs font-normal text-muted-foreground sm:table-cell">
            State
          </TableHead>
          <TableHead className="hidden text-xs font-normal text-muted-foreground md:table-cell">
            Create
          </TableHead>
          <TableHead className="hidden text-xs font-normal text-muted-foreground md:table-cell">
            Last wake
          </TableHead>
          <TableHead className="hidden text-right text-xs font-normal text-muted-foreground lg:table-cell">
            Conns
          </TableHead>
          <TableHead className="hidden text-right text-xs font-normal text-muted-foreground lg:table-cell">
            Snapshots
          </TableHead>
          <TableHead className="w-0">
            <span className="sr-only">Actions</span>
          </TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {rows.map((node) => (
          <BranchRow key={node.view.branch.id} node={node} />
        ))}
      </TableBody>
    </Table>
  );
}

function BranchRow({ node }: { node: TreeNode }) {
  const { view } = node;
  const { branch } = view;
  return (
    <TableRow className="relative border-0 [&>td]:border-t first:[&>td]:border-t-0">
      <TableCell className="py-0 pr-4 pl-3">
        <div className="flex h-14 items-stretch">
          <TreeGuides node={node} />
          <div className="flex min-w-0 flex-col justify-center gap-0.5 pl-1">
            <div className="flex items-center gap-2">
              <a
                href={`/branches/${branch.id}`}
                className="rounded-sm font-medium outline-none after:absolute after:inset-0 focus-visible:ring-[3px] focus-visible:ring-ring/50"
              >
                {branch.name}
              </a>
              {branch.protected ? <ProtectedBadge /> : null}
              {view.warmStandbyReady ? <StandbyBolt slug={branch.slug} /> : null}
              {branch.expiresAt ? <ExpiryPill iso={branch.expiresAt} /> : null}
            </div>
            <span className="text-xs whitespace-nowrap text-muted-foreground">
              <span className="sm:hidden">{statusLabel(branch.status)}, </span>
              {branch.isRoot ? (
                "root"
              ) : (
                <>
                  <span className="hidden font-mono sm:inline">{branch.slug} </span>
                  {view.parentSlug ? `from ${view.parentSlug}` : "parent deleted"}
                </>
              )}
            </span>
          </div>
        </div>
      </TableCell>
      <TableCell className="hidden py-0 sm:table-cell">
        <StatusPill status={branch.status} />
      </TableCell>
      <TableCell className="hidden py-0 md:table-cell">
        <Latency value={branch.lastCreateMs} title={strategyLabel(branch.cloneStrategy)} />
      </TableCell>
      <TableCell className="hidden py-0 md:table-cell">
        <Latency value={branch.lastWakeMs} />
      </TableCell>
      <TableCell className="hidden py-0 text-right font-mono text-xs tabular-nums lg:table-cell">
        <Quiet value={view.activeConnections} />
      </TableCell>
      <TableCell className="hidden py-0 text-right font-mono text-xs tabular-nums lg:table-cell">
        <Quiet value={view.snapshotCount} />
      </TableCell>
      <TableCell className="py-0 pr-3">
        <div className="relative z-10 flex items-center justify-end gap-0.5">
          <CopyButton value={view.connection.uri} label="connection URI" />
          <BranchMenu view={view} />
        </div>
      </TableCell>
    </TableRow>
  );
}

function Quiet({ value }: { value: number }) {
  return <span className={cn(value === 0 && "text-muted-foreground")}>{formatCount(value)}</span>;
}

function Latency({ value, title }: { value: number | null; title?: string }) {
  return (
    <div className="flex flex-col gap-1.5" title={title}>
      <Ms value={value} className="text-xs" />
      <MicroBar value={value} />
    </div>
  );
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
    <div aria-hidden="true" className="flex">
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
        <span className="relative z-10 inline-flex" tabIndex={0} aria-label="Warm standby ready">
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
            "relative z-10 inline-flex items-center gap-1 rounded-full text-foreground outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50",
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
        "inline-flex h-5 items-center gap-1 rounded-full border px-1.5 text-xs whitespace-nowrap tabular-nums",
        secs < 3600 ? "border-warn/30 text-warn" : "text-muted-foreground",
      )}
    >
      <ClockIcon aria-hidden="true" className="size-3" />
      {secs > 0 ? `${formatDuration(secs)} left` : "Expiring"}
    </span>
  );
}

function BranchMenu({ view }: { view: BranchView }) {
  const { branch } = view;
  const openDialog = useOpenDialog();
  const actions = useBranchActions(view);
  const isRunning = branch.status === "running";
  const isAsleep = branch.status === "frozen" || branch.status === "stopped";

  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <Button
          variant="ghost"
          size="icon-sm"
          aria-label={`Actions for ${branch.name}`}
          className="text-muted-foreground hover:text-foreground"
        >
          <EllipsisIcon />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-48">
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
        {isAsleep ? (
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
