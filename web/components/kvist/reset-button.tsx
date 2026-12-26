import { RotateCcwIcon } from "lucide-react";
import type { BranchView } from "northstack";
import { useOpenDialog } from "./dialogs";
import { GuardedButton } from "./guarded-button";
import { PROTECTED_HINT } from "./use-branch-actions";

/** Starts a branch over from its parent, after asking. Nothing for a branch without one. */
export function ResetButton({ view }: { view: BranchView }) {
  const openDialog = useOpenDialog();
  if (!view.parentSlug) return null;
  return (
    <GuardedButton
      variant="outline"
      size="sm"
      blockedReason={view.branch.protected ? PROTECTED_HINT : undefined}
      onClick={() => openDialog({ kind: "reset-branch", view })}
    >
      <RotateCcwIcon />
      Reset from {view.parentSlug}
    </GuardedButton>
  );
}
