import { useQueryClient } from "@tanstack/react-query";
import { api, navigate, type BranchView } from "northstack";
import { toast } from "sonner";
import { describePhases, formatMs } from "@/lib/format";

export function toastError(title: string) {
  return function showError(error: Error) {
    toast.error(title, { description: error.message });
  };
}

/** Shown wherever protection turns delete and reset off. */
export const PROTECTED_HINT = "Protected branch — unprotect to delete or reset";

/** Quick actions on one branch, each with a toast that says what happened and how fast. */
export function useBranchActions(view: BranchView) {
  const queryClient = useQueryClient();
  const { id, slug } = view.branch;

  // Loading table data wakes a branch. Record the new state and drop open
  // table queries first, or the refetch after this mutation would undo it.
  function settleAsleep(next: BranchView) {
    queryClient.setQueryData(["branches", "get", { id }], next);
    queryClient.removeQueries({
      queryKey: ["explorer"],
      predicate: ({ queryKey }) => (queryKey[2] as { branchId?: string } | null)?.branchId === id,
    });
  }

  const freeze = api.branches.freeze.useMutation({
    onSuccess: (next) => {
      settleAsleep(next);
      toast.success(`Froze ${slug}`, {
        description: "0% CPU, memory stays warm. The next connection thaws it.",
      });
    },
  });
  const stop = api.branches.stop.useMutation({
    onSuccess: (next) => {
      settleAsleep(next);
      toast.success(`Stopped ${slug}`, {
        description: "0 MB RAM. The next connection boots it again.",
      });
    },
  });
  const wake = api.branches.wake.useMutation({
    onSuccess: ({ wakeMs }) => {
      toast.success(`Woke ${slug} in ${formatMs(wakeMs)}`);
    },
  });
  const protect = api.branches.setProtected.useMutation({
    onSuccess: ({ branch }) => {
      toast.success(branch.protected ? `Protected ${slug}` : `${slug} is no longer protected`, {
        description: branch.protected
          ? "Nobody can delete or reset it until you unprotect it."
          : "It can be deleted and reset again.",
      });
    },
  });
  const snapshot = api.snapshots.create.useMutation({
    onSuccess: ({ snapshot: created, timings }) => {
      toast.success(`Captured ${created.name} in ${formatMs(created.captureMs)}`, {
        description: describePhases(timings),
        action: {
          label: "View",
          onClick: () => navigate(`/branches/${id}?tab=snapshots`),
        },
      });
    },
  });

  return {
    freeze: () => freeze.mutate({ id }, { onError: toastError(`Could not freeze ${slug}`) }),
    stop: () => stop.mutate({ id }, { onError: toastError(`Could not stop ${slug}`) }),
    wake: () => wake.mutate({ id }, { onError: toastError(`Could not wake ${slug}`) }),
    snapshot: () =>
      snapshot.mutate(
        { branchId: id },
        { onError: toastError(`Could not capture a snapshot of ${slug}`) },
      ),
    toggleProtected: () =>
      protect.mutate(
        { id, protected: !view.branch.protected },
        { onError: toastError(`Could not change protection on ${slug}`) },
      ),
    isPending:
      freeze.isPending ||
      stop.isPending ||
      wake.isPending ||
      protect.isPending ||
      snapshot.isPending,
  };
}
