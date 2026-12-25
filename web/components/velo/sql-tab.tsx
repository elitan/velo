import { useState, type KeyboardEvent } from "react";
import { PlayIcon } from "lucide-react";
import { api, type BranchView, type QueryResult } from "northstack";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { formatCount, plural } from "@/lib/format";
import { IS_MAC } from "@/lib/platform";
import { Ms } from "./latency";
import { PanelBoundary } from "./panel-boundary";
import { ResultGrid } from "./result-grid";
import { Section } from "./section";
import { statusLabel } from "./status";

const PRESETS = [
  {
    label: "Tables & sizes",
    sql: `SELECT n.nspname AS schema,
       c.relname AS table,
       pg_size_pretty(pg_total_relation_size(c.oid)) AS size,
       NULLIF(c.reltuples::bigint, -1) AS row_estimate
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
ORDER BY pg_total_relation_size(c.oid) DESC;`,
  },
  {
    label: "PG version & LSN",
    sql: `SELECT current_setting('server_version') AS version,
       pg_current_wal_lsn() AS wal_lsn,
       pg_postmaster_start_time() AS started_at;`,
  },
  {
    label: "Sample query",
    sql: `SELECT day::date,
       (random() * 100)::int AS signups,
       CASE WHEN extract(isodow FROM day) > 5 THEN NULL ELSE 'weekday' END AS kind
FROM generate_series(now() - interval '13 days', now(), interval '1 day') AS day
ORDER BY day DESC;`,
  },
  {
    label: "Create demo table",
    sql: `CREATE TABLE IF NOT EXISTS velo_demo (
  id serial PRIMARY KEY,
  note text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO velo_demo (note)
SELECT 'row ' || i FROM generate_series(1, 100) AS i;`,
  },
];

/** The server returns every row; rendering stops here to keep the page fast. */
const MAX_RENDERED_ROWS = 500;

// Unsent SQL survives switching tabs and branches until the page is reloaded.
const drafts = new Map<string, string>();

export function SqlTab({ view }: { view: BranchView }) {
  const { branch } = view;
  const [sql, setSql] = useState(drafts.get(branch.id) ?? PRESETS[0]?.sql ?? "");
  const [database, setDatabase] = useState<string>();
  const run = api.explorer.runSql.useMutation();
  const isRunning = branch.status === "running";
  const canRun = !run.isPending && sql.trim() !== "";

  function edit(next: string) {
    drafts.set(branch.id, next);
    setSql(next);
  }

  function execute(confirmProtectedWrite?: boolean) {
    if (canRun) {
      run.mutate({
        branchId: branch.id,
        database,
        sql,
        confirmProtectedWrite,
      });
    }
  }

  function onKeyDown(event: KeyboardEvent) {
    if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
      event.preventDefault();
      execute();
    }
  }

  return (
    <div className="flex flex-col gap-4">
      <Section>
        <div className="flex flex-wrap items-center gap-2 border-b px-3 py-2">
          {PRESETS.map((preset) => (
            <Button
              key={preset.label}
              variant="ghost"
              size="xs"
              className="text-muted-foreground"
              onClick={() => edit(preset.sql)}
            >
              {preset.label}
            </Button>
          ))}
        </div>
        <Textarea
          aria-label="SQL"
          value={sql}
          onChange={(event) => edit(event.target.value)}
          onKeyDown={onKeyDown}
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          placeholder="SELECT 1;"
          className="min-h-52 resize-y rounded-none border-0 bg-transparent px-4 py-3 font-mono text-[0.8125rem] leading-relaxed shadow-none focus-visible:ring-0 md:text-[0.8125rem] dark:bg-transparent"
        />
        <div className="flex flex-wrap items-center justify-between gap-3 border-t px-3 py-2">
          <div className="flex items-center gap-3 text-xs text-muted-foreground">
            {isRunning ? (
              <PanelBoundary fallback={<DatabaseLabel name={database} />} className="p-0">
                <DatabaseSelect branchId={branch.id} value={database} onChange={setDatabase} />
              </PanelBoundary>
            ) : (
              <>
                <DatabaseLabel name={database} />
                <span>{statusLabel(branch.status)}. Running a query wakes this branch.</span>
              </>
            )}
          </div>
          <Button size="sm" disabled={!canRun} onClick={() => execute()}>
            <PlayIcon />
            {run.isPending ? "Running…" : "Run"}
            <kbd className="font-sans text-xs opacity-60">{IS_MAC ? "⌘↵" : "Ctrl ↵"}</kbd>
          </Button>
        </div>
      </Section>

      <div aria-live="polite">
        {run.error ? (
          <div
            role="alert"
            className="rounded-lg border border-destructive/30 bg-destructive/10 px-4 py-3"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <p className="text-sm font-medium text-destructive">Query failed</p>
              {branch.protected &&
              run.error.message.toLowerCase().includes("confirm protected write") ? (
                <Button
                  size="xs"
                  variant="destructive"
                  disabled={!canRun}
                  onClick={() => execute(true)}
                >
                  Confirm &amp; run on protected branch
                </Button>
              ) : null}
            </div>
            <pre className="mt-1 font-mono text-xs leading-relaxed whitespace-pre-wrap text-foreground">
              {run.error.message}
            </pre>
          </div>
        ) : run.data ? (
          <QueryResultPanel result={run.data.result} />
        ) : null}
      </div>
    </div>
  );
}

function DatabaseLabel({ name = "postgres" }: { name?: string }) {
  return <span className="font-mono">{name}</span>;
}

function DatabaseSelect({
  branchId,
  value,
  onChange,
}: {
  branchId: string;
  value: string | undefined;
  onChange: (value: string) => void;
}) {
  const { databases, selectedDatabase } = api.explorer.metadata.useQuery({ branchId });
  return (
    <Select value={value ?? selectedDatabase} onValueChange={onChange}>
      <SelectTrigger size="sm" aria-label="Database" className="font-mono text-xs">
        <SelectValue />
      </SelectTrigger>
      <SelectContent position="popper">
        {databases.map((name) => (
          <SelectItem key={name} value={name} className="font-mono text-xs">
            {name}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

function QueryResultPanel({ result }: { result: QueryResult }) {
  const shown = result.rows.slice(0, MAX_RENDERED_ROWS);
  return (
    <Section>
      <p className="flex flex-wrap items-center gap-x-4 gap-y-1 border-b px-4 py-2.5 text-xs text-muted-foreground tabular-nums">
        <Ms value={result.duration_ms} className="text-sm text-live" />
        <span>{plural(result.row_count, "row")}</span>
        <span className="font-mono">{result.command}</span>
        {result.truncated ? (
          <span className="text-warn">
            Server truncated output at {formatCount(result.row_count)} rows to protect memory. Add a
            LIMIT to narrow it down.
          </span>
        ) : result.rows.length > shown.length ? (
          <span className="text-warn">
            Showing the first {formatCount(shown.length)}. Add a LIMIT to narrow it down.
          </span>
        ) : null}
      </p>
      {result.columns.length > 0 ? (
        <ResultGrid
          columns={result.columns.map((name) => ({ name }))}
          rows={shown}
          className="max-h-[32rem]"
        />
      ) : null}
      {result.rows.length === 0 ? (
        <p className="px-4 py-3 text-sm text-muted-foreground">Done. No rows returned.</p>
      ) : null}
    </Section>
  );
}
