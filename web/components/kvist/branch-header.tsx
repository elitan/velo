import { CameraIcon, ClockIcon, GitBranchPlusIcon, PlayIcon } from "lucide-react";
import type { BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import { formatDateTime, formatDuration } from "@/lib/format";
import { cn } from "@/lib/utils";
import { BranchMenu, ProtectedBadge, StandbyBolt } from "./branch-tree";
import { CopyButton } from "./copy-button";
import { useOpenDialog } from "./dialogs";
import { StatusPill } from "./status";
import { useNow } from "./time";
import { useBranchActions } from "./use-branch-actions";

export function BranchHeader({ view }: { view: BranchView }) {
  const { branch } = view;
  return (
    <header>
      <div className="flex flex-wrap items-start justify-between gap-x-6 gap-y-4">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
            <h1 className="text-xl font-semibold tracking-tight break-all">{branch.name}</h1>
            <StatusPill status={branch.status} />
            {branch.protected ? <ProtectedBadge label="Protected" /> : null}
            {view.warmStandbyReady ? <StandbyBolt slug={branch.slug} /> : null}
          </div>
          <div className="mt-1 flex min-h-6 flex-wrap items-center gap-x-2 text-sm text-muted-foreground">
            {/* The slug is what you connect to. Repeat it only when it differs. */}
            {branch.slug !== branch.name ? (
              <span className="font-mono text-xs">{branch.slug}</span>
            ) : null}
            <Lineage view={view} />
          </div>
        </div>
        <HeaderActions view={view} />
      </div>
    </header>
  );
}

function Lineage({ view }: { view: BranchView }) {
  const { branch, parentSlug } = view;
  const openDialog = useOpenDialog();
  const now = useNow();
  if (branch.isRoot) {
    return (
      <p>Root branch. It always runs, so other branches can start from it instantly.</p>
    );
  }
  const secsLeft = branch.expiresAt ? (new Date(branch.expiresAt).getTime() - now) / 1000 : null;
  return (
    <>
      {parentSlug && branch.parentBranchId ? (
        <p>
          Branched from{" "}
          <a
            href={`/branches/${branch.parentBranchId}`}
            className="text-foreground underline decoration-foreground/30 underline-offset-4 hover:decoration-foreground"
          >
            {parentSlug}
          </a>
        </p>
      ) : (
        <p>Parent branch deleted</p>
      )}
      <Button
        variant={secsLeft === null ? "ghost" : "outline"}
        size="xs"
        className={cn(
          "font-normal text-muted-foreground tabular-nums",
          secsLeft !== null && "rounded-full",
          secsLeft !== null && secsLeft < 3600 && "border-warn/30 text-warn",
        )}
        title={
          branch.expiresAt
            ? `Deletes itself ${formatDateTime(branch.expiresAt)}. Click to change.`
            : undefined
        }
        onClick={() => openDialog({ kind: "expiry", view })}
      >
        <ClockIcon />
        {secsLeft === null
          ? "Set expiry"
          : secsLeft > 0
            ? `Expires in ${formatDuration(secsLeft)}`
            : "Expiring now"}
      </Button>
    </>
  );
}

function HeaderActions({ view }: { view: BranchView }) {
  const { branch } = view;
  const openDialog = useOpenDialog();
  const actions = useBranchActions(view);
  const isAsleep = branch.status === "frozen" || branch.status === "stopped";

  return (
    <div className="flex flex-wrap items-center gap-2">
      {isAsleep ? (
        <Button variant="outline" size="sm" disabled={actions.isPending} onClick={actions.wake}>
          <PlayIcon />
          Wake
        </Button>
      ) : null}
      <CopyButton value={view.connection.uri} label="connection URI">
        Copy URI
      </CopyButton>
      <Button variant="outline" size="sm" disabled={actions.isPending} onClick={actions.snapshot}>
        <CameraIcon />
        Snapshot
      </Button>
      <Button
        size="sm"
        onClick={() =>
          openDialog({ kind: "create-branch", projectId: branch.projectId, parentId: branch.id })
        }
      >
        <GitBranchPlusIcon />
        Branch from here
      </Button>
      <BranchMenu view={view} hasPassword={view.connection.password !== null} inHeader />
    </div>
  );
}
