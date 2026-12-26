import { useMemo, useState } from "react";
import { GitBranchPlusIcon, HistoryIcon, SquareTerminalIcon } from "lucide-react";
import { api, navigate, type BranchView, type DagCommitView } from "northstack";
import { Button } from "@/components/ui/button";
import {
  branchesWith,
  historyOf,
  isRestorePoint,
  layoutCommits,
  type GraphEdge,
} from "@/lib/commit-graph";
import { formatDateTime } from "@/lib/format";
import { quoteIdent } from "@/lib/sql";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { useOpenDialog } from "./dialogs";
import { draftSql } from "./sql-session";
import { TimeAgo } from "./time";
import { useProjectBranches } from "./use-active-project";
import { useTimeZone } from "./use-time-zone";

const ROW_H = 40;
const LANE_W = 16;
const PAD = 20;
const FIRST_ROWS = 20;

const x = (lane: number) => PAD + lane * LANE_W;
const y = (row: number) => row * ROW_H + ROW_H / 2;

/** Newest first. This branch's own history is bright, everything else steps back. */
export function CommitGraph({ view }: { view: BranchView }) {
  const { branch } = view;
  const { commits } = api.branches.commitDag.useQuery({ projectId: branch.projectId });
  const rootSlug = useProjectBranches(branch.projectId).find((b) => b.branch.isRoot)?.branch.slug;
  const [showAll, setShowAll] = useState(false);
  const [selectedId, setSelectedId] = useState<number | null>(null);

  const graph = useMemo(() => layoutCommits(commits, rootSlug), [commits, rootSlug]);
  const history = useMemo(() => historyOf(commits, branch.slug), [commits, branch.slug]);

  if (commits.length === 0) {
    return <p className="px-4 py-6 text-sm text-muted-foreground">No commits yet.</p>;
  }

  const shown = showAll ? commits : commits.slice(0, FIRST_ROWS);
  const selected =
    commits.find((c) => c.id === selectedId) ?? commits.find((c) => history.has(c.id)) ?? commits[0];
  const width = PAD * 2 + (graph.width - 1) * LANE_W;

  function select(id: number) {
    setSelectedId(id);
    // A parent can be below the fold.
    if (!shown.some((c) => c.id === id)) setShowAll(true);
  }

  return (
    <div className="grid lg:grid-cols-[minmax(0,1fr)_20rem]">
      <div className="min-w-0">
        <div className="relative" style={{ height: shown.length * ROW_H }}>
          <svg
            aria-hidden="true"
            width={width}
            height={shown.length * ROW_H}
            className="pointer-events-none absolute top-0 left-0 z-10 text-foreground"
          >
            {graph.edges
              .filter((edge) => edge.from.row < shown.length)
              .map((edge) => (
                <path
                  key={`${edge.childId}-${edge.parentId}`}
                  d={edgePath(edge, shown.length)}
                  fill="none"
                  stroke="currentColor"
                  strokeWidth={1.5}
                  strokeOpacity={history.has(edge.childId) ? 0.55 : 0.18}
                />
              ))}
            {shown.map((commit, row) => (
              <circle
                key={commit.id}
                cx={x(graph.lanes[row] ?? 0)}
                cy={y(row)}
                r={commit.id === selected?.id ? 5 : 4}
                strokeWidth={2}
                // Kvist no longer merges. Old commits that did are hollow.
                className={cn(
                  "stroke-current",
                  commit.secondParent === null ? "fill-current" : "fill-card",
                  history.has(commit.id) ? "text-foreground" : "text-idle",
                )}
              />
            ))}
          </svg>
          <ol aria-label="Commits, newest first">
            {shown.map((commit) => (
              <li key={commit.id}>
                <button
                  type="button"
                  aria-pressed={commit.id === selected?.id}
                  onClick={() => select(commit.id)}
                  style={{ height: ROW_H, paddingLeft: width }}
                  className="flex w-full items-center gap-3 pr-4 text-left text-xs outline-none hover:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset aria-pressed:bg-accent"
                >
                  <span
                    className={cn(
                      "min-w-0 truncate font-mono",
                      !history.has(commit.id) && "text-muted-foreground",
                    )}
                  >
                    {commit.message || "Commit"}
                  </span>
                  {commit.branchHeads.map((slug) => (
                    <span
                      key={slug}
                      className={cn(
                        "max-w-32 shrink-0 truncate rounded-full border px-2 py-0.5 font-medium",
                        slug === branch.slug
                          ? "border-transparent bg-primary text-primary-foreground"
                          : "text-muted-foreground",
                      )}
                    >
                      {slug}
                    </span>
                  ))}
                  <span className="ml-auto flex shrink-0 gap-3 text-muted-foreground tabular-nums">
                    <TimeAgo iso={toIso(commit)} className="hidden sm:inline" />
                    <span className="min-w-8 text-right font-mono">#{commit.id}</span>
                  </span>
                </button>
              </li>
            ))}
          </ol>
        </div>
        {commits.length > shown.length ? (
          <div className="border-t px-4 py-2">
            <Button variant="ghost" size="sm" onClick={() => setShowAll(true)}>
              Show {commits.length - shown.length} older
            </Button>
          </div>
        ) : null}
      </div>
      {selected ? (
        <CommitDetail
          commit={selected}
          view={view}
          commits={commits}
          history={history}
          onSelect={select}
        />
      ) : null}
    </div>
  );
}

