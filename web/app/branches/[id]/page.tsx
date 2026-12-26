import { useEffect, useRef } from "react";
import { api, navigate, type PageProps } from "northstack";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { BranchHeader } from "@/components/kvist/branch-header";
import { DiffTab } from "@/components/kvist/diff-tab";
import { EventStream } from "@/components/kvist/events";
import { HistoryTab } from "@/components/kvist/history-tab";
import { MonitoringTab } from "@/components/kvist/monitoring-tab";
import { OverviewTab } from "@/components/kvist/overview-tab";
import { RolesTab } from "@/components/kvist/roles-tab";
import { Page } from "@/components/kvist/section";
import { SnapshotsTab } from "@/components/kvist/snapshots-tab";
import { SqlTab } from "@/components/kvist/sql-tab";
import { TablesTab } from "@/components/kvist/tables-tab";
import { BRANCH_TABS, branchTab } from "@/lib/branch-tabs";

// Each tab keeps its place, such as the open table, until the page is reloaded.
const places = new Map<string, string>();

export default function BranchPage({ params, searchParams }: PageProps<{ id: string }>) {
  const view = api.branches.get.useQuery({ id: params.id });
  const tab = branchTab(searchParams.tab);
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
    const from = branchTab(new URLSearchParams(location.search).get("tab"));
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
            {BRANCH_TABS.map(({ id, label }) => (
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
        <TabsContent value="diff">
          <DiffTab
            view={view}
            location={{
              // Links from before the two diffs shared a tab say `into`.
              base: searchParams.base ?? searchParams.into,
              database: searchParams.database,
            }}
          />
        </TabsContent>
        <TabsContent value="history">
          <HistoryTab view={view} />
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
