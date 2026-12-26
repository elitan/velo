import { Fragment, useState } from "react";
import { ArrowRightIcon, RefreshCwIcon } from "lucide-react";
import {
  api,
  navigate,
  type BranchListItem,
  type BranchView,
  type DiffLine,
  type SchemaDiffResult,
} from "northstack";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { formatCount } from "@/lib/format";
import { diffText, linePrefix, toHunks, type Hunk } from "@/lib/schema-diff";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { DatabasePicker } from "./database-picker";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { StatusDot } from "./status";
import { useAllBranches } from "./use-active-project";
import { isAwake, useLiveQuery } from "./use-live-query";
import { LiveGate, useWake } from "./wake-gate";

/** Rendering stops here until asked, so a very large schema doesn't freeze the page. */
const MAX_LINES = 1_500;

function goTo(base: string | undefined, database: string | undefined) {
  const params = new URLSearchParams({ tab: "schema-diff" });
  if (base) params.set("base", base);
  if (database) params.set("database", database);
  navigate(`?${params}`, { replace: true });
}

/** What would change if this branch replaced the base: `+` is new here, `-` is only in the base. */
export function SchemaDiffTab({
  view,
  location,
}: {
  view: BranchView;
  location: { base?: string; database?: string };
}) {
  const { branch } = view;
  const others = useAllBranches().filter(
    (b) => b.branch.projectId === branch.projectId && b.branch.id !== branch.id,
  );
  const base = others.find((b) => b.branch.id === (location.base ?? branch.parentBranchId));
  const database = location.database ?? "postgres";

  if (others.length === 0) {
    return (
      <Section>
        <div className="p-6">
          <h2 className="text-sm font-medium">Nothing to compare with yet</h2>
          <p className="mt-1 max-w-prose text-sm text-muted-foreground">
            {branch.slug} is the only branch in this project. Create a child branch, change its
            schema, and compare the two here.
          </p>
        </div>
      </Section>
    );
  }

  return (
    <div className="flex flex-col gap-4">
      <div className="flex min-h-9 flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2 text-sm">
          <Select value={base?.branch.id ?? ""} onValueChange={(id) => goTo(id, location.database)}>
            <SelectTrigger size="sm" aria-label="Compare against" className="max-w-64 min-w-40">
              <SelectValue placeholder="Pick a branch" />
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
          <ArrowRightIcon aria-label="to" className="size-3.5 text-muted-foreground" />
          <span className="truncate">{branch.name}</span>
        </div>
        <DatabasePicker
          view={view}
          value={database}
          onChange={(next) => goTo(location.base, next)}
        />
      </div>
      {base ? (
        <Comparison
          key={`${base.branch.id}-${branch.id}-${database}`}
          base={base}
          target={view}
          database={database}
        />
      ) : (
        <Section>
          <p className="p-6 text-sm text-muted-foreground">
            {branch.isRoot ? "A root branch has no parent." : "The parent of this branch is gone."}{" "}
            Pick a branch above to compare {branch.slug} against.
          </p>
        </Section>
      )}
    </div>
  );
}

type ComparisonProps = { base: BranchListItem; target: BranchView; database: string };

function Comparison(props: ComparisonProps) {
  const { base, target, database } = props;
  const input = { branchId: target.branch.id, baseBranchId: base.branch.id, database };
  return (
    <LiveGate
      views={[base, target]}
      query={[api.observability.schemaDiff, input]}
      reason="Comparing reads the schema from both running branches."
      action="Wake and compare"
    >
      <PanelBoundary
        fallback={
          <Section>
            <SkeletonRows rows={10} />
          </Section>
        }
        className="rounded-lg border"
      >
        <DiffPanel {...props} />
      </PanelBoundary>
    </LiveGate>
  );
}

