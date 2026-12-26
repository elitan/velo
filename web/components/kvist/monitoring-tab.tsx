import type { ReactNode } from "react";
import { navigate, type BranchView } from "northstack";
import { LogsPanel } from "./logs-panel";
import { MetricsPanel } from "./metrics-panel";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { QueryStatsPanel } from "./query-stats-panel";
import { Section } from "./section";
import { Segmented } from "./segmented";
import { SessionsPanel } from "./sessions-panel";

const VIEWS = [
  { value: "metrics", label: "Metrics" },
  { value: "sessions", label: "Sessions" },
  { value: "queries", label: "Top queries" },
  { value: "logs", label: "Slow & failed" },
] as const;
type View = (typeof VIEWS)[number]["value"];

/** The server keeps these numbers itself, so nothing here connects to the branch or wakes it. */
export function MonitoringTab({
  view,
  location,
}: {
  view: BranchView;
  location: { view?: string; sort?: string };
}) {
  const { id: branchId } = view.branch;
  const current = VIEWS.find((v) => v.value === location.view)?.value ?? "metrics";
  const panels: Record<View, ReactNode> = {
    metrics: <MetricsPanel view={view} />,
    sessions: <SessionsPanel view={view} />,
    queries: <QueryStatsPanel view={view} sort={location.sort} />,
    logs: <LogsPanel view={view} />,
  };

  return (
    <div className="flex flex-col gap-4">
      <Segmented
        aria-label="Monitoring view"
        value={current}
        options={VIEWS}
        onChange={(next: View) => navigate(`?tab=monitoring&view=${next}`, { replace: true })}
      />
      <PanelBoundary
        key={`${branchId}-${current}`}
        fallback={
          <Section>
            <SkeletonRows rows={8} />
          </Section>
        }
        className="rounded-lg border"
      >
        {panels[current]}
      </PanelBoundary>
    </div>
  );
}
