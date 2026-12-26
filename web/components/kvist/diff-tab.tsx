import { useMemo, type ReactNode } from "react";
import { ArrowLeftRightIcon } from "lucide-react";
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
import { ChangeCounts, TableDiffs } from "./data-diff";
import { DatabasePicker } from "./database-picker";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { ResetButton } from "./reset-button";
import { SchemaDiff } from "./schema-diff";
import { Section } from "./section";
import { StatusDot } from "./status";
import { useAllBranches } from "./use-active-project";
import { useDiffSync, useIsNativeEngine } from "./use-native-engine";

type Location = { base?: string; database?: string };

function diffSearch({ base, database }: Location): string {
  const params = new URLSearchParams({ tab: "diff" });
  if (base) params.set("base", base);
  if (database) params.set("database", database);
  return `?${params}`;
}

function goTo(location: Location) {
  navigate(diffSearch(location), { replace: true });
}

/** What this branch changed next to another one: `+` is new here, `-` is only in the other. */
export function DiffTab({ view, location }: { view: BranchView; location: Location }) {
  const { branch } = view;
  const isNative = useIsNativeEngine();
  const others = useAllBranches().filter(
    (b) => b.branch.projectId === branch.projectId && b.branch.id !== branch.id,
  );
  const base =
    others.find((b) => b.branch.id === location.base) ??
    others.find((b) => b.branch.id === branch.parentBranchId) ??
    others.find((b) => b.branch.isRoot) ??
    others[0];
  const database = location.database ?? "postgres";

  if (!base) {
    return (
      <Section>
        <div className="p-6">
          <h2 className="text-sm font-medium">Nothing to compare with yet</h2>
          <p className="mt-1 max-w-prose text-sm text-muted-foreground">
            {branch.slug} is the only branch in this project. Branch from it, change something, and
            see the difference here.
          </p>
        </div>
      </Section>
    );
  }

  const pair = `${base.branch.id}-${branch.id}`;
  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2 text-sm">
          <span className="truncate font-medium">{branch.name}</span>
          <span className="text-muted-foreground">compared with</span>
          <Select
            value={base.branch.id}
            onValueChange={(id) => goTo({ base: id, database: location.database })}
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
          <Button variant="ghost" size="icon-sm" className="text-muted-foreground" asChild>
            <a
              href={`/branches/${base.branch.id}${diffSearch({ base: branch.id, database: location.database })}`}
              aria-label={`Swap sides: compare ${base.branch.name} with ${branch.name}`}
              title="Swap sides"
            >
              <ArrowLeftRightIcon />
            </a>
          </Button>
        </div>
        {base.branch.id === branch.parentBranchId ? <ResetButton view={view} /> : null}
      </div>

      <DiffPart
        title="Schema"
        actions={
          <DatabasePicker
            view={view}
            value={database}
            onChange={(next) => goTo({ base: location.base, database: next })}
          />
        }
      >
        <SchemaDiff key={`${pair}-${database}`} base={base} target={view} database={database} />
      </DiffPart>

      <DiffPart title="Data">
        <Section>
          {isNative ? (
            <PanelBoundary key={pair} fallback={<SkeletonRows rows={6} />}>
              <DataChanges source={view} target={base} />
            </PanelBoundary>
          ) : (
            <p className="p-6 text-sm text-muted-foreground">
              Comparing rows needs the KvistDB engine, which this server does not use.
            </p>
          )}
        </Section>
      </DiffPart>
    </div>
  );
}

function DiffPart({
  title,
  actions,
  children,
}: {
  title: string;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="flex min-w-0 flex-col gap-2">
      <div className="flex min-h-8 items-center justify-between gap-4">
        <h2 className="text-sm font-medium">{title}</h2>
        {actions}
      </div>
      {children}
    </section>
  );
}

function DataChanges({ source, target }: { source: BranchView; target: BranchListItem }) {
  // Writes from any client change the diff.
  useDiffSync(source.branch.projectId, source.branch, target.branch);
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
        <h3 className="text-sm font-medium">No data differences</h3>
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
      <p className="flex flex-wrap items-center gap-x-3 border-b px-4 py-3 text-sm">
        {plural(tables.length, "table")} differ{tables.length === 1 ? "s" : ""}
        <ChangeCounts added={sum("added")} removed={sum("removed")} modified={sum("modified")} />
        <span className="text-xs text-muted-foreground">
          Compared in <Ms value={diff.durationMs} />
        </span>
      </p>
      <TableDiffs tables={tables} diff={diff} />
    </>
  );
}
