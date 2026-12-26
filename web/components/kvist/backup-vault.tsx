import { useState, type ReactNode } from "react";
import {
  ArchiveIcon,
  EllipsisIcon,
  GitBranchPlusIcon,
  HistoryIcon,
  PinIcon,
  Trash2Icon,
} from "lucide-react";
import { api, type Backup, type BackupKind, type BackupRestore } from "northstack";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import {
  formatAge,
  formatBytes,
  formatCount,
  formatDateTime,
  formatMs,
  formatSavings,
  formatSpan,
  plural,
} from "@/lib/format";
import { fromWallInput } from "@/lib/timezone";
import { cn } from "@/lib/utils";
import { ConfirmDialog } from "./confirm-dialog";
import { useOpenDialog } from "./dialogs";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { COLUMN_HEAD, Section } from "./section";
import { useNow } from "./time";
import { toastError } from "./use-branch-actions";
import { useTimeZone } from "./use-time-zone";

const PAGE_SIZE = 10;
const DAY_MS = 86_400_000;

const KIND_LABELS: Record<BackupKind, string> = {
  manual: "Manual",
  scheduled: "Scheduled",
  pitr_anchor: "Anchor",
  pre_restore: "Pre-restore",
};

export function BackupVault({ projectId }: { projectId: string }) {
  const openDialog = useOpenDialog();
  return (
    <Section
      title="Backup vault"
      description="Full compressed copies, kept for months or years. Each one can become a branch again."
      actions={
        <Button
          variant="outline"
          size="sm"
          onClick={() => openDialog({ kind: "create-backup", projectId })}
        >
          <ArchiveIcon />
          Back up now
        </Button>
      }
    >
      <PanelBoundary fallback={<SkeletonRows rows={3} />}>
        <VaultBody projectId={projectId} />
      </PanelBoundary>
    </Section>
  );
}

function VaultBody({ projectId }: { projectId: string }) {
  const { backups, restores } = api.backups.list.useQuery({ projectId });
  const status = api.backups.status.useQuery({ projectId });
  const [showAll, setShowAll] = useState(false);
  const [until, setUntil] = useState("");
  const { zone } = useTimeZone();

  const oldest = backups.at(-1);
  if (oldest === undefined) {
    return (
      <p className="px-4 py-8 text-sm text-muted-foreground">
        {status.policy.scheduleIntervalHours > 0
          ? "The vault is empty. The schedule below adds the first copy, or back up now."
          : "The vault is empty. Back up now, or pick a schedule below and Kvist does it for you."}
      </p>
    );
  }

  // The list is newest first, so the top row is the last backup from that day or earlier.
  const untilSecs = until ? fromWallInput(`${until}T23:59:59`, zone) + 1 : Infinity;
  const matching = backups.filter((b) => Date.parse(b.createdAt) / 1000 < untilSecs);
  const shown = showAll ? matching : matching.slice(0, PAGE_SIZE);
  const saved = formatSavings(status.totalCompressedBytes, status.totalLogicalBytes);

  return (
    <>
      <div className="flex min-h-12 flex-wrap items-center justify-between gap-x-6 gap-y-2 border-b px-4 py-2 text-xs text-muted-foreground tabular-nums">
        <p>
          <span className="text-foreground">{plural(status.backupCount, "backup")}</span>,{" "}
          {formatBytes(status.totalCompressedBytes)} stored
          {saved ? ` from ${formatBytes(status.totalLogicalBytes)}, ${saved}` : ""}
        </p>
        {backups.length > PAGE_SIZE || until !== "" ? (
          <div className="flex items-center gap-2">
            <Label htmlFor="vault-until" className="text-xs font-normal">
              Taken on or before
            </Label>
            <Input
              id="vault-until"
              type="date"
              value={until}
              onChange={(event) => setUntil(event.target.value)}
              className="h-8 w-36 font-mono text-xs md:text-xs"
            />
          </div>
        ) : null}
      </div>
      {matching.length === 0 ? (
        <p className="px-4 py-8 text-sm text-muted-foreground">
          No backup is that old. The oldest is from {formatDateTime(oldest.createdAt, zone)}.
        </p>
      ) : (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <VaultHead className="pl-4">Backup</VaultHead>
              <VaultHead className="hidden sm:table-cell">Taken</VaultHead>
              <VaultHead className="hidden md:table-cell">Size</VaultHead>
              <VaultHead className="hidden xl:table-cell">Kept</VaultHead>
              <VaultHead className="w-0">
                <span className="sr-only">Actions</span>
              </VaultHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {shown.map((backup) => (
              <BackupRow
                key={backup.id}
                backup={backup}
                restores={restores.filter((r) => r.backupId === backup.id)}
                retentionDays={status.policy.backupRetentionDays}
              />
            ))}
          </TableBody>
        </Table>
      )}
      {matching.length > PAGE_SIZE ? (
        <div className="border-t px-4 py-2">
          <Button variant="ghost" size="sm" onClick={() => setShowAll(!showAll)}>
            {showAll ? "Show fewer" : `Show all ${formatCount(matching.length)}`}
          </Button>
        </div>
      ) : null}
    </>
  );
}

