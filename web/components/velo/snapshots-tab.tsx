import { useState, type FormEvent, type ReactNode } from "react";
import { CameraIcon, GitBranchPlusIcon, HistoryIcon, Trash2Icon } from "lucide-react";
import { api, type BranchView, type Snapshot } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { describePhases, formatBytes, formatDateTime, formatMs } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog, FormError } from "./confirm-dialog";
import { useOpenDialog } from "./dialogs";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { StatusDot, statusLabel } from "./status";
import { TimeAgo } from "./time";

export function SnapshotsTab({ view }: { view: BranchView }) {
  return (
    <Section>
      <CaptureForm view={view} />
      <PanelBoundary key={view.branch.id} fallback={<SkeletonRows rows={3} />}>
        <Timeline view={view} />
      </PanelBoundary>
    </Section>
  );
}

function CaptureForm({ view }: { view: BranchView }) {
  const [name, setName] = useState("");
  const capture = api.snapshots.create.useMutation({
    onSuccess: ({ snapshot, timings }) => {
      setName("");
      toast.success(`Captured ${snapshot.name} in ${formatMs(snapshot.captureMs)}`, {
        description: describePhases(timings),
      });
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    capture.mutate({ branchId: view.branch.id, name: name.trim() || undefined });
  }

  return (
    <form onSubmit={submit} className="flex flex-col gap-3 border-b p-4">
      <Label htmlFor="snapshot-name">Capture the current state of {view.branch.slug}</Label>
      <div className="flex max-w-lg gap-2">
        <Input
          id="snapshot-name"
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="Name, for example before-migration"
          maxLength={80}
          autoComplete="off"
          className="h-8"
        />
        <Button type="submit" size="sm" variant="secondary" disabled={capture.isPending}>
          <CameraIcon />
          {capture.isPending ? "Capturing…" : "Capture snapshot"}
        </Button>
      </div>
      <FormError message={capture.error?.message} />
    </form>
  );
}

function Timeline({ view }: { view: BranchView }) {
  const { snapshots } = api.snapshots.list.useQuery({ branchId: view.branch.id });
  return (
    <ol className="p-4">
      <li className="relative flex gap-4 pb-4">
        <TimelineRail isFirst isLast={snapshots.length === 0}>
          <StatusDot status={view.branch.status} />
        </TimelineRail>
        <div className="text-sm">
          <p className="font-medium">Now</p>
          <p className="text-xs text-muted-foreground">
            {snapshots.length === 0
              ? "No snapshots yet. Capture one before a risky change, then roll back in one click."
              : `${statusLabel(view.branch.status)}, current data`}
          </p>
        </div>
      </li>
      {snapshots.map((snapshot, i) => (
        <SnapshotItem
          key={snapshot.id}
          snapshot={snapshot}
          view={view}
          isLast={i === snapshots.length - 1}
        />
      ))}
    </ol>
  );
}

function TimelineRail({
  children,
  isFirst,
  isLast,
}: {
  children: ReactNode;
  isFirst?: boolean;
  isLast: boolean;
}) {
  return (
    <span
      aria-hidden="true"
      className={cn("flex w-4 justify-center", isFirst ? "pt-1" : "pt-[1.0625rem]")}
    >
      {isFirst ? null : <span className="absolute top-0 h-5 w-px bg-foreground/15" />}
      {isLast ? null : (
        <span className={cn("absolute bottom-0 w-px bg-foreground/15", isFirst ? "top-3" : "top-5")} />
      )}
      <span className="relative flex h-fit rounded-full bg-card p-0.5">{children}</span>
    </span>
  );
}

function SnapshotItem({
  snapshot,
  view,
  isLast,
}: {
  snapshot: Snapshot;
  view: BranchView;
  isLast: boolean;
}) {
  const { branch } = view;
  const openDialog = useOpenDialog();
  const [confirming, setConfirming] = useState<"rollback" | "delete" | null>(null);
  const rollback = api.snapshots.rollback.useMutation({
    onSuccess: ({ timings }) => {
      setConfirming(null);
      toast.success(
        `Rolled ${branch.slug} back to ${snapshot.name} in ${formatMs(timings.total_ms)}`,
        { description: describePhases(timings) },
      );
    },
  });
  const remove = api.snapshots.delete.useMutation({
    onSuccess: () => {
      setConfirming(null);
      toast.success(`Deleted snapshot ${snapshot.name}`);
    },
  });

  function close(open: boolean) {
    if (!open) setConfirming(null);
  }

  return (
    <li className="relative flex gap-4 pb-3 last:pb-0">
      <TimelineRail isLast={isLast}>
        <span className="size-2 rounded-full bg-foreground/50" />
      </TimelineRail>
      <article className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-x-6 gap-y-3 rounded-md border px-4 py-3">
        <div className="min-w-0">
          <h3 className="truncate text-sm font-medium">{snapshot.name}</h3>
          <p className="mt-0.5 flex flex-wrap gap-x-3 text-xs text-muted-foreground tabular-nums">
            <span>
              {formatDateTime(snapshot.createdAt)} (<TimeAgo iso={snapshot.createdAt} />)
            </span>
            <span>
              Captured in <Ms value={snapshot.captureMs} className="text-foreground" />
            </span>
            {snapshot.logicalBytes > 0 ? <span>{formatBytes(snapshot.logicalBytes)}</span> : null}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="outline"
            size="sm"
            onClick={() =>
              openDialog({ kind: "create-branch", projectId: snapshot.projectId, snapshot })
            }
          >
            <GitBranchPlusIcon />
            Branch from snapshot
          </Button>
          <Button variant="outline" size="sm" onClick={() => setConfirming("rollback")}>
            <HistoryIcon />
            Roll back
          </Button>
          <Button
            variant="ghost"
            size="icon-sm"
            aria-label={`Delete snapshot ${snapshot.name}`}
            className="text-muted-foreground hover:text-destructive"
            onClick={() => setConfirming("delete")}
          >
            <Trash2Icon />
          </Button>
        </div>
      </article>

      <ConfirmDialog
        open={confirming === "rollback"}
        onOpenChange={close}
        title={`Roll ${branch.slug} back to ${snapshot.name}?`}
        description={
          <>
            <p>
              Velo swaps in the data as it was at {formatDateTime(snapshot.createdAt)}, all at once.
              Every change since then is discarded.
            </p>
            <p>
              The connection string stays the same. Open connections are dropped. Capture a
              snapshot first if you may want the current state back.
            </p>
          </>
        }
        confirmLabel="Roll back branch"
        pendingLabel="Rolling back…"
        destructive
        pending={rollback.isPending}
        error={rollback.error?.message}
        onConfirm={() => rollback.mutate({ branchId: branch.id, snapshotId: snapshot.id })}
      />
      <ConfirmDialog
        open={confirming === "delete"}
        onOpenChange={close}
        title={`Delete snapshot ${snapshot.name}?`}
        description={
          <p>
            You can no longer roll back to this point. Branches already made from it keep working.
          </p>
        }
        confirmLabel="Delete snapshot"
        pendingLabel="Deleting…"
        destructive
        pending={remove.isPending}
        error={remove.error?.message}
        onConfirm={() => remove.mutate({ id: snapshot.id })}
      />
    </li>
  );
}
