import { useState, type FormEvent } from "react";
import { GitBranchPlusIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { formatAge, formatDateTime, previewSlug } from "@/lib/format";
import { offsetLabel, toWallInput, zoneName } from "@/lib/timezone";
import { ConfirmDialog, FormError } from "./confirm-dialog";
import { useOpenDialog } from "./dialogs";
import { StatusDot } from "./status";
import { useNow } from "./time";
import { useTimeZone } from "./use-time-zone";
import { sourceTime, useRecovery, useRecoveryBranches, type RecoverySource } from "./use-recovery";

type Props = {
  source: RecoverySource;
  open: boolean;
  onOpenChange: (open: boolean) => void;
};

/** A free, readable name, so recovering is one keypress: `recover-1224-1431`. */
function suggestName(iso: string, zone: string, taken: Set<string>): string {
  const digits = toWallInput(Date.parse(iso) / 1000, zone).replace(/\D/g, "");
  const base = `recover-${digits.slice(4, 8)}-${digits.slice(8, 12)}`;
  let name = base;
  for (let n = 2; taken.has(name); n += 1) name = `${base}-${n}`;
  return name;
}

/** The safe path: the recovered data lands in a new branch, nothing else changes. */
export function RecoverToBranchDialog({ source, open, onOpenChange }: Props) {
  const { branches, originSlug } = useRecoveryBranches(source);
  const slugs = new Set(branches.map((b) => b.branch.slug));
  const { zone } = useTimeZone();
  const [name, setName] = useState(() => suggestName(sourceTime(source), zone, slugs));
  const { run, isPending, error } = useRecovery(source, () => onOpenChange(false));

  const slug = previewSlug(name);
  // The new branch joins the list just before this dialog closes.
  const isTaken = !isPending && slugs.has(slug);

  function submit(event: FormEvent) {
    event.preventDefault();
    run({ mode: "new_branch", newBranchName: name.trim() });
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <form onSubmit={submit} className="flex min-w-0 flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">
              {source.kind === "pitr" ? "Branch to this point in time" : "Branch from backup"}
            </DialogTitle>
            <DialogDescription>
              A new writable branch with {originSlug} as it was then. {originSlug} keeps running and
              doesn't change.
            </DialogDescription>
          </DialogHeader>
          <SourceSummary source={source} />
          <div className="flex flex-col gap-2">
            <Label htmlFor="recover-name">New branch name</Label>
            <Input
              id="recover-name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              onFocus={(event) => event.target.select()}
              maxLength={63}
              autoComplete="off"
              spellCheck={false}
              aria-invalid={isTaken}
              aria-describedby="recover-name-hint"
              autoFocus
              required
            />
            <p id="recover-name-hint" className="text-xs text-muted-foreground">
              {isTaken ? (
                <span className="text-destructive">A branch named {slug} already exists.</span>
              ) : slug === "" ? (
                "Pick a name for the recovered branch."
              ) : (
                <>
                  Connects as <span className="font-mono text-foreground">{slug}</span>
                </>
              )}
            </p>
          </div>
          <FormError message={error} />
          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={isPending || slug === "" || isTaken}>
              {isPending ? "Recovering…" : "Recover to new branch"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/** Replaces a branch's data. Says what is kept, what goes, and offers the safe path. */
export function RestoreInPlaceDialog({ source, open, onOpenChange }: Props) {
  const openDialog = useOpenDialog();
  const { branches, root, origin, originSlug } = useRecoveryBranches(source);
  // Data goes back where it came from. Only a deleted origin falls back to the root.
  const [targetId, setTargetId] = useState((origin ?? root)?.branch.id ?? "");
  const { run, isPending, error } = useRecovery(source, () => onOpenChange(false));

  const target = branches.find((b) => b.branch.id === targetId);
  const targetSlug = target?.branch.slug ?? "the branch";
  const isProtected = target?.branch.protected ?? false;
  const isForeign = target !== undefined && target.branch.id !== origin?.branch.id;
  const { zone } = useTimeZone();
  const when = formatDateTime(sourceTime(source), zone);

  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title={`Restore ${targetSlug} in place?`}
      description={
        <p>
          {targetSlug} goes back to the data from {when}. Everything written since then leaves the
          branch.
        </p>
      }
      confirmLabel={`Restore ${targetSlug}`}
      pendingLabel="Restoring…"
      destructive
      blocked={isProtected}
      pending={isPending}
      error={error}
      onConfirm={() => run({ mode: "restore_in_place", targetBranchId: targetId })}
    >
      <SourceSummary source={source} />
      <div className="flex flex-col gap-2">
        <Label htmlFor="restore-target">Branch to restore</Label>
        <Select value={targetId} onValueChange={setTargetId} disabled={isPending}>
          <SelectTrigger id="restore-target" className="w-full">
            <SelectValue placeholder="Choose a branch" />
          </SelectTrigger>
          <SelectContent position="popper">
            {branches.map(({ branch }) => (
              <SelectItem key={branch.id} value={branch.id}>
                <StatusDot status={branch.status} />
                {branch.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        {isProtected ? (
          <p role="status" className="text-xs text-warn">
            {targetSlug} is protected. Unprotect it in its menu first, or recover to a new branch.
          </p>
        ) : null}
        {isForeign ? (
          <p role="status" className="text-xs text-warn">
            This data comes from {originSlug}. It replaces everything on {targetSlug}.
          </p>
        ) : null}
      </div>
      <ol className="flex list-decimal flex-col gap-1.5 pl-4 text-sm text-muted-foreground marker:text-xs marker:tabular-nums">
        <li>
          <span className="text-foreground">Kvist snapshots {targetSlug} first</span>, as{" "}
          <span className="font-mono text-xs">pre-restore-…</span>, so you can roll this back.
        </li>
        <li>The restored copy boots next to the live one.</li>
        <li>
          The proxy switches over in one step. The connection string stays the same, and open
          connections are dropped.
        </li>
      </ol>
      <button
        type="button"
        disabled={isPending}
        onClick={() => openDialog({ kind: "recover-to-branch", source })}
        className="flex items-center gap-2 rounded-md border px-3 py-2 text-left text-sm transition-colors outline-none hover:bg-accent/60 focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:opacity-50"
      >
        <GitBranchPlusIcon className="size-4 shrink-0 text-muted-foreground" />
        Not sure yet? Recover to a new branch and check the data first.
      </button>
    </ConfirmDialog>
  );
}

/** The exact moment in the chosen time zone, and in UTC as the server gets it. */
function SourceSummary({ source }: { source: RecoverySource }) {
  const iso = sourceTime(source);
  const { zone } = useTimeZone();
  const secs = Math.floor(Date.parse(iso) / 1000);
  const age = (useNow() - new Date(iso).getTime()) / 1000;
  return (
    <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1 rounded-md border bg-muted/40 px-3 py-2.5 text-xs tabular-nums">
      {source.kind === "backup" ? (
        <>
          <dt className="text-muted-foreground">Backup</dt>
          <dd className="truncate font-mono">{source.backup.name}</dd>
        </>
      ) : null}
      {source.kind === "pitr" && source.commitId !== undefined ? (
        <>
          <dt className="text-muted-foreground">Commit</dt>
          <dd className="font-mono">#{source.commitId}</dd>
        </>
      ) : null}
      <dt className="text-muted-foreground">Data from</dt>
      <dd>
        {formatDateTime(iso, zone)}{" "}
        <span className="text-muted-foreground">({formatAge(age)})</span>
      </dd>
      <dt className="text-muted-foreground">Time zone</dt>
      <dd className="truncate">
        {zoneName(zone)}{" "}
        {zone === "UTC" ? null : (
          <span className="text-muted-foreground">({offsetLabel(secs, zone)})</span>
        )}
      </dd>
      <dt className="text-muted-foreground">Exact UTC</dt>
      <dd className="font-mono">{new Date(iso).toISOString().replace(".000Z", "Z")}</dd>
    </dl>
  );
}