function VaultHead({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <TableHead className={cn(COLUMN_HEAD, className)}>{children}</TableHead>
  );
}

function BackupRow({
  backup,
  restores,
  retentionDays,
}: {
  backup: Backup;
  restores: BackupRestore[];
  retentionDays: number;
}) {
  const openDialog = useOpenDialog();
  const [confirming, setConfirming] = useState<"unpin" | "delete" | null>(null);
  const now = useNow();
  const { zone } = useTimeZone();
  const ageSecs = (now - Date.parse(backup.createdAt)) / 1000;
  const age = formatAge(ageSecs);
  const isReady = backup.status === "ready";
  const isRestoring = restores.some((r) => r.status === "running");
  const source = { kind: "backup", backup } as const;

  const pin = api.backups.pin.useMutation({
    onSuccess: (next) => {
      setConfirming(null);
      toast.success(next.pinned ? `Pinned ${next.name}` : `Unpinned ${next.name}`, {
        description: next.expiresAt
          ? `Deleted after ${formatDateTime(next.expiresAt, zone)}`
          : "Kept until you delete it.",
      });
    },
  });
  const remove = api.backups.delete.useMutation({
    onSuccess: () => {
      setConfirming(null);
      toast.success(`Deleted backup ${backup.name}`);
    },
  });

  // An old backup may only still exist because it is pinned.
  const expiresOnUnpin =
    retentionDays > 0 && Date.parse(backup.createdAt) + retentionDays * DAY_MS <= Date.now();

  function togglePin() {
    if (backup.pinned && expiresOnUnpin) {
      setConfirming("unpin");
      return;
    }
    pin.mutate(
      { id: backup.id, pinned: !backup.pinned },
      { onError: toastError(`Could not update ${backup.name}`) },
    );
  }

  function close(open: boolean) {
    if (!open) setConfirming(null);
  }

  return (
    <TableRow>
      <TableCell className="w-full max-w-0 py-2.5 pl-4">
        <div className="flex min-w-0 items-center gap-2">
          <span className="truncate font-medium" title={backup.name}>
            {backup.name}
          </span>
          <Badge
            variant="outline"
            className="hidden font-normal text-muted-foreground xl:inline-flex"
          >
            {KIND_LABELS[backup.kind]}
          </Badge>
          {backup.storageBackend === "s3" ? (
            <Badge
              variant="outline"
              title={backup.s3Key ?? undefined}
              className="font-normal text-muted-foreground"
            >
              S3
            </Badge>
          ) : null}
          <StatusBadge backup={backup} />
        </div>
        <p className="mt-0.5 truncate text-xs text-muted-foreground">
          <span className="font-mono">{backup.branchSlug}</span>
          <span className="xl:hidden">, {KIND_LABELS[backup.kind].toLowerCase()}</span>
          <span className="sm:hidden">, {age}</span>
        </p>
        {latestPerBranch(restores).map((restore) => (
          <RestoreLine key={restore.id} restore={restore} />
        ))}
      </TableCell>
      <TableCell className="hidden pr-6 tabular-nums sm:table-cell">
        <time dateTime={backup.createdAt} className="block">
          {age}
        </time>
        <span className="text-xs text-muted-foreground">{formatDateTime(backup.createdAt, zone)}</span>
      </TableCell>
      <TableCell className="hidden pr-6 tabular-nums md:table-cell">
        {isReady ? <Size backup={backup} /> : <span className="text-muted-foreground">–</span>}
      </TableCell>
      <TableCell className="hidden pr-6 xl:table-cell">
        {isReady ? <Kept backup={backup} now={now} /> : <span className="text-muted-foreground">–</span>}
      </TableCell>
      <TableCell className="pr-3">
        <div className="flex items-center justify-end gap-1">
          <Button
            variant="outline"
            size="sm"
            disabled={!isReady}
            aria-label={`Branch from backup ${backup.name}`}
            onClick={() => openDialog({ kind: "recover-to-branch", source })}
          >
            <GitBranchPlusIcon />
            Branch<span className="-ml-0.5 hidden xl:inline">from backup</span>
          </Button>
          <Tooltip>
            <TooltipTrigger asChild>
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label={`Pin ${backup.name}`}
                aria-pressed={backup.pinned}
                disabled={!isReady || pin.isPending}
                className="text-muted-foreground hover:text-foreground aria-pressed:text-foreground"
                onClick={togglePin}
              >
                <PinIcon className={cn(backup.pinned && "fill-current")} />
              </Button>
            </TooltipTrigger>
            <TooltipContent>
              {backup.pinned ? "Unpin, so it can expire" : "Pin, so it never expires"}
            </TooltipContent>
          </Tooltip>
          <DropdownMenu modal={false}>
            <DropdownMenuTrigger asChild>
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label={`More actions for ${backup.name}`}
                className="text-muted-foreground hover:text-foreground"
              >
                <EllipsisIcon />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="w-52">
              <DropdownMenuItem
                disabled={!isReady}
                onSelect={() => openDialog({ kind: "restore-in-place", source })}
              >
                <HistoryIcon />
                Restore in place
              </DropdownMenuItem>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                variant="destructive"
                disabled={backup.pinned || backup.status === "running" || isRestoring}
                onSelect={() => setConfirming("delete")}
              >
                <Trash2Icon />
                {backup.pinned ? "Unpin to delete" : isRestoring ? "Can't delete while restoring" : "Delete"}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>

        <ConfirmDialog
          open={confirming === "unpin"}
          onOpenChange={close}
          title={`Unpin ${backup.name}?`}
          description={
            <p>
              This backup is {formatSpan(ageSecs)} old and
              backups are kept for {plural(retentionDays, "day")}. Without the pin, Kvist deletes it
              within about 15 minutes.
            </p>
          }
          confirmLabel="Unpin and let it expire"
          pendingLabel="Unpinning…"
          destructive
          pending={pin.isPending}
          error={pin.error?.message}
          onConfirm={() => pin.mutate({ id: backup.id, pinned: false })}
        />
        <ConfirmDialog
          open={confirming === "delete"}
          onOpenChange={close}
          title={`Delete backup ${backup.name}?`}
          description={
            <p>
              You can no longer recover {backup.branchSlug} from this copy, taken{" "}
              {formatDateTime(backup.createdAt, zone)}. Branches already made from it keep working. This
              can't be undone.
            </p>
          }
          confirmLabel="Delete backup"
          pendingLabel="Deleting…"
          destructive
          pending={remove.isPending}
          error={remove.error?.message}
          onConfirm={() => remove.mutate({ id: backup.id })}
        />
      </TableCell>
    </TableRow>
  );
}

