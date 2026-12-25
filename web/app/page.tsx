import { GitBranchPlusIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { BranchTree } from "@/components/velo/branch-tree";
import { useOpenDialog } from "@/components/velo/dialogs";
import { PanelBoundary } from "@/components/velo/panel-boundary";
import { Page, PageHeader, Section } from "@/components/velo/section";
import { TelemetryStrip, TelemetryStripFallback } from "@/components/velo/telemetry-strip";
import { useActiveProject, useAllBranches } from "@/components/velo/use-active-project";
import { plural } from "@/lib/format";

export default function BranchesPage() {
  const { active } = useActiveProject();
  const openDialog = useOpenDialog();
  const branches = useAllBranches().filter((b) => b.branch.projectId === active?.project.id);

  if (!active) {
    return (
      <Page>
        <title>Velo</title>
        <PageHeader
          title="Create your first project"
          description="A project is one Postgres cluster with a main branch. Every branch after that takes milliseconds."
        />
        <Button size="sm" className="self-start" onClick={() => openDialog({ kind: "new-project" })}>
          New project
        </Button>
      </Page>
    );
  }

  const { project } = active;
  const summary = [
    plural(active.branchCount, "branch", "branches"),
    `${active.runningCount} running`,
    `${active.frozenCount} frozen`,
    `${active.stoppedCount} stopped`,
  ].join(", ");

  return (
    <Page>
      <title>{`${project.name} · Velo`}</title>
      <PageHeader
        title={project.name}
        description={<span className="tabular-nums">{summary}</span>}
        actions={
          <Button
            size="sm"
            onClick={() => openDialog({ kind: "create-branch", projectId: project.id })}
          >
            <GitBranchPlusIcon />
            Create branch
          </Button>
        }
      />

      <PanelBoundary fallback={<TelemetryStripFallback />} className="rounded-lg border">
        <TelemetryStrip />
      </PanelBoundary>

      <Section>
        <BranchTree branches={branches} />
        {branches.length === 1 ? (
          <p className="border-t px-5 py-4 text-sm text-muted-foreground">
            Only the root branch so far. Create one to get a full copy of its data, ready to write
            to.
          </p>
        ) : null}
      </Section>
    </Page>
  );
}
