import { useMemo, useRef, useState, type CSSProperties } from "react";
import { ChevronDownIcon, HistoryIcon, PlayIcon, RadioIcon } from "lucide-react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import {
  api,
  call,
  refresh as refetchPage,
  RpcClientError,
  type BranchView,
  type QueryResult,
  type RunSqlInput,
  type RunSqlOutput,
} from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { historyOf } from "@/lib/commit-graph";
import { refetchInTurn } from "@/lib/commit-refetch";
import { formatCount, plural } from "@/lib/format";
import { IS_MAC } from "@/lib/platform";
import { isReadOnly, toCsv } from "@/lib/sql";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { Ms } from "./latency";
import { LiveBadge } from "./live-badge";
import { PanelBoundary } from "./panel-boundary";
import { ResultGrid } from "./result-grid";
import { SqlEditor } from "./sql-editor";
import { remember, sqlSession, type SqlOutput, type SqlRequest } from "./sql-session";
import { statusLabel } from "./status";
import { useFillViewport } from "./stream";
import { useCommits, useIsNativeEngine, useSettledCommits } from "./use-native-engine";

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
    sql: `CREATE TABLE IF NOT EXISTS kvist_demo (
  id serial PRIMARY KEY,
  note text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO kvist_demo (note)
SELECT 'row ' || i FROM generate_series(1, 100) AS i;`,
  },
];

/** The server returns more rows than this; rendering stops here to keep the page fast. */
const MAX_RENDERED_ROWS = 500;

