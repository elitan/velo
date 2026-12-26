import { useEffect, useRef } from "react";
import { api, navigate, type PageProps } from "northstack";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { BranchHeader } from "@/components/kvist/branch-header";
import { EventStream } from "@/components/kvist/events";
import { GitStudioTab } from "@/components/kvist/git-studio-tab";
import { MonitoringTab } from "@/components/kvist/monitoring-tab";
import { OverviewTab } from "@/components/kvist/overview-tab";
import { PanelBoundary, SkeletonRows } from "@/components/kvist/panel-boundary";
import { RolesTab } from "@/components/kvist/roles-tab";
import { SchemaDiffTab } from "@/components/kvist/schema-diff-tab";
import { Page } from "@/components/kvist/section";
import { SnapshotsTab } from "@/components/kvist/snapshots-tab";
import { SqlTab } from "@/components/kvist/sql-tab";
import { TablesTab } from "@/components/kvist/tables-tab";

// Work with the data, compare it, then run it.
const TABS = [
  { id: "overview", label: "Overview" },
  { id: "sql", label: "SQL editor" },
  { id: "tables", label: "Tables" },
  { id: "git-studio", label: "Git for Data" },
  { id: "schema-diff", label: "Schema diff" },
  { id: "snapshots", label: "Snapshots" },
  { id: "monitoring", label: "Monitoring" },
  { id: "roles", label: "Roles & DBs" },
  { id: "events", label: "Events" },
];

// Each tab keeps its place, such as the open table, until the page is reloaded.
const places = new Map<string, string>();

export default function BranchPage({ params, searchParams }: PageProps<{ id: string }>) {
  const view = api.branches.get.useQuery({ id: params.id });
  const tab = TABS.some((t) => t.id === searchParams.tab) ? searchParams.tab : "overview";
  const tabBar = useRef<HTMLDivElement>(null);

  useEffect(
    function revealTab() {
      // On a small screen the tab from the link can be scrolled out of sight.
      const bar = tabBar.current;
      const active = bar?.querySelector<HTMLElement>("[aria-selected=true]");
      if (bar && active) {
        bar.scrollTo({ left: active.offsetLeft - (bar.clientWidth - active.offsetWidth) / 2 });
      }
    },
    [tab],
  );

  function switchTo(next: string) {
    // Ask the URL, not `tab`: the page can still be rendering the last switch.
    const from = new URLSearchParams(location.search).get("tab") ?? "overview";
    // A click reports twice, once for the press and once for the focus.
    if (next === from) return;
    places.set(`${params.id} ${from}`, location.search);
    navigate(places.get(`${params.id} ${next}`) || `?tab=${next}`, { replace: true });
  }

  return (
    <Page>
      <title>{`${view.branch.name} · Kvist`}</title>
      <BranchHeader view={view} />
      <Tabs
        value={tab}
        onValueChange={switchTo}
        className="gap-6"
      >
        <div
          ref={tabBar}
          className="sticky top-14 z-20 -mx-4 overflow-x-auto border-b bg-background px-4 pb-[5px] sm:-mx-6 sm:px-6 lg:top-0 lg:mx-0 lg:px-0"
        >
          <TabsList variant="line" className="gap-4">
            {TABS.map(({ id, label }) => (
              <TabsTrigger key={id} value={id} className="px-0.5">
                {label}
                {id === "snapshots" && view.snapshotCount > 0 ? (
                  <span className="text-xs text-muted-foreground tabular-nums">
                    {view.snapshotCount}
                  </span>
                ) : null}
              </TabsTrigger>
            ))}
          </TabsList>
        </div>
        <TabsContent value="overview">
          {/* Keyed, so nothing carries over to the next branch: a revealed password, a typed name. */}
          <OverviewTab key={view.branch.id} view={view} />
        </TabsContent>
        <TabsContent value="sql">
          <SqlTab key={view.branch.id} view={view} />
        </TabsContent>
        <TabsContent value="tables">
          <TablesTab
            view={view}
            location={{
              database: searchParams.database,
              schema: searchParams.schema,
              table: searchParams.table,
              offset: searchParams.offset,
            }}
          />
        </TabsContent>
        <TabsContent value="monitoring">
          <MonitoringTab
            view={view}
            location={{ view: searchParams.view, sort: searchParams.sort }}
          />
        </TabsContent>
        <TabsContent value="git-studio">
          <GitStudioTab view={view} location={{ into: searchParams.into }} />
        </TabsContent>
        <TabsContent value="schema-diff">
          <PanelBoundary fallback={<SkeletonRows rows={6} />}>
            <SchemaDiffTab
              view={view}
              location={{ base: searchParams.base, database: searchParams.database }}
            />
          </PanelBoundary>
        </TabsContent>
        <TabsContent value="roles">
          <RolesTab key={view.branch.id} view={view} />
        </TabsContent>
        <TabsContent value="snapshots">
          <SnapshotsTab key={view.branch.id} view={view} />
        </TabsContent>
        <TabsContent value="events">
          <EventStream key={view.branch.id} scope={{ branchId: view.branch.id }} />
        </TabsContent>
      </Tabs>
    </Page>
  );
}