/** Without the older restores to the same branch. The list is newest first. */
function latestPerBranch(restores: BackupRestore[]): BackupRestore[] {
  return restores.filter(
    (r, at) => restores.findIndex((other) => other.branchSlug === r.branchSlug) === at,
  );
}

/** A restore that took longer than the dialog stayed open. */
function RestoreLine({ restore }: { restore: BackupRestore }) {
  const { status, branchSlug, error } = restore;
  const text =
    status === "running"
      ? `Restoring ${branchSlug}…`
      : status === "done"
        ? `Restored ${branchSlug}`
        : `Restore of ${branchSlug} failed: ${error ?? "unknown error"}`;
  return (
    <p
      role="status"
      title={text}
      className={cn(
        "mt-0.5 truncate text-xs",
        status === "running" && "text-warn",
        status === "done" && "text-muted-foreground",
        status === "failed" && "text-destructive",
      )}
    >
      {text}
    </p>
  );
}

function StatusBadge({ backup }: { backup: Backup }) {
  if (backup.status === "ready") return null;
  if (backup.status === "running") {
    return (
      <Badge variant="outline" className="border-warn/25 bg-warn/10 font-normal text-warn">
        Running
      </Badge>
    );
  }
  return (
    <Badge
      variant="outline"
      title={backup.errorMessage ?? undefined}
      className="border-destructive/30 bg-destructive/10 font-normal text-destructive"
    >
      Failed
    </Badge>
  );
}

function Size({ backup }: { backup: Backup }) {
  const saved = formatSavings(backup.compressedBytes, backup.logicalBytes);
  return (
    <span className="block" title={`Written in ${formatMs(backup.durationMs)}`}>
      {formatBytes(backup.compressedBytes)}
      {/* A tiny database can take more space than its data, and then there is nothing to compare. */}
      {saved ? (
        <span className="block text-xs text-muted-foreground">
          from {formatBytes(backup.logicalBytes)}, {saved}
        </span>
      ) : null}
    </span>
  );
}

function Kept({ backup, now }: { backup: Backup; now: number }) {
  const { zone } = useTimeZone();
  if (backup.pinned || backup.expiresAt === null) {
    return (
      <Badge variant="secondary" className="font-normal">
        {backup.pinned ? <PinIcon className="fill-current" /> : null}
        {backup.pinned ? "Pinned" : "Forever"}
      </Badge>
    );
  }
  const left = (Date.parse(backup.expiresAt) - now) / 1000;
  return (
    <span
      title={`Deleted after ${formatDateTime(backup.expiresAt, zone)}`}
      className={cn("text-xs tabular-nums", left < 3 * 86_400 ? "text-warn" : "text-muted-foreground")}
    >
      {left > 0 ? `${formatSpan(left)} left` : "Expiring"}
    </span>
  );
}