export function SqlTab({ view }: { view: BranchView }) {
  const { branch } = view;
  const session = sqlSession(branch.id);
  const { ref, height } = useFillViewport<HTMLElement>();
  const queryClient = useQueryClient();
  const canGoLive = useIsNativeEngine();
  const [sql, setSql] = useState(session.sql ?? PRESETS[0]?.sql ?? "");
  const [database, setDatabase] = useState(session.database);
  const [asOfCommit, setAsOfCommit] = useState<number | undefined>(undefined);
  const [output, setOutput] = useState(session.output);
  // The exact query being followed. Editing the text doesn't change it; running does.
  const [live, setLive] = useState<SqlRequest | null>(null);
  const [updates, setUpdates] = useState(0);
  const inFlight = useRef<Promise<unknown>>(undefined);
  // Read after waiting for a query, when live may have been turned on or off.
  const liveNow = useRef(live);
  liveNow.current = live;

  function show(next: SqlOutput) {
    session.output = next;
    setOutput(next);
  }

  // Not `api.explorer.runSql.useMutation`: that refetches every query on the page
  // after each run and stays pending until all of them have answered.
  const run = useMutation<RunSqlOutput, RpcClientError, RunSqlInput>({
    mutationFn: (input) => call("explorer.runSql", input),
    onSuccess: ({ result }, { sql, database, asOfCommit }) => {
      show({ request: { sql, database, asOfCommit }, result });
      // A write can change anything on the page, and a query wakes a sleeping branch.
      // A read that calls a writing function is covered by the commit it makes.
      if (!isReadOnly(sql) || branch.status !== "running") void refetchPage();
      // Statistics and logs do record reads. They aren't on this tab, so only mark them.
      else void queryClient.invalidateQueries({ queryKey: ["observability"], refetchType: "none" });
    },
  });

  /** Resolves when the query has finished, whether it worked or not. */
  function send(request: SqlRequest): Promise<unknown> {
    const done = run
      .mutateAsync(
        { branchId: branch.id, ...request },
        {
          onError: (error) => {
            // The server refuses to change a protected branch until the user agrees to it.
            const isRefused = error instanceof RpcClientError && error.code === "FORBIDDEN";
            show({ request, error: error.message, isRefused });
          },
        },
      )
      .catch(() => {});
    inFlight.current = done;
    return done;
  }

  useCommits({ projectId: branch.projectId, slugs: [branch.slug] }, async () => {
    if (!liveNow.current) return;
    // A query that is still running may have read before this commit.
    await inFlight.current;
    if (!liveNow.current) return;
    setUpdates((n) => n + 1);
    await send(liveNow.current);
  });

  function edit(next: string) {
    session.sql = next;
    setSql(next);
  }

  /** Swaps in another query. The old one is one click away. */
  function replaceWith(next: string) {
    const previous = sql;
    edit(next);
    const isUnsaved =
      previous.trim() !== "" &&
      previous !== next &&
      !PRESETS.some((preset) => preset.sql === previous) &&
      !session.history.includes(previous);
    if (isUnsaved) {
      toast("Replaced your query", { action: { label: "Undo", onClick: () => edit(previous) } });
    }
  }

  function execute(selection = "", overrideCommit?: number | null) {
    const text = selection.trim() ? selection : sql;
    if (run.isPending || !text.trim()) return;
    // `null` explicitly means HEAD (live); `undefined` means use current `asOfCommit` state.
    const commitPin = overrideCommit === undefined ? asOfCommit : (overrideCommit ?? undefined);
    const request: SqlRequest = { sql: text, database, asOfCommit: commitPin };
    remember(branch.id, text);
    if (live) {
      setLive(isReadOnly(text) && commitPin === undefined ? request : null);
      setUpdates(0);
    }
    void send(request);
  }

  function changeCommit(nextCommit: number | undefined) {
    setAsOfCommit(nextCommit);
    if (nextCommit !== undefined) {
      setLive(null);
    }
    if (!run.isPending && sql.trim() && isReadOnly(sql)) {
      execute("", nextCommit ?? null);
    }
  }

  function toggleLive() {
    if (live) {
      setLive(null);
      return;
    }
    setAsOfCommit(undefined);
    const request: SqlRequest = { sql, database };
    remember(branch.id, sql);
    setLive(request);
    setUpdates(0);
    void send(request);
  }

  const isEmpty = sql.trim() === "";
  const isReadable = isReadOnly(sql);

  return (
    <section
      ref={ref}
      style={{ "--fill": height ? `${height}px` : undefined } as CSSProperties}
      className="flex min-w-0 flex-col overflow-hidden rounded-lg border bg-card md:h-(--fill)"
    >
      <SqlEditor
        value={sql}
        onChange={edit}
        onRun={execute}
        className="max-h-[50dvh] min-h-36 shrink-0 md:max-h-[45%]"
      />
      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-y bg-muted/30 px-3 py-2">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-2 text-xs text-muted-foreground">
          {branch.status === "running" ? (
            <PanelBoundary fallback={<DatabaseLabel name={database} />} className="p-0">
              <DatabaseSelect
                branchId={branch.id}
                value={database}
                onChange={(next) => {
                  session.database = next;
                  setDatabase(next);
                }}
              />
            </PanelBoundary>
          ) : (
            <DatabaseLabel name={database} />
          )}
          <QueryMenu history={session.history} onPick={replaceWith} />
          {canGoLive && branch.status === "running" ? (
            <PanelBoundary fallback={null} className="p-0">
              <CommitPinSelect
                projectId={branch.projectId}
                branchSlug={branch.slug}
                value={asOfCommit}
                onChange={changeCommit}
              />
            </PanelBoundary>
          ) : null}
          {branch.status === "running" ? null : (
            <span>{statusLabel(branch.status)}. Running a query wakes this branch.</span>
          )}
        </div>
        <div className="ml-auto flex items-center gap-2">
          {canGoLive ? (
            <Button
              variant="outline"
              size="sm"
              aria-pressed={live !== null}
              disabled={live === null && (isEmpty || !isReadable || run.isPending)}
              title={
                live
                  ? "Stop updating"
                  : isReadable
                    ? `Run now, and again after every commit on ${branch.slug}`
                    : "Only a single query that reads can stay live"
              }
              onClick={toggleLive}
              className={cn(
                "disabled:pointer-events-auto disabled:cursor-not-allowed",
                live && "border-live/40 text-live hover:text-live dark:border-live/40",
              )}
            >
              <RadioIcon />
              {live ? "Stop live" : "Run live"}
            </Button>
          ) : null}
          <Button size="sm" disabled={isEmpty || run.isPending} onClick={() => execute()}>
            <PlayIcon />
            Run
            <kbd className="hidden font-sans text-xs opacity-60 sm:inline">{IS_MAC ? "⌘↵" : "Ctrl ↵"}</kbd>
          </Button>
        </div>
      </div>
      <div
        aria-busy={run.isPending}
        className={cn(
          "flex min-h-40 min-w-0 flex-1 flex-col transition-opacity",
          // Waits a little, so fast queries don't flicker.
          run.isPending && !live && "opacity-50 delay-200",
        )}
      >
        {output ? (
          <Output
            output={output}
            isOther={!sql.includes(output.request.sql)}
            live={live !== null}
            updates={updates}
            onConfirm={
              "error" in output && output.isRefused
                ? () => send({ ...output.request, confirmProtectedWrite: true })
                : undefined
            }
            isPending={run.isPending}
          />
        ) : (
          <p className="m-auto px-4 py-8 text-center text-sm text-muted-foreground">
            {run.isPending ? "Running…" : "Results show up here. Select part of the text to run only that."}
          </p>
        )}
      </div>
    </section>
  );
}

