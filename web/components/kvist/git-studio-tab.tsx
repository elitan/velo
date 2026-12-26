import { useMemo } from "react";
import { api, navigate, type BranchListItem, type BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { groupByTable } from "@/lib/data-diff";
import { plural } from "@/lib/format";
import { CommitGraph } from "./commit-graph";
import { ChangeCounts, TableDiffs } from "./data-diff";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { StatusDot } from "./status";
import { useAllBranches } from "./use-active-project";
import { useCommitListSync, useDiffSync, useIsNativeEngine } from "./use-native-engine";

export function GitStudioTab({ view, location }: { view: BranchView; location: { into?: string } }) {
  const isNative = useIsNativeEngine();
  if (!isNative) {
    return (
      <Section>
        <div className="flex flex-col items-start gap-3 p-6">
          <div>
            <h2 className="text-sm font-medium">Row diffs need the KvistDB engine</h2>
            <p className="mt-1 max-w-prose text-sm text-muted-foreground">
              This server does not expose a commit history to compare. Comparing schemas still works.
            </p>
          </div>
          <Button variant="outline" size="sm" asChild>
            <a href="?tab=schema-diff">Open schema diff</a>
          </Button>
        </div>
      </Section>
    );
  }
  return <Studio view={view} into={location.into} />;
}

function Studio({ view, into }: { view: BranchView; into?: string }) {
  const { branch } = view;
  const others = useAllBranches().filter(
    (b) => b.branch.projectId === branch.projectId && b.branch.id !== branch.id,
  );
  const target =
    others.find((b) => b.branch.id === into) ??
    others.find((b) => b.branch.id === branch.parentBranchId) ??
    others.find((b) => b.branch.isRoot) ??
    others[0];

  // Writes from any client change the diff and the graph. The graph shows the whole project.
  useDiffSync(branch.projectId, branch, target?.branch);
  useCommitListSync({ projectId: branch.projectId });

  return (
    <div className="flex flex-col gap-6">
      {target ? (
        <Section>
          <div className="flex flex-wrap items-center gap-2 border-b px-4 py-3 text-sm">
            <h2 className="sr-only">
              Changes on {branch.slug} compared with {target.branch.slug}
            </h2>
            <span className="truncate font-medium">{branch.name}</span>
            <span className="text-muted-foreground">compared with</span>
            <Select
              value={target.branch.id}
              onValueChange={(id) => navigate(`?tab=git-studio&into=${id}`, { replace: true })}
            >
              <SelectTrigger size="sm" aria-label="Compare with" className="max-w-64 min-w-40">
                <SelectValue />
              </SelectTrigger>
              <SelectContent position="popper">
                {others.map((other) => (
                  <SelectItem key={other.branch.id} value={other.branch.id}>
                    <StatusDot status={other.branch.status} />
                    {other.branch.name}
                    {other.branch.id === branch.parentBranchId ? (
                      <span className="text-xs text-muted-foreground">parent</span>
                    ) : null}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <PanelBoundary
            key={`${branch.id}-${target.branch.id}`}
            fallback={<SkeletonRows rows={6} />}
          >
            <Changes source={view} target={target} />
          </PanelBoundary>
        </Section>
      ) : (
        <Section>
          <div className="p-6">
            <h2 className="text-sm font-medium">Nothing to compare with yet</h2>
            <p className="mt-1 max-w-prose text-sm text-muted-foreground">
              {branch.slug} is the only branch in this project. Branch from it, change some data, and
              review the difference here.
            </p>
          </div>
        </Section>
      )}

      <Section
        title="Commits"
        description={`The latest writes in this project. The history of ${branch.slug} is highlighted.`}
      >
        <PanelBoundary fallback={<SkeletonRows rows={6} />}>
          <CommitGraph key={branch.id} view={view} />
        </PanelBoundary>
      </Section>
    </div>
  );
}

function Changes({ source, target }: { source: BranchView; target: BranchListItem }) {
  const diff = api.branches.dataDiff.useQuery({
    sourceBranchId: source.branch.id,
    targetBranchId: target.branch.id,
  });
  const tables = useMemo(() => groupByTable(diff.rows), [diff.rows]);
  const from = source.branch.slug;
  const to = target.branch.slug;

  if (diff.rows.length === 0) {
    return (
      <div className="px-4 py-10 text-center">
        <h3 className="text-sm font-medium">No differences</h3>
        <p className="mt-1 text-sm text-muted-foreground">
          {from} and {to} hold the same tables and rows.
        </p>
      </div>
    );
  }

  const sum = (kind: "added" | "removed" | "modified") =>
    tables.reduce((total, table) => total + table[kind], 0);

  return (
    <>
      <div className="border-b px-4 py-3">
        <p className="flex flex-wrap items-center gap-x-3 text-sm">
          {plural(tables.length, "table")} differ{tables.length === 1 ? "s" : ""}
          <ChangeCounts added={sum("added")} removed={sum("removed")} modified={sum("modified")} />
          <span className="text-xs text-muted-foreground">
            Compared in <Ms value={diff.durationMs} />
          </span>
        </p>
        <p className="mt-0.5 max-w-prose text-xs text-muted-foreground">
          How {from} looks next to {to} right now.
        </p>
      </div>
      <TableDiffs tables={tables} diff={diff} />
    </>
  );
}
