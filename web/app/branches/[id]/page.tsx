import { api, navigate, type PageProps } from "northstack";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { BranchHeader } from "@/components/velo/branch-header";
import { EventStream } from "@/components/velo/events";
import { MonitoringTab } from "@/components/velo/monitoring-tab";
import { OverviewTab } from "@/components/velo/overview-tab";
import { PanelBoundary, SkeletonRows } from "@/components/velo/panel-boundary";
import { RolesTab } from "@/components/velo/roles-tab";
import { SchemaDiffTab } from "@/components/velo/schema-diff-tab";
import { Page } from "@/components/velo/section";
import { SnapshotsTab } from "@/components/velo/snapshots-tab";
import { SqlTab } from "@/components/velo/sql-tab";
import { TablesTab } from "@/components/velo/tables-tab";

const TABS = [
  { id: "overview", label: "Overview" },
  { id: "sql", label: "SQL editor" },
  { id: "tables", label: "Tables" },
  { id: "monitoring", label: "Monitoring" },
  { id: "schema-diff", label: "Schema diff" },
  { id: "roles", label: "Roles & DBs" },
  { id: "snapshots", label: "Snapshots" },
  { id: "events", label: "Events" },
];

export default function BranchPage({ params, searchParams }: PageProps<{ id: string }>) {
  const view = api.branches.get.useQuery({ id: params.id });
  const tab = TABS.some((t) => t.id === searchParams.tab) ? searchParams.tab : "overview";

  return (
    <Page>
      <title>{`${view.branch.name} · Velo`}</title>
      <BranchHeader view={view} />
      <Tabs
        value={tab}
        onValueChange={(next) => navigate(`?tab=${next}`, { replace: true })}
        className="gap-6"
      >
        <div className="-mx-4 overflow-x-auto border-b px-4 pb-[5px] sm:-mx-6 sm:px-6 lg:mx-0 lg:px-0">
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
          <OverviewTab view={view} />
        </TabsContent>
        <TabsContent value="sql">
          <SqlTab view={view} />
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
            location={{ view: searchParams.view, database: searchParams.database }}
          />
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
          <SnapshotsTab view={view} />
        </TabsContent>
        <TabsContent value="events">
          <EventStream key={view.branch.id} scope={{ branchId: view.branch.id }} />
        </TabsContent>
      </Tabs>
    </Page>
  );
}
