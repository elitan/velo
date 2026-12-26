import { useState } from "react";
import { ArrowDownIcon, RotateCcwIcon } from "lucide-react";
import { api, navigate, type BranchView, type QueryStatRow } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatCount, formatDateTime, formatMs, formatPercent, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog } from "./confirm-dialog";
import { CopyButton } from "./copy-button";
import { COLUMN_HEAD, Section } from "./section";
import { TimeAgo } from "./time";

const POLL_MS = 5_000;

const COLUMNS = [
  { value: "total", label: "Total", by: (q: QueryStatRow) => q.totalExecTimeMs, className: "" },
  { value: "mean", label: "Average", by: (q: QueryStatRow) => q.meanExecTimeMs, className: "" },
  {
    value: "p95",
    label: "p95",
    by: (q: QueryStatRow) => q.p95ExecTimeMs,
    className: "hidden md:table-cell",
  },
  {
    value: "max",
    label: "Max",
    by: (q: QueryStatRow) => q.maxExecTimeMs,
    className: "hidden lg:table-cell",
  },
  { value: "calls", label: "Calls", by: (q: QueryStatRow) => q.calls, className: "" },
  {
    value: "errors",
    label: "Errors",
    by: (q: QueryStatRow) => q.errors,
    className: "hidden sm:table-cell",
  },
  {
    value: "rows",
    label: "Rows",
    by: (q: QueryStatRow) => q.rows,
    className: "hidden lg:table-cell",
  },
] as const;

/** Every query that ran on the branch, with its values left out. */
export function QueryStatsPanel({ view, sort }: { view: BranchView; sort?: string }) {
  const { id: branchId, projectId, slug } = view.branch;
  const data = api.observability.queryStats.useQuery(
    { projectId, branchId },
    { refetchInterval: POLL_MS },
  );
  const [confirming, setConfirming] = useState(false);
  const reset = api.observability.resetQueryStats.useMutation({
    onSuccess: () => {
      setConfirming(false);
      toast.success(`Reset query statistics on ${slug}`);
    },
  });

  const ranked = COLUMNS.find((c) => c.value === sort) ?? COLUMNS[0];
  const queries = [...data.queries].sort(
    (a, b) => ranked.by(b) - ranked.by(a) || b.totalExecTimeMs - a.totalExecTimeMs,
  );
  const max = queries[0] ? ranked.by(queries[0]) : 0;

  return (
    <Section
      title="Top queries"
      description={
        data.since ? (
          <>
            {plural(queries.length, "different query", "different queries")} since{" "}
            <time dateTime={data.since}>{formatDateTime(data.since)}</time>. Values are shown as{" "}
            <code className="font-mono">?</code>.
            {data.evicted > 0
              ? ` ${plural(data.evicted, "rarely used query was", "rarely used queries were")} dropped to save memory.`
              : null}
          </>
        ) : undefined
      }
      actions={
        <Button
          variant="outline"
          size="sm"
          disabled={queries.length === 0}
          onClick={() => {
            reset.reset();
            setConfirming(true);
          }}
        >
          <RotateCcwIcon />
          Reset
        </Button>
      }
    >
      {queries.length === 0 ? (
        <p className="max-w-prose px-4 py-6 text-sm text-muted-foreground">
          {data.since
            ? `No query ran on ${slug} since then. The next one shows up here.`
            : `Nobody has connected to ${slug} since Kvist started. Statistics start with the first query.`}
        </p>
      ) : (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className={cn(COLUMN_HEAD, "w-full pl-4")}>Query</TableHead>
              {COLUMNS.map(({ value, label, className }) => (
                <TableHead
                  key={value}
                  aria-sort={ranked.value === value ? "descending" : undefined}
                  className={cn(COLUMN_HEAD, "px-1 text-right last:pr-3", className)}
                >
                  <button
                    type="button"
                    onClick={() =>
                      navigate(`?tab=monitoring&view=queries&sort=${value}`, { replace: true })
                    }
                    className={cn(
                      "inline-flex h-7 items-center gap-1 rounded-sm px-1.5 outline-none hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50",
                      ranked.value === value && "font-medium text-foreground",
                    )}
                  >
                    {ranked.value === value ? (
                      <ArrowDownIcon aria-hidden="true" className="size-3" />
                    ) : null}
                    {label}
                  </button>
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {queries.map((row) => (
              <QueryRow key={row.id} row={row} share={max > 0 ? ranked.by(row) / max : 0} />
            ))}
          </TableBody>
        </Table>
      )}
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={`Reset query statistics on ${slug}?`}
        description={
          <p>
            Forgets {plural(queries.length, "query", "queries")} and counts from zero again. Your
            data and the list of slow and failed queries stay as they are.
          </p>
        }
        confirmLabel="Reset"
        pendingLabel="Resetting…"
        pending={reset.isPending}
        error={reset.error?.message}
        onConfirm={() => reset.mutate({ projectId, branchId })}
      />
    </Section>
  );
}

function QueryRow({ row, share }: { row: QueryStatRow; share: number }) {
  const [open, setOpen] = useState(false);
  const cells: Record<(typeof COLUMNS)[number]["value"], string> = {
    total: formatMs(row.totalExecTimeMs),
    mean: formatMs(row.meanExecTimeMs),
    p95: formatMs(row.p95ExecTimeMs),
    max: formatMs(row.maxExecTimeMs),
    calls: formatCount(row.calls),
    errors: formatCount(row.errors),
    rows: formatCount(row.rows),
  };
  return (
    <TableRow>
      <TableCell className="w-full max-w-0 min-w-40 py-2 pl-4 align-top whitespace-normal">
        <div className="flex items-start gap-1">
          <button
            type="button"
            aria-expanded={open}
            title={open ? "Show less" : "Show the whole query"}
            onClick={() => setOpen(!open)}
            className="min-w-0 flex-1 rounded-sm py-0.5 text-left outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
          >
            <code
              className={cn(
                "block font-mono text-xs leading-relaxed",
                open ? "break-words whitespace-pre-wrap" : "truncate",
              )}
            >
              {row.query}
            </code>
            {/* Relative to the top row in the current ranking. */}
            <span aria-hidden="true" className="mt-1.5 block h-0.5 rounded-full bg-foreground/10">
              <span
                className="block h-full rounded-full bg-live/80"
                style={{ width: `${share * 100}%` }}
              />
            </span>
          </button>
          <CopyButton value={row.query} label="query" className="size-6" />
        </div>
        {open ? (
          <p className="mt-2 text-xs text-muted-foreground tabular-nums">
            On {row.database}, last run <TimeAgo iso={row.lastSeenAt} />.
            {row.errors > 0
              ? ` ${plural(row.errors, "error")}, ${formatPercent((row.errors / row.calls) * 100)} of calls.`
              : null}
          </p>
        ) : null}
      </TableCell>
      {COLUMNS.map(({ value, className }) => (
        <TableCell
          key={value}
          className={cn(
            "py-2.5 text-right align-top font-mono text-xs tabular-nums last:pr-4",
            value === "errors" && (row.errors > 0 ? "text-destructive" : "text-muted-foreground"),
            className,
          )}
        >
          {cells[value]}
        </TableCell>
      ))}
    </TableRow>
  );
}