function DiffPanel({ base, target, database }: ComparisonProps) {
  const views = [base, target];
  const { data, refetch, isFetching } = useLiveQuery(
    api.observability.schemaDiff,
    { branchId: target.branch.id, baseBranchId: base.branch.id, database },
    views,
    { manual: true },
  );
  const wake = useWake(views);
  const isAsleep = !views.every(isAwake);
  const isBusy = isFetching || wake.isPending;
  const { hunks, added, removed } = toHunks(data.lines);

  async function compareAgain() {
    if (await wake.run()) await refetch();
  }

  return (
    <Section>
      <header className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-b px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
          <p
            className="inline-flex h-6 items-center gap-2 rounded-full border px-2.5 font-mono tabular-nums"
            aria-label={`${added} lines added, ${removed} lines removed`}
          >
            <span className={cn(added > 0 && "text-live")}>+{formatCount(added)}</span>
            <span className={cn(removed > 0 && "text-destructive")}>-{formatCount(removed)}</span>
          </p>
          <span>
            Compared in <Ms value={data.durationMs} className="text-foreground" />
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button variant="outline" size="sm" disabled={isBusy} onClick={compareAgain}>
            <RefreshCwIcon className={cn(isBusy && "animate-spin")} />
            {isAsleep ? "Wake and compare again" : "Compare again"}
          </Button>
          {hunks.length > 0 ? (
            <CopyButton value={diffText(data, hunks)} label="diff">
              Copy diff
            </CopyButton>
          ) : null}
        </div>
      </header>
      {hunks.length === 0 ? (
        <div className="px-4 py-10 text-center">
          <h3 className="text-sm font-medium">No schema differences</h3>
          <p className="mt-1 text-sm text-muted-foreground">
            {data.targetLabel} and {data.baseLabel} define the same tables, indexes and constraints
            in <span className="font-mono">{data.database}</span>.
          </p>
        </div>
      ) : (
        <UnifiedDiff result={data} hunks={hunks} />
      )}
    </Section>
  );
}

function UnifiedDiff({ result, hunks }: { result: SchemaDiffResult; hunks: Hunk[] }) {
  const [showAll, setShowAll] = useState(false);
  const total = hunks.reduce((sum, hunk) => sum + hunk.lines.length, 0);
  let budget = showAll ? Infinity : MAX_LINES;
  const shown = hunks.flatMap((hunk) => {
    if (budget <= 0) return [];
    const lines = hunk.lines.slice(0, budget);
    budget -= lines.length;
    return [{ ...hunk, lines }];
  });

  return (
    <>
      <div
        role="region"
        tabIndex={0}
        aria-label={`Schema changes from ${result.baseLabel} to ${result.targetLabel}`}
        className="max-h-[70dvh] overflow-auto outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:ring-inset"
      >
        <table className="w-full border-collapse font-mono text-xs leading-5">
          <thead className="sr-only">
            <tr>
              <th scope="col">Line in {result.baseLabel}</th>
              <th scope="col">Line in {result.targetLabel}</th>
              <th scope="col">SQL</th>
            </tr>
          </thead>
          <tbody>
            {shown.map((hunk) => (
              <Fragment key={hunk.header}>
                <tr className="bg-frozen/[0.07] text-muted-foreground">
                  <td colSpan={3} className="px-4 py-1 whitespace-pre">
                    {hunk.header}
                  </td>
                </tr>
                {hunk.lines.map((line) => (
                  <DiffRow key={`${line.baseLine}-${line.targetLine}`} line={line} />
                ))}
              </Fragment>
            ))}
          </tbody>
        </table>
      </div>
      {total > MAX_LINES && !showAll ? (
        <div className="border-t px-4 py-2">
          <Button variant="ghost" size="sm" onClick={() => setShowAll(true)}>
            Show all {formatCount(total)} lines
          </Button>
        </div>
      ) : null}
    </>
  );
}

const ROW_TONE: Record<string, string> = {
  added: "bg-live/10",
  removed: "bg-destructive/10",
};
const PREFIX_TONE: Record<string, string> = {
  added: "text-live",
  removed: "text-destructive",
};

function DiffRow({ line }: { line: DiffLine }) {
  const gutter =
    "w-12 min-w-12 px-2 text-right align-top text-muted-foreground/70 tabular-nums select-none";
  return (
    <tr className={ROW_TONE[line.kind]}>
      <td className={gutter}>{line.baseLine}</td>
      <td className={cn(gutter, "border-r")}>{line.targetLine}</td>
      <td className="pr-4 pl-2 whitespace-pre">
        <span className={cn("inline-block w-4 select-none", PREFIX_TONE[line.kind])}>
          {linePrefix(line)}
        </span>
        <span className={cn(line.kind === "context" && "text-muted-foreground")}>
          {line.content}
        </span>
      </td>
    </tr>
  );
}
