import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import type { BranchListItem, BranchView, DagCommitView, Snapshot } from "northstack";
import { CreateBackupDialog } from "./create-backup-dialog";
import { CreateBranchDialog } from "./create-branch-dialog";
import {
  DeleteBranchDialog,
  ResetBranchDialog,
  RotatePasswordDialog,
} from "./branch-confirm-dialogs";
import { ExpiryDialog } from "./expiry-dialog";
import { NewProjectDialog } from "./new-project-dialog";
import { PanelBoundary } from "./panel-boundary";
import { RecoverToBranchDialog, RestoreInPlaceDialog } from "./recovery-dialogs";
import type { RecoverySource } from "./use-recovery";

export type DialogRequest =
  | {
      kind: "create-branch";
      projectId: string;
      parentId?: string;
      snapshot?: Snapshot;
      /** Copy the parent as it was at this commit. */
      commit?: DagCommitView;
      /** Start with a time in the past instead of the latest data. */
      fromPast?: boolean;
    }
  | { kind: "reset-branch"; view: BranchListItem }
  | { kind: "delete-branch"; view: BranchListItem }
  | { kind: "rotate-password"; view: BranchListItem }
  | { kind: "expiry"; view: BranchView }
  | { kind: "new-project" }
  | { kind: "create-backup"; projectId: string }
  | { kind: "recover-to-branch"; source: RecoverySource }
  | { kind: "restore-in-place"; source: RecoverySource };

const OpenDialogContext = createContext<(request: DialogRequest) => void>(() => {});

/** Opens a shared dialog from anywhere: a menu item, a header button, a tree row. */
export function useOpenDialog() {
  return useContext(OpenDialogContext);
}

type OpenDialog = { request: DialogRequest; open: boolean; serial: number };

/** Hosts every shared dialog in the shell, so menus and rows can unmount freely. */
export function DialogProvider({ children }: { children: ReactNode }) {
  const [current, setCurrent] = useState<OpenDialog | null>(null);

  const openDialog = useCallback(function openDialog(request: DialogRequest) {
    // A new serial remounts the dialog, so its form always starts fresh.
    setCurrent((prev) => ({ request, open: true, serial: (prev?.serial ?? 0) + 1 }));
  }, []);

  const props = useMemo(
    () => ({
      open: current?.open ?? false,
      onOpenChange: (open: boolean) => setCurrent((prev) => prev && { ...prev, open }),
    }),
    [current?.open],
  );

  return (
    <OpenDialogContext.Provider value={openDialog}>
      {children}
      {current ? (
        <PanelBoundary key={current.serial} fallback={null}>
          <DialogBody request={current.request} {...props} />
        </PanelBoundary>
      ) : null}
    </OpenDialogContext.Provider>
  );
}

function DialogBody({
  request,
  ...props
}: {
  request: DialogRequest;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  switch (request.kind) {
    case "create-branch":
      return (
        <CreateBranchDialog
          projectId={request.projectId}
          parentId={request.parentId}
          snapshot={request.snapshot}
          commit={request.commit}
          fromPast={request.fromPast}
          {...props}
        />
      );
    case "reset-branch":
      return <ResetBranchDialog view={request.view} {...props} />;
    case "delete-branch":
      return <DeleteBranchDialog view={request.view} {...props} />;
    case "rotate-password":
      return <RotatePasswordDialog view={request.view} {...props} />;
    case "expiry":
      return <ExpiryDialog view={request.view} {...props} />;
    case "new-project":
      return <NewProjectDialog {...props} />;
    case "create-backup":
      return <CreateBackupDialog projectId={request.projectId} {...props} />;
    case "recover-to-branch":
      return <RecoverToBranchDialog source={request.source} {...props} />;
    case "restore-in-place":
      return <RestoreInPlaceDialog source={request.source} {...props} />;
  }
}