/** Straight down its own lane, with one bend: at the end for a fork, at the start for an old merge. */
function edgePath({ from, to, isMerge }: GraphEdge, rowCount: number): string {
  const x0 = x(from.lane);
  const y0 = y(from.row);
  if (!to) return `M ${x0} ${y0} V ${rowCount * ROW_H}`;
  const x1 = x(to.lane);
  const y1 = y(to.row);
  if (x0 === x1) return `M ${x0} ${y0} V ${y1}`;
  if (isMerge) {
    const bend = y0 + ROW_H;
    return `M ${x0} ${y0} C ${x0} ${y0 + ROW_H / 2}, ${x1} ${y0 + ROW_H / 2}, ${x1} ${bend} V ${y1}`;
  }
  const bend = y1 - ROW_H;
  return `M ${x0} ${y0} V ${bend} C ${x0} ${bend + ROW_H / 2}, ${x1} ${bend + ROW_H / 2}, ${x1} ${y1}`;
}

function toIso(commit: DagCommitView): string {
  return new Date(commit.timestampMs).toISOString();
}

/** The table a commit names, as in `INSERT INTO orders`. */
function tableIn(message: string): string | undefined {
  return message.match(/\b(?:INTO|FROM|UPDATE|TABLE)\s+([\w.]+)/i)?.[1];
}

