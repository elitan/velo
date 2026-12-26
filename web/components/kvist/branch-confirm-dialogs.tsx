import { api, navigate, usePathname, type BranchListItem } from "northstack";
import { toast } from "sonner";
import { describePhases, formatMs, plural } from "@/lib/format";
import { ConfirmDialog } from "./confirm-dialog";
import { projectHref, useAllBranches } from "./use-active-project";

type Props = { view: BranchListItem; open: boolean; onOpenChange: (open: boolean) => void };

export function ResetBranchDialog({ view, open, onOpenChange }: Props) {
  const { id, slug } = view.branch;
  const parent = view.parentSlug ?? "its parent";
  const reset = api.branches.reset.useMutation({
    onSuccess: ({ timings }) => {
      onOpenChange(false);
      toast.success(`Reset ${slug} in ${formatMs(timings.total_ms)} via ${timings.strategy}`, {
        description: describePhases(timings),
      });
    },
  });

  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title={`Reset ${slug} from ${parent}?`}
      description={
        <>
          <p>
            {slug} becomes a fresh copy of {parent} as it is right now. Every change made on {slug}{" "}
            is discarded.
          </p>
          <p>The connection string stays the same. Open connections are dropped.</p>
        </>
      }
      confirmLabel="Reset branch"
      pendingLabel="Resetting…"
      destructive
      pending={reset.isPending}
      error={reset.error?.message}
      onConfirm={() => reset.mutate({ id })}
    />
  );
}

export function DeleteBranchDialog({ view, open, onOpenChange }: Props) {
  const { id, slug, projectId } = view.branch;
  const pathname = usePathname();
  const siblings = useAllBranches();
  const children = siblings.filter((b) => b.branch.parentBranchId === id);
  const remove = api.branches.delete.useMutation({
    onSuccess: () => {
      onOpenChange(false);
      toast.success(`Deleted ${slug}`);
      // Leave before the refetch, so the deleted branch isn't loaded again.
      if (pathname === `/branches/${id}`) navigate(projectHref("/", projectId));
    },
  });

  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title={children.length > 0 ? `${slug} still has child branches` : `Delete ${slug}?`}
      description={
        children.length > 0 ? (
          <p>
            Delete {children.map((c) => c.branch.slug).join(", ")} first. A branch can only be
            deleted once nothing is based on it.
          </p>
        ) : (
          <p>
            This removes the branch, its data
            {view.snapshotCount > 0 ? ` and ${plural(view.snapshotCount, "snapshot")}` : ""}. Its
            connection string stops working. This can't be undone.
          </p>
        )
      }
      confirmLabel="Delete branch"
      pendingLabel="Deleting…"
      destructive
      blocked={children.length > 0}
      pending={remove.isPending}
      error={remove.error?.message}
      onConfirm={() => remove.mutate({ id })}
    />
  );
}

export function RotatePasswordDialog({ view, open, onOpenChange }: Props) {
  const { id, slug } = view.branch;
  const rotate = api.branches.rotatePassword.useMutation({
    onSuccess: ({ branch }) => {
      onOpenChange(false);
      toast.success(`Rotated password for ${slug} (v${branch.branch.passwordVersion})`, {
        description: "Old credentials stopped working and open connections were dropped.",
      });
    },
  });

  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title={`Rotate password for ${slug}?`}
      description={
        <>
          <p>
            A new SCRAM-SHA-256 password will be generated for {slug}. The current connection string
            stops working immediately.
          </p>
          <p>Open database connections to {slug} are dropped. Other branches are unaffected.</p>
        </>
      }
      confirmLabel="Rotate password"
      pendingLabel="Rotating…"
      destructive
      pending={rotate.isPending}
      error={rotate.error?.message}
      onConfirm={() => rotate.mutate({ id })}
    />
  );
}