function QueryMenu({ history, onPick }: { history: string[]; onPick: (sql: string) => void }) {
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="sm" className="text-xs text-muted-foreground">
          Queries
          <ChevronDownIcon className="size-3.5" />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-80 max-w-[calc(100vw-2rem)]">
        {history.length > 0 ? (
          <>
            <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">
              Recent on this branch
            </DropdownMenuLabel>
            {history.map((sql) => (
              <DropdownMenuItem key={sql} onSelect={() => onPick(sql)}>
                <span className="truncate font-mono text-xs">{sql.replace(/\s+/g, " ").trim()}</span>
              </DropdownMenuItem>
            ))}
            <DropdownMenuSeparator />
          </>
        ) : null}
        <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">
          Examples
        </DropdownMenuLabel>
        {PRESETS.map((preset) => (
          <DropdownMenuItem key={preset.label} onSelect={() => onPick(preset.sql)}>
            {preset.label}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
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

function CommitPinSelect({
  projectId,
  branchSlug,
  value,
  onChange,
}: {
  projectId: string;
  branchSlug: string;
  value: number | undefined;
  onChange: (commitId: number | undefined) => void;
}) {
  const queryClient = useQueryClient();
  const { commits } = api.branches.commitDag.useQuery({ projectId });
  useSettledCommits({ projectId, slugs: [branchSlug] }, () =>
    refetchInTurn(queryClient, { queryKey: ["branches", "commitDag"] }),
  );
  const branchCommits = useMemo(() => {
    const ids = historyOf(commits, branchSlug);
    return commits.filter((c) => ids.has(c.id)).slice(0, 30);
  }, [commits, branchSlug]);

  if (branchCommits.length === 0) return null;

  return (
    <Select
      value={value === undefined ? "latest" : String(value)}
      onValueChange={(v) => onChange(v === "latest" ? undefined : Number(v))}
    >
      <SelectTrigger
        size="sm"
        aria-label="Time-travel commit"
        className={cn(
          "font-mono text-xs",
          value !== undefined && "border-amber-500/50 text-amber-600 dark:text-amber-400",
        )}
      >
        <HistoryIcon className="mr-1 size-3.5 shrink-0" />
        <SelectValue />
      </SelectTrigger>
      <SelectContent position="popper" className="max-h-72">
        <SelectItem value="latest" className="font-mono text-xs">
          HEAD (live)
        </SelectItem>
        {branchCommits.map((c) => (
          <SelectItem key={c.id} value={String(c.id)} className="font-mono text-xs">
            #{c.id} · {c.message.slice(0, 32)}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

type OutputProps = {
  output: SqlOutput;
  /** The editor has moved on to another query. */
  isOther: boolean;
  live: boolean;
  updates: number;
  /** Runs the refused query after all. Only given when that can help. */
  onConfirm?: () => void;
  isPending: boolean;
};

function Output({ output, isOther, live, updates, onConfirm, isPending }: OutputProps) {
  if ("error" in output) {
    return (
      <div role="alert" className="min-h-0 overflow-auto border-l-2 border-destructive px-4 py-3">
        <p className="text-sm font-medium text-destructive">Query failed</p>
        <pre className="mt-1 font-mono text-xs leading-relaxed whitespace-pre-wrap">
          {output.error}
        </pre>
        {onConfirm ? (
          <Button
            variant="outline"
            size="sm"
            className="mt-3"
            disabled={isPending}
            title={output.request.sql}
            onClick={onConfirm}
          >
            Run on the protected branch
          </Button>
        ) : null}
      </div>
    );
  }
  return (
    <Result
      result={output.result}
      source={isOther ? output.request.sql : undefined}
      live={live}
      updates={updates}
    />
  );
}

function Result({
  result,
  source,
  live,
  updates,
}: {
  result: QueryResult;
  /** The query behind this result, when it is no longer in the editor. */
  source?: string;
  live: boolean;
  updates: number;
}) {
  const shown = result.rows.slice(0, MAX_RENDERED_ROWS);
  const hasColumns = result.columns.length > 0;
  return (
    <>
      <div className="flex min-h-11 shrink-0 flex-wrap items-center gap-x-4 gap-y-1 border-b py-1.5 pr-3 pl-4 text-xs text-muted-foreground tabular-nums">
        {/* Announced on its own, so a screen reader doesn't read out the whole grid. */}
        <p role="status" className="flex flex-wrap items-center gap-x-4 gap-y-1">
          <span className="text-foreground">
            {result.truncated ? "First " : ""}
            {hasColumns ? plural(result.row_count, "row") : result.command}
          </span>
          <Ms value={result.duration_ms} />
        </p>
        {live ? (
          <LiveBadge title="Runs again after every commit on this branch">
            {updates > 0 ? `Live, ${plural(updates, "update")}` : "Live"}
          </LiveBadge>
        ) : null}
        {source ? (
          <span className="min-w-0 max-w-md truncate" title={source}>
            From <code className="font-mono">{source.replace(/\s+/g, " ").trim()}</code>
          </span>
        ) : null}
        {result.truncated || result.rows.length > shown.length ? (
          <span className="text-warn">
            {result.truncated ? "The result was too large and is cut off. " : null}
            {result.rows.length > shown.length
              ? `Showing the first ${formatCount(shown.length)}. `
              : null}
            Add a LIMIT to narrow it down.
          </span>
        ) : null}
        {result.rows.length > 0 ? (
          <div className="ml-auto">
            <CopyButton value={toCsv(result.columns, result.rows)} label="rows as CSV">
              Copy CSV
            </CopyButton>
          </div>
        ) : null}
      </div>
      {hasColumns ? (
        <ResultGrid
          columns={result.columns.map((name) => ({ name }))}
          rows={shown}
          className="max-h-[70dvh] min-h-0 md:max-h-none"
        />
      ) : null}
      {result.rows.length === 0 ? (
        <p className="px-4 py-3 text-sm text-muted-foreground">
          {hasColumns ? "The query ran and matched no rows." : "Done. This statement returns no rows."}
        </p>
      ) : null}
    </>
  );
}