function CommitDetail({
  commit,
  view: { branch },
  commits,
  history,
  onSelect,
}: {
  commit: DagCommitView;
  view: BranchView;
  commits: DagCommitView[];
  history: Set<number>;
  onSelect: (id: number) => void;
}) {
  const openDialog = useOpenDialog();
  const isInHistory = history.has(commit.id);
  const { zone } = useTimeZone();
  const { pitrEnabled, pitrEarliestAt } = api.backups.status.useQuery({
    projectId: branch.projectId,
  });
  // Point-in-time recovery follows the root branch, as far back as the server allows.
  const canRestore =
    branch.isRoot &&
    pitrEnabled &&
    pitrEarliestAt !== null &&
    commit.timestampMs >= Date.parse(pitrEarliestAt) &&
    isRestorePoint(commits, branch.slug, commit);
  const parents = [commit.parent, commit.secondParent].filter((id) => id !== null);
  const iso = toIso(commit);
  const table = tableIn(commit.message);
  const sql = `SELECT *\nFROM ${table?.split(".").map(quoteIdent).join(".") ?? "your_table"} AS OF '${iso}'\nLIMIT 100;`;
  return (
    <aside
      aria-label={`Commit ${commit.id}`}
      className="border-t p-4 text-xs lg:border-t-0 lg:border-l"
    >
      <div className="flex flex-col gap-4 lg:sticky lg:top-16">
        <div>
          <h3 className="font-mono text-sm font-medium">#{commit.id}</h3>
          <p className="mt-1 font-mono break-words text-muted-foreground">
            {commit.message || "Commit"}
          </p>
        </div>
        <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5 text-muted-foreground [&_dd]:text-foreground">
          <dt>Written</dt>
          <dd className="tabular-nums">{formatDateTime(iso, zone)}</dd>
          <dt>After</dt>
          <dd className="flex gap-2">
            {parents.length === 0
              ? "Nothing, this is the first"
              : parents.map((id) => (
                  <button
                    key={id}
                    type="button"
                    onClick={() => onSelect(id)}
                    className="rounded-sm font-mono underline decoration-foreground/30 underline-offset-4 outline-none hover:decoration-foreground focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    #{id}
                  </button>
                ))}
          </dd>
        </dl>
        {isInHistory ? (
          <div className="flex flex-wrap gap-2">
            <Button
              size="sm"
              onClick={() =>
                openDialog({
                  kind: "create-branch",
                  projectId: branch.projectId,
                  parentId: branch.id,
                  commit,
                })
              }
            >
              <GitBranchPlusIcon />
              Branch from here
            </Button>
            {canRestore ? (
              <Button
                variant="outline"
                size="sm"
                onClick={() =>
                  openDialog({
                    kind: "restore-in-place",
                    source: {
                      kind: "pitr",
                      projectId: branch.projectId,
                      targetTime: iso,
                      commitId: commit.id,
                    },
                  })
                }
              >
                <HistoryIcon />
                Restore {branch.slug}
              </Button>
            ) : null}
          </div>
        ) : null}
        {isInHistory ? (
          <div className="flex flex-col gap-2">
            <div className="flex items-center justify-between">
              <h4 className="text-muted-foreground">Read the data as it was here</h4>
              <CopyButton value={sql} label="query" className="size-6" />
            </div>
            <pre className="rounded-md border bg-background px-3 py-2 font-mono leading-relaxed break-words whitespace-pre-wrap">
              {sql}
            </pre>
            <Button
              variant="outline"
              size="sm"
              className="self-start"
              onClick={() => {
                draftSql(branch.id, sql);
                navigate("?tab=sql");
              }}
            >
              <SquareTerminalIcon />
              Open in SQL editor
            </Button>
          </div>
        ) : (
          <OtherBranch commits={commits} commit={commit} branch={branch} />
        )}
      </div>
    </aside>
  );
}

/** Leads to a branch that has the commit, since only that one can use it. */
function OtherBranch({
  commits,
  commit,
  branch,
}: {
  commits: DagCommitView[];
  commit: DagCommitView;
  branch: BranchView["branch"];
}) {
  const branches = useProjectBranches(branch.projectId);
  const slugs = branchesWith(commits, commit.id);
  const owner = branches.find((b) => slugs.includes(b.branch.slug))?.branch;
  return (
    <div className="flex flex-col items-start gap-2">
      <p className="text-muted-foreground">
        {owner
          ? `Not part of ${branch.slug}. Open ${owner.slug} to branch from it or query it.`
          : "No branch builds on this commit now. Its branch was deleted, or went back to before it. If a restore did that, the pre-restore snapshot still has this data."}
      </p>
      {owner ? (
        <Button variant="outline" size="sm" asChild>
          <a href={`/branches/${owner.id}?tab=history`}>Open {owner.slug}</a>
        </Button>
      ) : null}
    </div>
  );
}
