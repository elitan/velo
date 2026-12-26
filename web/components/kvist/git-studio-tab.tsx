import { useMemo, useState } from "react";
import { ArrowRightIcon, GitMergeIcon } from "lucide-react";
import { useQueryClient } from "@tanstack/react-query";
import { api, navigate, type BranchView, type DataDiffOutput } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { refetchInTurn } from "@/lib/commit-refetch";
import { groupByTable } from "@/lib/data-diff";
import { formatMs, plural } from "@/lib/format";
import { CommitGraph } from "./commit-graph";
import { ConfirmDialog } from "./confirm-dialog";
import { ChangeCounts, ConflictList, TableDiffs, type Side } from "./data-diff";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { Segmented } from "./segmented";
import { StatusDot } from "./status";
import { useAllBranches } from "./use-active-project";
import { useSettledCommits, useIsNativeEngine } from "./use-native-engine";

export function GitStudioTab({ view, location }: { view: BranchView; location: { into?: string } }) {
  const isNative = useIsNativeEngine();
  if (!isNative) {
    return (
      <Section>
        <div className="flex flex-col items-start gap-3 p-6">
          <div>
            <h2 className="text-sm font-medium">Row diffs and merges need the KvistDB engine</h2>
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
  const queryClient = useQueryClient();
  const others = useAllBranches().filter(
    (b) => b.branch.projectId === branch.projectId && b.branch.id !== branch.id,
  );
  const target =
    others.find((b) => b.branch.id === into) ??
    others.find((b) => b.branch.id === branch.parentBranchId) ??
    others.find((b) => b.branch.isRoot) ??
    others[0];

  // Writes from any client change the diff and the graph. The graph shows the whole project.
  const { projectId } = branch;
  const compared = target ? [branch.slug, target.branch.slug] : [];
  useSettledCommits({ projectId, slugs: compared }, () =>
    refetchInTurn(queryClient, { queryKey: ["branches", "dataDiff"] }),
  );
  useSettledCommits({ projectId }, () =>
    refetchInTurn(queryClient, { queryKey: ["branches", "commitDag"] }),
  );

  return (
    <div className="flex flex-col gap-6">
      {target ? (
        <Section>
          <div className="flex flex-wrap items-center gap-2 border-b px-4 py-3 text-sm">
            <h2 className="sr-only">
              Changes on {branch.slug} compared with {target.branch.slug}
            </h2>
            <span className="truncate font-medium">{branch.name}</span>
            <ArrowRightIcon aria-label="into" className="size-3.5 text-muted-foreground" />
            <Select
              value={target.branch.id}
              onValueChange={(id) => navigate(`?tab=git-studio&into=${id}`, { replace: true })}
            >
              <SelectTrigger size="sm" aria-label="Merge into" className="max-w-64 min-w-40">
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
            <h2 className="text-sm font-medium">Nothing to merge with yet</h2>
            <p className="mt-1 max-w-prose text-sm text-muted-foreground">
              {branch.slug} is the only branch in this project. Branch from it, change some data, and
              review the difference here before you merge it back.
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

function Changes({ source, target }: { source: BranchView; target: BranchView }) {
  const diff = api.branches.dataDiff.useQuery({
    sourceBranchId: source.branch.id,
    targetBranchId: target.branch.id,
  });
  const tables = useMemo(() => groupByTable(diff.rows), [diff.rows]);
  const [keep, setKeep] = useState<Side | null>(null);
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

  const conflictCount = diff.conflicts.length;
  const sum = (kind: "added" | "removed" | "modified") =>
    tables.reduce((total, table) => total + table[kind], 0);

  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-3 border-b px-4 py-3">
        <div className="min-w-0">
          <p className="flex flex-wrap items-center gap-x-3 text-sm">
            {plural(tables.length, "table")} differ{tables.length === 1 ? "s" : ""}
            <ChangeCounts added={sum("added")} removed={sum("removed")} modified={sum("modified")} />
            <span className="text-xs text-muted-foreground">
              Compared in <Ms value={diff.durationMs} />
            </span>
          </p>
          <p className="mt-0.5 max-w-prose text-xs text-muted-foreground">
            How {from} looks next to {to} right now. A merge only carries over what changed on {from}.
          </p>
        </div>
        <MergeButton source={source} target={target} diff={diff} keep={keep} />
      </div>
      {conflictCount > 0 ? (
        <section className="border-b border-l-2 border-l-warn bg-warn/[0.04] px-4 py-3">
          <div className="mb-2 flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
            <div>
              <h3 id="conflicts" className="text-sm font-medium">
                {plural(conflictCount, "conflict")}
              </h3>
              <p className="text-xs text-muted-foreground">
                Both branches changed the same data. Choose which side to keep.
              </p>
            </div>
            <Segmented<Side>
              aria-labelledby="conflicts"
              value={keep ?? ("" as Side)}
              onChange={setKeep}
              options={[
                { value: "target", label: `Keep ${to}` },
                { value: "source", label: `Keep ${from}` },
              ]}
            />
          </div>
          <ConflictList
            conflicts={diff.conflicts}
            sourceSlug={from}
            targetSlug={to}
            keep={keep}
          />
        </section>
      ) : null}
      <TableDiffs tables={tables} diff={diff} />
    </>
  );
}

function MergeButton({
  source,
  target,
  diff,
  keep,
}: {
  source: BranchView;
  target: BranchView;
  diff: DataDiffOutput;
  keep: Side | null;
}) {
  const [confirming, setConfirming] = useState(false);
  const from = source.branch.slug;
  const to = target.branch.slug;
  const hasConflicts = diff.conflicts.length > 0;
  const isUndecided = hasConflicts && keep === null;
  const merge = api.branches.merge.useMutation({
    onSuccess: (result) => {
      setConfirming(false);
      const automatic = result.schemaMerges + result.columnMerges;
      toast.success(`Merged ${from} into ${to} in ${formatMs(result.durationMs)}`, {
        description: [
          `${plural(result.applied, "change")} in commit #${result.newCommit}`,
          automatic > 0 ? `${automatic} combined automatically` : "",
        ]
          .filter(Boolean)
          .join(", "),
        action: { label: `Open ${to}`, onClick: () => navigate(`/branches/${target.branch.id}`) },
      });
    },
  });

  return (
    <div className="flex items-center gap-3">
      <span className="text-xs text-muted-foreground">
        {isUndecided ? "Resolve the conflicts first" : hasConflicts ? null : "No conflicts"}
      </span>
      <Button
        size="sm"
        disabled={isUndecided}
        onClick={() => {
          merge.reset();
          setConfirming(true);
        }}
      >
        <GitMergeIcon />
        Merge into {to}
      </Button>
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={`Merge ${from} into ${to}?`}
        description={
          <>
            <p>
              Everything that changed on {from} is written to {to} as one commit. {from} stays as it
              is.
            </p>
            {hasConflicts ? (
              <p>
                {plural(diff.conflicts.length, "conflict")} resolved by keeping{" "}
                {keep === "source" ? from : to}.
              </p>
            ) : null}
            {target.branch.protected ? <p>{to} is a protected branch.</p> : null}
            <p>Capture a snapshot of {to} first if you may want to undo this.</p>
          </>
        }
        confirmLabel={`Merge into ${to}`}
        pendingLabel="Merging…"
        pending={merge.isPending}
        error={merge.error?.message}
        onConfirm={() =>
          merge.mutate({
            sourceBranchId: source.branch.id,
            targetBranchId: target.branch.id,
            // Without a choice, stop if a conflict appeared since the diff was read.
            strategy: hasConflicts && keep ? keep : "abort",
            // The dialog said so. If it became protected since then, the server refuses.
            confirmProtectedWrite: target.branch.protected,
          })
        }
      />
    </div>
  );
}
