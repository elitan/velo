import { ChevronLeftIcon, ChevronRightIcon, TableIcon } from "lucide-react";
import { api, navigate, type BranchView, type TableInfo } from "northstack";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { formatBytes, formatCount } from "@/lib/format";
import { cn } from "@/lib/utils";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { ResultGrid } from "./result-grid";
import { Section } from "./section";
import { WakeGate } from "./wake-gate";

const PAGE_SIZE = 50;

export type TableLocation = {
  database?: string;
  schema?: string;
  table?: string;
  offset?: string;
};

/** Selection lives in the URL, so a table view can be reloaded and shared. */
function goTo(location: TableLocation) {
  const params = new URLSearchParams({ tab: "tables" });
  for (const [key, value] of Object.entries(location)) {
    if (value) params.set(key, value);
  }
  navigate(`?${params}`, { replace: true });
}

export function TablesTab({ view, location }: { view: BranchView; location: TableLocation }) {
  // Reading tables needs a live server. Asking first keeps a sleeping branch asleep.
  if (view.branch.status !== "running") {
    return (
      <WakeGate
        views={[view]}
        reason="Browsing tables needs a running server."
        action="Wake and browse"
      />
    );
  }
  return (
    <Section>
      <PanelBoundary key={view.branch.id} fallback={<SkeletonRows rows={8} />}>
        <TableBrowser branchId={view.branch.id} location={location} />
      </PanelBoundary>
    </Section>
  );
}

function TableBrowser({ branchId, location }: { branchId: string; location: TableLocation }) {
  const meta = api.explorer.metadata.useQuery({
    branchId,
    database: location.database,
    schema: location.schema,
  });
  const database = meta.selectedDatabase;
  const schema = meta.selectedSchema;
  const table = meta.tables.find((t) => t.name === location.table) ?? meta.tables[0];
  const offset = Math.max(0, Number.parseInt(location.offset ?? "0", 10) || 0);

  return (
    <div className="grid md:grid-cols-[15rem_minmax(0,1fr)]">
      <div className="flex min-w-0 flex-col border-b md:border-r md:border-b-0">
        <div className="grid grid-cols-2 gap-2 border-b p-2">
          <PickOne
            label="Database"
            value={database}
            options={meta.databases}
            onChange={(next) => goTo({ database: next })}
          />
          <PickOne
            label="Schema"
            value={schema}
            options={meta.schemas}
            onChange={(next) => goTo({ database, schema: next })}
          />
        </div>
        <ul className="flex max-h-48 flex-col gap-0.5 overflow-y-auto p-2 md:max-h-[36rem]">
          {meta.tables.map((t) => (
            <li key={t.name}>
              <TableButton
                table={t}
                isCurrent={t.name === table?.name}
                onSelect={() => goTo({ database, schema, table: t.name })}
              />
            </li>
          ))}
        </ul>
      </div>
      {table ? (
        <PanelBoundary
          key={`${database}.${schema}.${table.name}`}
          fallback={<SkeletonRows rows={8} />}
        >
          <TableRows
            branchId={branchId}
            database={database}
            schema={schema}
            table={table.name}
            offset={offset}
          />
        </PanelBoundary>
      ) : (
        <div className="p-6">
          <h2 className="text-sm font-medium">No tables in {schema}</h2>
          <p className="mt-1 mb-3 text-sm text-muted-foreground">
            Create one in the SQL editor, or pick another schema.
          </p>
          <Button variant="outline" size="sm" asChild>
            <a href="?tab=sql">Open SQL editor</a>
          </Button>
        </div>
      )}
    </div>
  );
}

function PickOne({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: string;
  options: string[];
  onChange: (value: string) => void;
}) {
  return (
    <Select value={value} onValueChange={onChange}>
      <SelectTrigger size="sm" aria-label={label} title={label} className="w-full min-w-0 px-2 text-xs">
        <SelectValue />
      </SelectTrigger>
      <SelectContent position="popper">
        {options.map((option) => (
          <SelectItem key={option} value={option} className="text-xs">
            {option}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

function TableButton({
  table,
  isCurrent,
  onSelect,
}: {
  table: TableInfo;
  isCurrent: boolean;
  onSelect: () => void;
}) {
  return (
    <Button
      variant="ghost"
      size="sm"
      aria-current={isCurrent ? "true" : undefined}
      onClick={onSelect}
      className={cn(
        "w-full justify-start gap-2 px-2 font-normal text-muted-foreground",
        isCurrent && "bg-accent text-foreground dark:hover:bg-accent",
      )}
    >
      <TableIcon className="size-3.5 opacity-60" />
      <span className="truncate" title={table.name}>
        {table.name}
      </span>
      <span className="ml-auto flex shrink-0 gap-2 text-xs text-muted-foreground tabular-nums">
        {table.row_estimate > 0 ? (
          <span title="Estimated rows">~{formatCount(table.row_estimate)}</span>
        ) : null}
        <span title="Total size, indexes included">{formatBytes(table.total_bytes)}</span>
      </span>
    </Button>
  );
}

function TableRows({
  branchId,
  database,
  schema,
  table,
  offset,
}: {
  branchId: string;
  database: string;
  schema: string;
  table: string;
  offset: number;
}) {
  const page = api.explorer.rows.useQuery({
    branchId,
    database,
    schema,
    table,
    offset,
    limit: PAGE_SIZE,
  });
  const count = page.rows.length;

  function turnTo(nextOffset: number) {
    goTo({ database, schema, table, offset: nextOffset > 0 ? String(nextOffset) : undefined });
  }

  return (
    <div className="flex min-w-0 flex-col">
      <div className="flex min-h-[49px] flex-wrap items-center justify-between gap-2 border-b px-4 py-2">
        <p className="flex items-baseline gap-3 text-xs text-muted-foreground tabular-nums">
          <span className="font-mono text-foreground">{table}</span>
          {count > 0 ? (
            <span>
              Rows {formatCount(offset + 1)}–{formatCount(offset + count)}
            </span>
          ) : null}
          <Ms value={page.elapsed_ms} />
        </p>
        <div className="flex gap-1">
          <Button
            variant="outline"
            size="icon-sm"
            aria-label="Previous page"
            disabled={offset === 0}
            onClick={() => turnTo(Math.max(0, offset - PAGE_SIZE))}
          >
            <ChevronLeftIcon />
          </Button>
          <Button
            variant="outline"
            size="icon-sm"
            aria-label="Next page"
            disabled={count < PAGE_SIZE}
            onClick={() => turnTo(offset + PAGE_SIZE)}
          >
            <ChevronRightIcon />
          </Button>
        </div>
      </div>
      <ResultGrid
        columns={page.columns.map((c) => ({ name: c.name, detail: c.data_type }))}
        rows={page.rows}
        rowIds={page.row_ids}
        className="max-h-[36rem]"
      />
      {count === 0 ? (
        <p className="px-4 py-3 text-sm text-muted-foreground">
          {offset > 0 ? "No more rows." : "This table is empty."}
        </p>
      ) : null}
    </div>
  );
}
