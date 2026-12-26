import { useQueryClient } from "@tanstack/react-query";
import { api, type BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import { groupByTable } from "@/lib/data-diff";
import { formatBytes, formatCount, plural, strategyLabel } from "@/lib/format";
import { refetchInTurn } from "@/lib/commit-refetch";
import { ConnectCard } from "./connect-card";
import { ChangeCounts } from "./data-diff";
import { MicroBar, Ms } from "./latency";
import { PanelBoundary } from "./panel-boundary";
import { Section, Stat } from "./section";
import { TimeAgo } from "./time";
import { useSettledCommits } from "./use-native-engine";

export function OverviewTab({ view }: { view: BranchView }) {
  const { branch } = view;
  return (
    <div className="flex flex-col gap-6">
      <ConnectCard key={`${branch.id}:${view.connection.passwordVersion}`} view={view} />
      {branch.parentBranchId && view.parentSlug ? (
        <PanelBoundary fallback={null} className="rounded-lg border">
          <ChangesSummary view={view} parentId={branch.parentBranchId} parentSlug={view.parentSlug} />
        </PanelBoundary>
      ) : null}
      <dl className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border bg-border md:grid-cols-3 xl:grid-cols-6">
        <Stat label="Created in" detail={strategyLabel(branch.cloneStrategy)}>
          <Ms value={branch.lastCreateMs} />
        </Stat>
        <Stat
          label="Last wake"
          detail={
            branch.lastWakeMs === null ? "Instant CoW pointer" : <MicroBar value={branch.lastWakeMs} />
          }
        >
          <Ms value={branch.lastWakeMs} />
        </Stat>
        <Stat label="Connections" detail={`${formatCount(view.totalConnections)} since start`}>
          <span className="tabular-nums">{view.activeConnections} active</span>
        </Stat>
        <Stat label="Wakes" detail="Since Kvist started">
          <span className="tabular-nums">{formatCount(view.wakeCount)}</span>
        </Stat>
        <Stat label="Logical size" detail="Shared CoW pages included">
          <span className="font-mono tabular-nums">
            {branch.logicalBytes > 0 ? formatBytes(branch.logicalBytes) : "–"}
          </span>
        </Stat>
        <Stat label="Last active" detail={plural(view.snapshotCount, "snapshot")}>
          <TimeAgo iso={branch.lastActiveAt} />
        </Stat>
      </dl>
    </div>
  );
}

function ChangesSummary({
  view: { branch },
  parentId,
  parentSlug,
}: {
  view: BranchView;
  parentId: string;
  parentSlug: string;
}) {
  const queryClient = useQueryClient();
  const diff = api.branches.dataDiff.useQuery({
    sourceBranchId: branch.id,
    targetBranchId: parentId,
  });
  useSettledCommits({ projectId: branch.projectId, slugs: [branch.slug, parentSlug] }, () =>
    refetchInTurn(queryClient, { queryKey: ["branches", "dataDiff"] }),
  );
  const tables = groupByTable(diff.rows);
  const conflicts = diff.conflicts.length;
  return (
    <Section
      title={`Compared with ${parentSlug}`}
      description={
        tables.length === 0
          ? "Same tables, same rows."
          : conflicts > 0
            ? `${plural(conflicts, "conflict")} to resolve before you can merge.`
            : "Can merge without conflicts."
      }
      actions={
        <Button variant="outline" size="sm" asChild>
          <a href="?tab=git-studio">{tables.length === 0 ? "Open Git for Data" : "Review changes"}</a>
        </Button>
      }
    >
      {tables.length > 0 ? (
        <ul className="flex flex-wrap gap-x-6 gap-y-2 px-4 py-3">
          {tables.slice(0, 8).map((table) => (
            <li key={table.name} className="flex items-center gap-2">
              <span className="font-mono text-xs">{table.name}</span>
              <ChangeCounts {...table} />
              {table.table || table.columns.length > 0 ? (
                <span className="text-xs text-muted-foreground">
                  {table.table === "added"
                    ? "new table"
                    : table.table === "removed"
                      ? "dropped"
                      : plural(table.columns.length, "column")}
                </span>
              ) : null}
            </li>
          ))}
          {tables.length > 8 ? (
            <li className="text-xs text-muted-foreground">and {tables.length - 8} more</li>
          ) : null}
        </ul>
      ) : null}
    </Section>
  );
}
