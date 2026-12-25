import { GitBranchPlusIcon, PlusIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { BranchTree } from "@/components/kvist/branch-tree";
import { useOpenDialog } from "@/components/kvist/dialogs";
import { NoProject } from "@/components/kvist/no-project";
import { PanelBoundary } from "@/components/kvist/panel-boundary";
import { Page, PageHeader, Section } from "@/components/kvist/section";
import { TelemetryStrip, TelemetryStripFallback } from "@/components/kvist/telemetry-strip";
import { useActiveProject, useAllBranches } from "@/components/kvist/use-active-project";
import { plural } from "@/lib/format";

export default function BranchesPage() {
  const { active } = useActiveProject();
  const openDialog = useOpenDialog();
  const branches = useAllBranches().filter((b) => b.branch.projectId === active?.project.id);

  if (!active) {
    return (
      <Page>
        <title>Kvist</title>
        <NoProject heading="h1">
          A project is one Postgres cluster with a main branch. Every branch after that takes
          milliseconds.
        </NoProject>
      </Page>
    );
  }

  const { project } = active;
  const createBranch = () => openDialog({ kind: "create-branch", projectId: project.id });

  return (
    <Page>
      <title>{`${project.name} · Kvist`}</title>
      <PageHeader
        title={project.name}
        description={
          <span className="tabular-nums">
            {plural(active.branchCount, "branch", "branches")} on Postgres {project.pgVersion}
          </span>
        }
        actions={
          <Button size="sm" onClick={createBranch}>
            <GitBranchPlusIcon />
            Create branch
          </Button>
        }
      />

      <Section>
        {/* A filter belongs to one project, so switching starts clean. */}
        <BranchTree key={project.id} branches={branches} />
        {branches[0] && branches.length === 1 ? (
          <FirstBranchRow parentName={branches[0].branch.name} onCreate={createBranch} />
        ) : null}
      </Section>

      <Section title="Engine" description="Shared by every project on this server.">
        <PanelBoundary fallback={<TelemetryStripFallback />}>
          <TelemetryStrip />
        </PanelBoundary>
      </Section>
    </Page>
  );
}

/** Draws the branch that isn't there yet, in the place it will take. */
function FirstBranchRow({
  parentName,
  onCreate,
}: {
  parentName: string;
  onCreate: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onCreate}
      className="group flex w-full items-stretch border-t pr-4 pl-3 text-left transition-colors outline-none hover:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
    >
      <span aria-hidden="true" className="relative w-6 shrink-0">
        <span className="absolute top-0 right-0 bottom-1/2 left-1/2 rounded-bl-md border-b border-l border-dashed border-foreground/25" />
      </span>
      <span aria-hidden="true" className="flex w-6 shrink-0 items-center justify-center">
        <PlusIcon className="size-4 text-muted-foreground group-hover:text-foreground" />
      </span>
      <span className="flex min-w-0 flex-col gap-0.5 py-3 pl-1">
        <span className="text-sm font-medium">Create your first branch</span>
        <span className="text-xs text-muted-foreground">
          A full copy of the data in {parentName}, ready to write to.
        </span>
      </span>
    </button>
  );
}
