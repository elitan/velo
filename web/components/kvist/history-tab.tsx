import { ArchiveRestoreIcon, ClockIcon } from "lucide-react";
import type { BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import { CommitGraph } from "./commit-graph";
import { useOpenDialog } from "./dialogs";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { projectHref } from "./use-active-project";
import { useCommitListSync, useIsNativeEngine } from "./use-native-engine";

/** Every write as a commit you can branch from, and the way back to any second. */
export function HistoryTab({ view }: { view: BranchView }) {
  const isNative = useIsNativeEngine();
  if (!isNative) {
    return (
      <Section>
        <div className="flex flex-col items-start gap-3 p-6">
          <div>
            <h2 className="text-sm font-medium">History needs the KvistDB engine</h2>
            <p className="mt-1 max-w-prose text-sm text-muted-foreground">
              This server does not record commits. You can still go back to a snapshot.
            </p>
          </div>
          <Button variant="outline" size="sm" asChild>
            <a href="?tab=snapshots">Open snapshots</a>
          </Button>
        </div>
      </Section>
    );
  }
  return <History view={view} />;
}

function History({ view }: { view: BranchView }) {
  const { branch } = view;
  const openDialog = useOpenDialog();
  // The graph shows the whole project.
  useCommitListSync({ projectId: branch.projectId });

  return (
    <Section
      title="History"
      description={`Every write is a commit. Branch from any of them, or read the data as it was. The history of ${branch.slug} is highlighted.`}
      actions={
        <div className="flex flex-wrap gap-2">
          {branch.isRoot ? (
            <Button variant="outline" size="sm" asChild>
              <a href={projectHref("/backups", branch.projectId)}>
                <ArchiveRestoreIcon />
                Restore to a time
              </a>
            </Button>
          ) : null}
          <Button
            variant="outline"
            size="sm"
            onClick={() =>
              openDialog({
                kind: "create-branch",
                projectId: branch.projectId,
                parentId: branch.id,
                fromPast: true,
              })
            }
          >
            <ClockIcon />
            Branch from a time
          </Button>
        </div>
      }
    >
      <PanelBoundary fallback={<SkeletonRows rows={6} />}>
        <CommitGraph key={branch.id} view={view} />
      </PanelBoundary>
    </Section>
  );
}
