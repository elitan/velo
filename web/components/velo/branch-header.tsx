import {
  CameraIcon,
  ClockIcon,
  GitBranchPlusIcon,
  PlayIcon,
  RotateCcwIcon,
  ShieldIcon,
  ShieldOffIcon,
  SnowflakeIcon,
  SquareIcon,
  Trash2Icon,
} from "lucide-react";
import type { BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import { formatDateTime, formatDuration } from "@/lib/format";
import { ProtectedBadge, StandbyBolt } from "./branch-tree";
import { useOpenDialog } from "./dialogs";
import { GuardedButton } from "./guarded-button";
import { StatusPill } from "./status";
import { useNow } from "./time";
import { projectHref } from "./use-active-project";
import { PROTECTED_HINT, useBranchActions } from "./use-branch-actions";

export function BranchHeader({ view }: { view: BranchView }) {
  const { branch } = view;
  return (
    <header className="flex flex-col gap-4">
      <nav aria-label="Breadcrumb" className="text-sm text-muted-foreground">
        <ol className="flex items-center gap-2">
          <li>
            <a
              href={projectHref("/", branch.projectId)}
              className="rounded-sm hover:text-foreground focus-visible:outline-2"
            >
              {view.projectSlug}
            </a>
          </li>
          <li aria-hidden="true" className="opacity-50">
            /
          </li>
          <li aria-current="page" className="truncate text-foreground">
            {branch.slug}
          </li>
        </ol>
      </nav>
      <div className="flex flex-wrap items-start justify-between gap-x-6 gap-y-4">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
            <h1 className="text-xl font-semibold tracking-tight break-all">{branch.name}</h1>
            <StatusPill status={branch.status} />
            {branch.protected ? <ProtectedBadge label="Protected" /> : null}
            {view.warmStandbyReady ? <StandbyBolt slug={branch.slug} /> : null}
          </div>
          <Lineage view={view} />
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
      <p className="mt-1.5 text-sm text-muted-foreground">
        Root branch. It always runs, so children can fork from it instantly.
      </p>
    );
  }
  const secsLeft = branch.expiresAt ? (new Date(branch.expiresAt).getTime() - now) / 1000 : null;
  return (
    <div className="mt-1 flex flex-wrap items-center gap-x-1 text-sm text-muted-foreground">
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
        variant="ghost"
        size="xs"
        className="font-normal text-muted-foreground tabular-nums"
        title={branch.expiresAt ? formatDateTime(branch.expiresAt) : undefined}
        onClick={() => openDialog({ kind: "expiry", view })}
      >
        <ClockIcon />
        {secsLeft === null
          ? "Set expiry"
          : secsLeft > 0
            ? `Expires in ${formatDuration(secsLeft)}`
            : "Expiring now"}
      </Button>
    </div>
  );
}

function HeaderActions({ view }: { view: BranchView }) {
  const { branch } = view;
  const openDialog = useOpenDialog();
  const actions = useBranchActions(view);
  const isAsleep = branch.status === "frozen" || branch.status === "stopped";
  const blockedReason = branch.protected ? PROTECTED_HINT : undefined;

  return (
    <div className="flex flex-wrap items-center gap-2">
      {isAsleep ? (
        <Button variant="outline" size="sm" disabled={actions.isPending} onClick={actions.wake}>
          <PlayIcon />
          Wake
        </Button>
      ) : null}
      {branch.status === "running" && !branch.isRoot ? (
        <Button variant="outline" size="sm" disabled={actions.isPending} onClick={actions.freeze}>
          <SnowflakeIcon />
          Freeze
        </Button>
      ) : null}
      {!branch.isRoot && branch.status !== "stopped" ? (
        <Button variant="outline" size="sm" disabled={actions.isPending} onClick={actions.stop}>
          <SquareIcon />
          Stop
        </Button>
      ) : null}
      <Button variant="outline" size="sm" disabled={actions.isPending} onClick={actions.snapshot}>
        <CameraIcon />
        Capture snapshot
      </Button>
      <Button
        variant="outline"
        size="sm"
        disabled={actions.isPending}
        onClick={actions.toggleProtected}
      >
        {branch.protected ? <ShieldOffIcon /> : <ShieldIcon />}
        {branch.protected ? "Unprotect" : "Protect"}
      </Button>
      {!branch.isRoot && view.parentSlug ? (
        <GuardedButton
          variant="outline"
          size="sm"
          blockedReason={blockedReason}
          onClick={() => openDialog({ kind: "reset-branch", view })}
        >
          <RotateCcwIcon />
          Reset
        </GuardedButton>
      ) : null}
      {branch.isRoot ? null : (
        <GuardedButton
          variant="outline"
          size="sm"
          className="text-destructive hover:text-destructive"
          blockedReason={blockedReason}
          onClick={() => openDialog({ kind: "delete-branch", view })}
        >
          <Trash2Icon />
          Delete
        </GuardedButton>
      )}
      <Button
        size="sm"
        onClick={() =>
          openDialog({ kind: "create-branch", projectId: branch.projectId, parentId: branch.id })
        }
      >
        <GitBranchPlusIcon />
        Create child
      </Button>
    </div>
  );
}
