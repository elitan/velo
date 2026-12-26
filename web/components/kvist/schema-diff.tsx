import { Fragment, useMemo, useState } from "react";
import { RefreshCwIcon } from "lucide-react";
import {
  api,
  type BranchListItem,
  type BranchView,
  type DiffLine,
  type SchemaDiffResult,
} from "northstack";
import { Button } from "@/components/ui/button";
import { formatCount } from "@/lib/format";
import { diffText, linePrefix, toHunks, toSplitRows, type Hunk } from "@/lib/schema-diff";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { Segmented } from "./segmented";
import { isAwake, useLiveQuery } from "./use-live-query";
import { useIsNativeEngine, useSettledCommits } from "./use-native-engine";
import { LiveGate, useWake } from "./wake-gate";

/** Rendering stops here until asked, so a very large schema doesn't freeze the page. */
const MAX_LINES = 1_500;

type Layout = "split" | "unified";
const LAYOUTS: ReadonlyArray<{ value: Layout; label: string }> = [
  { value: "split", label: "Side by side" },
  { value: "unified", label: "Unified" },
];

/** Two columns of SQL don't fit on a phone. */
function fittingLayout(): Layout {
  return matchMedia("(min-width: 1024px)").matches ? "split" : "unified";
}

type Props = { base: BranchListItem; target: BranchView; database: string };

/** What would change if `target` replaced `base`: `+` is new in it, `-` is only in the base. */
export function SchemaDiff(props: Props) {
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

function DiffPanel({ base, target, database }: Props) {
  const views = [base, target];
  const isNative = useIsNativeEngine();
  const { data, refetch, isFetching } = useLiveQuery(
    api.observability.schemaDiff,
    { branchId: target.branch.id, baseBranchId: base.branch.id, database },
    views,
    // KvistDB compares in under a millisecond, so it follows every change like the data does.
    { manual: !isNative },
  );
  const wake = useWake(views);
  const isAsleep = !views.every(isAwake);
  useSettledCommits(
    { projectId: target.branch.projectId, slugs: [base.branch.slug, target.branch.slug] },
    () => (isNative && !isAsleep ? refetch() : undefined),
  );
  const isBusy = isFetching || wake.isPending;
  const [layout, setLayout] = useState(fittingLayout);
  const { hunks, added, removed } = useMemo(() => toHunks(data.lines), [data.lines]);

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
          {hunks.length > 0 ? (
            <Segmented
              aria-label="Diff layout"
              value={layout}
              options={LAYOUTS}
              onChange={setLayout}
            />
          ) : null}
          {isNative && !isAsleep ? null : (
            <Button variant="outline" size="sm" disabled={isBusy} onClick={compareAgain}>
              <RefreshCwIcon className={cn(isBusy && "animate-spin")} />
              {isAsleep ? "Wake and compare again" : "Compare again"}
            </Button>
          )}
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
        <DiffLines result={data} hunks={hunks} layout={layout} />
      )}
    </Section>
  );
}

function DiffLines({
  result,
  hunks,
  layout,
}: {
  result: SchemaDiffResult;
  hunks: Hunk[];
  layout: Layout;
}) {
  const [showAll, setShowAll] = useState(false);
  const total = hunks.reduce((sum, hunk) => sum + hunk.lines.length, 0);
  let budget = showAll ? Infinity : MAX_LINES;
  const shown = hunks.flatMap((hunk) => {
    if (budget <= 0) return [];
    const lines = hunk.lines.slice(0, budget);
    budget -= lines.length;
    return [{ ...hunk, lines }];
  });
  const DiffTable = layout === "split" ? SplitTable : UnifiedTable;

  return (
    <>
      <div
        role="region"
        tabIndex={0}
        aria-label={`Schema changes from ${result.baseLabel} to ${result.targetLabel}`}
        className="max-h-[70dvh] overflow-auto outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:ring-inset"
      >
        <DiffTable result={result} hunks={shown} />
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

type TableProps = { result: SchemaDiffResult; hunks: Hunk[] };

function UnifiedTable({ result, hunks }: TableProps) {
  return (
    <table className="w-full border-collapse font-mono text-xs leading-5">
      <thead className="sr-only">
        <tr>
          <th scope="col">Line in {result.baseLabel}</th>
          <th scope="col">Line in {result.targetLabel}</th>
          <th scope="col">SQL</th>
        </tr>
      </thead>
      <tbody>
        {hunks.map((hunk) => (
          <Fragment key={hunk.header}>
            <HunkHeader text={hunk.header} columns={3} />
            {hunk.lines.map((line) => (
              <UnifiedRow key={`${line.baseLine}-${line.targetLine}`} line={line} />
            ))}
          </Fragment>
        ))}
      </tbody>
    </table>
  );
}

/** The base on the left, this branch on the right, with replaced lines next to each other. */
function SplitTable({ result, hunks }: TableProps) {
  const heading = "sticky top-0 z-10 border-b bg-card px-2 py-1.5 text-left font-medium";
  return (
    <table className="w-full min-w-3xl table-fixed border-collapse font-mono text-xs leading-5">
      <colgroup>
        <col className="w-12" />
        <col />
        <col className="w-12" />
        <col />
      </colgroup>
      <thead>
        <tr>
          <th scope="col" colSpan={2} className={cn(heading, "border-r")}>
            {result.baseLabel}
          </th>
          <th scope="col" colSpan={2} className={heading}>
            {result.targetLabel}
          </th>
        </tr>
      </thead>
      <tbody>
        {hunks.map((hunk) => (
          <Fragment key={hunk.header}>
            <HunkHeader text={hunk.header} columns={4} />
            {toSplitRows(hunk.lines).map(({ base, target }, i) => (
              <tr key={i}>
                <SplitCells line={base} number={base?.baseLine} className="border-r" />
                <SplitCells line={target} number={target?.targetLine} />
              </tr>
            ))}
          </Fragment>
        ))}
      </tbody>
    </table>
  );
}

function HunkHeader({ text, columns }: { text: string; columns: number }) {
  return (
    <tr className="bg-frozen/[0.07] text-muted-foreground">
      <td colSpan={columns} className="px-4 py-1 whitespace-pre">
        {text}
      </td>
    </tr>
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
const GUTTER =
  "w-12 min-w-12 px-2 text-right align-top text-muted-foreground/70 tabular-nums select-none";

function UnifiedRow({ line }: { line: DiffLine }) {
  return (
    <tr className={ROW_TONE[line.kind]}>
      <td className={GUTTER}>{line.baseLine}</td>
      <td className={cn(GUTTER, "border-r")}>{line.targetLine}</td>
      <td className="pr-4 pl-2 whitespace-pre">
        <LineText line={line} />
      </td>
    </tr>
  );
}

function SplitCells({
  line,
  number,
  className,
}: {
  line: DiffLine | null;
  number: number | null | undefined;
  className?: string;
}) {
  const tone = line ? ROW_TONE[line.kind] : "bg-muted/40";
  return (
    <>
      <td className={cn(GUTTER, tone)}>{number}</td>
      <td className={cn("pr-4 pl-2 align-top break-words whitespace-pre-wrap", tone, className)}>
        {line ? <LineText line={line} /> : null}
      </td>
    </>
  );
}

function LineText({ line }: { line: DiffLine }) {
  return (
    <>
      <span className={cn("inline-block w-4 select-none", PREFIX_TONE[line.kind])}>
        {linePrefix(line)}
      </span>
      <span className={cn(line.kind === "context" && "text-muted-foreground")}>{line.content}</span>
    </>
  );
}
