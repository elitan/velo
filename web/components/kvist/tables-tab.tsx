import { useState, type CSSProperties } from "react";
import { ChevronLeftIcon, ChevronRightIcon, SearchIcon, SquareTerminalIcon, TableIcon } from "lucide-react";
import { api, navigate, useRealtime, type BranchView, type TableInfo } from "northstack";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { formatBytes, formatCount } from "@/lib/format";
import { quoteIdent } from "@/lib/sql";
import { cn } from "@/lib/utils";
import { Ms } from "./latency";
import { LiveBadge } from "./live-badge";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { ResultGrid } from "./result-grid";
import { matches } from "./search-list";
import { draftSql } from "./sql-session";
import { useFillViewport } from "./stream";
import { useIsNativeEngine } from "./use-native-engine";
import { WakeGate } from "./wake-gate";

const PAGE_SIZE = 50;
/** Fewer tables than this are quicker to scan than to filter. */
const FILTER_FROM = 8;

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
  return <TablesPanel view={view} location={location} />;
}

function TablesPanel({ view, location }: { view: BranchView; location: TableLocation }) {
  const { ref, height } = useFillViewport<HTMLElement>();
  return (
    <section
      ref={ref}
      style={{ "--fill": height ? `${height}px` : undefined } as CSSProperties}
      className="flex min-w-0 flex-col overflow-hidden rounded-lg border bg-card md:h-(--fill)"
    >
      <PanelBoundary key={view.branch.id} fallback={<SkeletonRows rows={8} />}>
        <TableBrowser branchId={view.branch.id} location={location} />
      </PanelBoundary>
    </section>
  );
}

function TableBrowser({
  branchId,
  location,
}: {
  branchId: string;
  location: TableLocation;
}) {
  const [filter, setFilter] = useState("");
  const meta = api.explorer.metadata.useQuery({
    branchId,
    database: location.database,
    schema: location.schema,
  });
  const database = meta.selectedDatabase;
  const schema = meta.selectedSchema;
  const table = meta.tables.find((t) => t.name === location.table) ?? meta.tables[0];
  const listed = meta.tables.filter((t) => matches(filter.trim(), t.name));
  const offset = Math.max(0, Number.parseInt(location.offset ?? "0", 10) || 0);

  return (
    <div className="grid min-h-0 flex-1 md:grid-cols-[16rem_minmax(0,1fr)]">
      <div className="flex min-h-0 min-w-0 flex-col border-b md:border-r md:border-b-0">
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
        {meta.tables.length >= FILTER_FROM ? (
          <div className="relative border-b">
            <SearchIcon
              aria-hidden="true"
              className="pointer-events-none absolute top-1/2 left-4 size-3.5 -translate-y-1/2 text-muted-foreground"
            />
            <Input
              type="search"
              aria-label="Filter tables"
              placeholder={`Filter ${formatCount(meta.tables.length)} tables`}
              autoComplete="off"
              spellCheck={false}
              value={filter}
              onChange={(event) => setFilter(event.target.value)}
              className="h-9 rounded-none border-0 bg-transparent pl-9 shadow-none focus-visible:ring-2 focus-visible:ring-inset md:text-xs dark:bg-transparent"
            />
          </div>
        ) : null}
        <ul className="flex max-h-48 min-h-0 flex-col gap-0.5 overflow-y-auto p-2 md:max-h-none">
          {listed.length === 0 && meta.tables.length > 0 ? (
            <li className="px-2 py-1.5 text-xs text-muted-foreground">No table matches.</li>
          ) : null}
          {listed.map((t) => (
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
            estimate={table.row_estimate}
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
  estimate,
  offset,
}: {
  branchId: string;
  database: string;
  schema: string;
  table: string;
  /** The planner's guess, not a count. */
  estimate: number;
  offset: number;
}) {
  // KvistDB announces every commit, whoever makes it. Postgres only tells us about our own.
  const isNative = useIsNativeEngine();
  const isLive = useRealtime("kvist.commit", () => {}) === "open" && isNative;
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

  function openInEditor() {
    const name = [...(schema === "public" ? [] : [schema]), table].map(quoteIdent).join(".");
    draftSql(branchId, `SELECT *\nFROM ${name}\nLIMIT 100;`, database);
    navigate("?tab=sql");
  }

  return (
    <div className="flex min-h-0 min-w-0 flex-col">
      <div className="flex min-h-[49px] flex-wrap items-center justify-between gap-2 border-b px-4 py-2">
        <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground tabular-nums">
          <h2 className="font-mono text-[0.8125rem] font-medium text-foreground">{table}</h2>
          {count > 0 ? (
            <span>
              {formatCount(offset + 1)}–{formatCount(offset + count)}
              {/* An estimate below what's on screen would only confuse. */}
              {estimate > offset + count ? ` of ~${formatCount(estimate)}` : ""}
            </span>
          ) : null}
          <Ms value={page.elapsed_ms} />
          {isLive ? <LiveBadge title="Updates after every commit on this branch" /> : null}
        </div>
        <div className="flex gap-1">
          <Button variant="outline" size="sm" className="mr-1" onClick={openInEditor}>
            <SquareTerminalIcon />
            Query
          </Button>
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
        offset={offset}
        className="max-h-[70dvh] min-h-0 md:max-h-none"
      />
      {count === 0 ? (
        <p className="px-4 py-3 text-sm text-muted-foreground">
          {offset > 0 ? "No more rows." : "This table is empty."}
        </p>
      ) : null}
    </div>
  );
}
