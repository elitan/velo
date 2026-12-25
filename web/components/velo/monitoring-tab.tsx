import { api, navigate, type BranchView } from "northstack";
import { DatabasePicker } from "./database-picker";
import { LogsPanel } from "./logs-panel";
import { MetricsPanel } from "./metrics-panel";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { QUERY_STATS_LIMIT, QueryStatsPanel } from "./query-stats-panel";
import { Section } from "./section";
import { Segmented } from "./segmented";
import { LiveGate } from "./wake-gate";

const VIEWS = [
  { value: "metrics", label: "Live metrics" },
  { value: "queries", label: "Query performance" },
  { value: "logs", label: "Postgres logs" },
] as const;
type View = (typeof VIEWS)[number]["value"];

function goTo(view: View, database?: string) {
  const params = new URLSearchParams({ tab: "monitoring", view });
  if (database) params.set("database", database);
  navigate(`?${params}`, { replace: true });
}

export function MonitoringTab({
  view,
  location,
}: {
  view: BranchView;
  location: { view?: string; database?: string };
}) {
  const { id: branchId } = view.branch;
  const current = VIEWS.find((v) => v.value === location.view)?.value ?? "metrics";
  const database = location.database ?? "postgres";

  return (
    <div className="flex flex-col gap-4">
      <div className="flex min-h-9 flex-wrap items-center justify-between gap-2">
        <Segmented
          aria-label="Monitoring view"
          value={current}
          options={VIEWS}
          onChange={(next) => goTo(next, location.database)}
        />
        {current === "metrics" ? (
          <DatabasePicker view={view} value={database} onChange={(next) => goTo("metrics", next)} />
        ) : null}
      </div>

      {current === "metrics" ? (
        <LiveGate
          key={`${branchId}-${database}`}
          views={[view]}
          query={[api.observability.metrics, { branchId, database }]}
          reason="Live metrics are read from a running server. Its logs are readable either way."
          action="Wake and show metrics"
        >
          <PanelBoundary fallback={<PanelSkeleton />} className="rounded-lg border">
            <MetricsPanel view={view} database={database} />
          </PanelBoundary>
        </LiveGate>
      ) : null}

      {current === "queries" ? (
        <LiveGate
          key={branchId}
          views={[view]}
          query={[api.observability.queryStats, { branchId, limit: QUERY_STATS_LIMIT }]}
          reason="Query statistics are read from a running server. Its logs are readable either way."
          action="Wake and show queries"
        >
          <PanelBoundary fallback={<PanelSkeleton />} className="rounded-lg border">
            <QueryStatsPanel view={view} />
          </PanelBoundary>
        </LiveGate>
      ) : null}

      {current === "logs" ? <LogsPanel key={branchId} branchId={branchId} /> : null}
    </div>
  );
}

function PanelSkeleton() {
  return (
    <Section>
      <SkeletonRows rows={8} />
    </Section>
  );
}
