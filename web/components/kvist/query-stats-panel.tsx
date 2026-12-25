import { useState } from "react";
import { RotateCcwIcon } from "lucide-react";
import { api, type BranchView, type QueryStatRow } from "northstack";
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
import { formatCount, formatMs, formatPercent, hidePasswords, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog } from "./confirm-dialog";
import { CopyButton } from "./copy-button";
import { Section } from "./section";
import { Segmented } from "./segmented";
import { isAwake, useLiveQuery } from "./use-live-query";
import { useIsNativeEngine } from "./use-native-engine";

/** The most the server returns. It picks the heaviest by total time. */
export const QUERY_STATS_LIMIT = 100;
const POLL_MS = 10_000;

const SORTS = [
  { value: "total", label: "Total time", by: (q: QueryStatRow) => q.totalExecTimeMs },
  { value: "mean", label: "Mean time", by: (q: QueryStatRow) => q.meanExecTimeMs },
  { value: "calls", label: "Calls", by: (q: QueryStatRow) => q.calls },
] as const;
type Sort = (typeof SORTS)[number]["value"];

export function QueryStatsPanel({ view }: { view: BranchView }) {
  const { id: branchId, slug, isRoot } = view.branch;
  const isNative = useIsNativeEngine();
  const { data } = useLiveQuery(
    api.observability.queryStats,
    { branchId, limit: QUERY_STATS_LIMIT },
    [view],
    { pollMs: POLL_MS },
  );
  const [sort, setSort] = useState<Sort>("total");
  const [confirming, setConfirming] = useState(false);
  const reset = api.observability.resetQueryStats.useMutation({
    onSuccess: () => {
      setConfirming(false);
      toast.success(`Reset query stats on ${slug}`);
    },
  });

  if (!data.enabled) {
    if (isNative) {
      return (
        <Section title="Query performance">
          <p className="max-w-prose px-4 py-6 text-sm text-muted-foreground">
            The KvistDB engine doesn't record query statistics yet. The SQL editor shows how long
            each query you run there takes.
          </p>
        </Section>
      );
    }
    return (
      <Section title="Query performance">
        <p className="max-w-prose px-4 py-6 text-sm text-muted-foreground">
          pg_stat_statements isn't loaded on {slug}. Kvist loads it when a branch starts, so{" "}
          {isRoot ? "restart Kvist" : "stop this branch and wake it again"} to start collecting.
        </p>
      </Section>
    );
  }

  const { by } = SORTS.find((s) => s.value === sort) ?? SORTS[0];
  const queries = [...data.queries].sort((a, b) => by(b) - by(a));
  const max = Math.max(...queries.map(by), 0);

  return (
    <Section
      title="Query performance"
      description={
        queries.length >= QUERY_STATS_LIMIT
          ? `The ${QUERY_STATS_LIMIT} statements with the most total time, across every database on ${slug}.`
          : `From pg_stat_statements, across every database on ${slug}.`
      }
      actions={
        <div className="flex flex-wrap items-center gap-2">
          <Segmented aria-label="Rank by" value={sort} options={SORTS} onChange={setSort} />
          <Button
            variant="outline"
            size="sm"
            disabled={!isAwake(view) || queries.length === 0}
            onClick={() => {
              reset.reset();
              setConfirming(true);
            }}
          >
            <RotateCcwIcon />
            Reset stats
          </Button>
        </div>
      }
    >
      {queries.length === 0 ? (
        <p className="px-4 py-6 text-sm text-muted-foreground">
          No queries recorded yet. Run something against {slug} and it shows up here.
        </p>
      ) : (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className="w-full pl-4 text-xs font-normal text-muted-foreground">
                Query
              </TableHead>
              <NumberHead isRanked={sort === "total"}>Total</NumberHead>
              <NumberHead isRanked={sort === "mean"}>Mean</NumberHead>
              <NumberHead className="hidden lg:table-cell">Max</NumberHead>
              <NumberHead isRanked={sort === "calls"}>Calls</NumberHead>
              <NumberHead className="hidden md:table-cell">Rows</NumberHead>
              <NumberHead className="hidden pr-4 md:table-cell">Cache hit</NumberHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {queries.map((row, i) => (
              // The same text can appear twice, once per role or database.
              <QueryRow key={`${row.query}-${i}`} row={row} share={max > 0 ? by(row) / max : 0} />
            ))}
          </TableBody>
        </Table>
      )}
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={`Reset query stats on ${slug}?`}
        description={
          <p>
            Clears {plural(queries.length, "recorded statement")} and starts counting from zero.
            Your data isn't touched.
          </p>
        }
        confirmLabel="Reset stats"
        pendingLabel="Resetting…"
        pending={reset.isPending}
        error={reset.error?.message}
        onConfirm={() => reset.mutate({ branchId })}
      />
    </Section>
  );
}

function NumberHead({
  children,
  isRanked,
  className,
}: {
  children: string;
  isRanked?: boolean;
  className?: string;
}) {
  return (
    <TableHead
      aria-sort={isRanked ? "descending" : undefined}
      className={cn(
        "text-right text-xs font-normal",
        isRanked ? "text-foreground" : "text-muted-foreground",
        className,
      )}
    >
      {children}
    </TableHead>
  );
}

function QueryRow({ row, share }: { row: QueryStatRow; share: number }) {
  const [open, setOpen] = useState(false);
  const query = hidePasswords(row.query);
  const blocks = row.sharedBlksHit + row.sharedBlksRead;
  const hit = blocks > 0 ? (row.sharedBlksHit / blocks) * 100 : null;
  const number = "py-2.5 text-right align-top font-mono text-xs tabular-nums";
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
              {open ? query : query.replace(/\s+/g, " ")}
            </code>
            {/* Relative to the top row in the current ranking. */}
            <span aria-hidden="true" className="mt-1.5 block h-0.5 rounded-full bg-foreground/10">
              <span
                className="block h-full rounded-full bg-live/80"
                style={{ width: `${Math.max(share * 100, 0.5)}%` }}
              />
            </span>
          </button>
          <CopyButton value={query} label="query" className="size-6" />
        </div>
      </TableCell>
      <TableCell className={number}>{formatMs(row.totalExecTimeMs)}</TableCell>
      <TableCell className={number}>{formatMs(row.meanExecTimeMs)}</TableCell>
      <TableCell className={cn(number, "hidden lg:table-cell")}>
        {formatMs(row.maxExecTimeMs)}
      </TableCell>
      <TableCell className={number}>{formatCount(row.calls)}</TableCell>
      <TableCell className={cn(number, "hidden md:table-cell")}>{formatCount(row.rows)}</TableCell>
      <TableCell
        className={cn(number, "hidden pr-4 md:table-cell", hit !== null && hit < 90 && "text-warn")}
      >
        {hit === null ? <span className="text-muted-foreground">–</span> : formatPercent(hit)}
      </TableCell>
    </TableRow>
  );
}
