import { useQueryClient } from "@tanstack/react-query";
import { api, navigate, type Backup, type BackupRestore, type RecoveryOutput } from "northstack";
import { toast } from "sonner";
import { describePhases, formatDateTime, formatMs } from "@/lib/format";
import { refreshUntil } from "@/lib/steady-query";
import { isBranchListed, useAllBranches } from "./use-active-project";
import { currentTimeZone } from "./use-time-zone";

/** What to recover: a moment in the PITR window, or one stored backup. */
export type RecoverySource =
  | { kind: "pitr"; projectId: string; targetTime: string; commitId?: number }
  /** `restores` are the ones of this backup that the vault shows. */
  | { kind: "backup"; backup: Backup; restores: BackupRestore[] };

/** The moment the recovered data comes from. */
export function sourceTime(source: RecoverySource): string {
  return source.kind === "pitr" ? source.targetTime : source.backup.createdAt;
}

/** The project's branches, its root, and the branch the recovered data came from. */
export function useRecoveryBranches(source: RecoverySource) {
  const projectId = source.kind === "pitr" ? source.projectId : source.backup.projectId;
  const branches = useAllBranches().filter((b) => b.branch.projectId === projectId);
  const root = branches.find((b) => b.branch.isRoot);
  // Point-in-time recovery always replays the root branch's history.
  const origin =
    source.kind === "pitr" ? root : branches.find((b) => b.branch.id === source.backup.branchId);
  const originSlug =
    source.kind === "pitr" ? (root?.branch.slug ?? "main") : source.backup.branchSlug;
  return { branches, root, origin, originSlug };
}

const ANCHORS: Record<string, string> = {
  cow_snapshot: "COW snapshot",
  backup_archive: "compressed backup",
  kvistdb_commit_dag: "the commit history",
};

/** `cow_snapshot:pitr-anchor-1` becomes `COW snapshot pitr-anchor-1`. */
function describeAnchor(anchorKind: string): string {
  const [, kind = anchorKind, name = ""] = anchorKind.match(/^([^:]+):(.*)$/) ?? [];
  return `${ANCHORS[kind] ?? kind} ${name}`.trim();
}

function toastRecovered({ branch, timings, anchorKind }: RecoveryOutput) {
  toast.success(`Recovered ${branch.branch.slug} in ${formatMs(timings.total_ms)}`, {
    description: `From ${describeAnchor(anchorKind)}: ${describePhases(timings)}`,
  });
}

function toastRestored(source: RecoverySource, output: RecoveryOutput) {
  const { branch, timings, anchorKind, safetySnapshotName } = output;
  toast.success(
    `Restored ${branch.branch.slug} to ${formatDateTime(sourceTime(source), currentTimeZone())} in ${formatMs(timings.total_ms)}`,
    {
      duration: 15_000,
      description: safetySnapshotName
        ? `From ${describeAnchor(anchorKind)}. The previous state is saved as ${safetySnapshotName}.`
        : `From ${describeAnchor(anchorKind)}`,
      action: {
        label: "Snapshots",
        onClick: () => navigate(`/branches/${branch.branch.id}?tab=snapshots`),
      },
    },
  );
}

function toastGoesOn({ branchSlug, mode }: BackupRestore) {
  toast.info(`Still restoring ${branchSlug}`, {
    duration: 15_000,
    description:
      mode === "restore_in_place"
        ? "It goes on in the background, and the branch keeps its data until then. The backup vault shows when it's done."
        : "It goes on in the background. The backup vault shows when it's done.",
  });
}

/** One call for both kinds of source, so the dialogs don't care which they have. */
export function useRecovery(source: RecoverySource, onDone: () => void) {
  const client = useQueryClient();
  async function onSuccess(output: RecoveryOutput, input: { mode: string }) {
    if (input.mode === "restore_in_place") {
      onDone();
      toastRestored(source, output);
      return;
    }
    // Load the new branch before opening its page.
    await refreshUntil(client, () => isBranchListed(client, output.branch.branch.id));
    onDone();
    navigate(`/branches/${output.branch.branch.id}`);
    toastRecovered(output);
  }
  const pitr = api.backups.recoverPitr.useMutation({ onSuccess });
  const backup = api.backups.recoverFromBackup.useMutation({
    onSuccess: (output, input) => {
      if (output.status === "done") return onSuccess(output, input);
      onDone();
      toastGoesOn(output.restore);
    },
  });

  function run(
    options:
      | { mode: "new_branch"; newBranchName: string }
      | { mode: "restore_in_place"; targetBranchId: string },
  ) {
    if (source.kind === "pitr") {
      const { projectId, targetTime } = source;
      pitr.mutate({ projectId, targetTime, ...options });
    } else {
      // Whoever clicks again has seen how the last one ended, and wants a new one.
      const seen = source.restores.filter((r) => r.status !== "running").map((r) => r.id);
      backup.mutate({ backupId: source.backup.id, seen, ...options });
    }
  }

  const { isPending, error } = source.kind === "pitr" ? pitr : backup;
  return { run, isPending, error: error ? explainFailure(source, error) : undefined };
}

/** A request that times out carries no message, and that is the worst time to show a bare code. */
function explainFailure(source: RecoverySource, error: { status: number; message: string }): string {
  if (error.status !== 408) return error.message;
  return source.kind === "pitr"
    ? "Recovery timed out, and no branch was changed. This happens when nothing was written after the time you picked. Try an earlier time, or use a backup from the vault."
    : "The server did not answer in time. The backup vault shows whether the restore goes on.";
}
