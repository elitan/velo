import type { DagCommitView } from "northstack";

export type GraphEdge = {
  from: { lane: number; row: number };
  /** Null when the parent is further down than the list goes. */
  to: { lane: number; row: number } | null;
  parentId: number;
  childId: number;
  isMerge: boolean;
};
export type CommitGraph = { lanes: number[]; width: number; edges: GraphEdge[] };

/** Gives every commit a lane, newest first. The root branch always keeps lane 0. */
export function layoutCommits(commits: DagCommitView[], rootSlug: string | undefined): CommitGraph {
  const root = commits.find((c) => rootSlug !== undefined && c.branchHeads.includes(rootSlug));
  // What each lane is waiting for on its way down.
  const open: Array<number | null> = root ? [root.id] : [];
  const lanes: number[] = [];

  function claim(id: number): number {
    const free = open.findIndex((waiting, i) => waiting === null && i > 0);
    const lane = free === -1 ? open.length : free;
    open[lane] = id;
    return lane;
  }

  for (const commit of commits) {
    const waiting = open.indexOf(commit.id);
    const lane = waiting === -1 ? claim(commit.id) : waiting;
    lanes.push(lane);
    for (let i = 0; i < open.length; i++) if (open[i] === commit.id) open[i] = null;
    open[lane] = commit.parent;
    if (commit.secondParent !== null && !open.includes(commit.secondParent)) claim(commit.secondParent);
  }

  const rowOf = new Map(commits.map((c, row) => [c.id, row]));
  const edges = commits.flatMap((commit, row) =>
    [commit.parent, commit.secondParent].flatMap((parentId, i): GraphEdge[] => {
      if (parentId === null) return [];
      const parentRow = rowOf.get(parentId);
      return [
        {
          from: { lane: lanes[row] ?? 0, row },
          to: parentRow === undefined ? null : { lane: lanes[parentRow] ?? 0, row: parentRow },
          parentId,
          childId: commit.id,
          isMerge: i === 1,
        },
      ];
    }),
  );
  return { lanes, width: Math.max(1, ...lanes.map((lane) => lane + 1)), edges };
}

/** Every listed commit that is part of a branch's history. */
export function historyOf(commits: DagCommitView[], slug: string): Set<number> {
  const byId = new Map(commits.map((c) => [c.id, c]));
  const seen = new Set<number>();
  const queue = commits.filter((c) => c.branchHeads.includes(slug)).map((c) => c.id);
  for (let id = queue.pop(); id !== undefined; id = queue.pop()) {
    if (seen.has(id)) continue;
    seen.add(id);
    const commit = byId.get(id);
    for (const parent of [commit?.parent, commit?.secondParent]) if (parent != null) queue.push(parent);
  }
  return seen;
}

/** The branches with this commit in their history, as far as the list goes. */
export function branchesWith(commits: DagCommitView[], id: number): string[] {
  const slugs = commits.flatMap((c) => c.branchHeads);
  return slugs.filter((slug) => historyOf(commits, slug).has(id)).sort();
}

/**
 * Whether restoring a branch to the time of a commit gives exactly that commit. A restore
 * only follows first parents, so not for what an old merge brought in. And not when a later
 * commit has the same millisecond: it may be one that an earlier restore undid.
 */
export function isRestorePoint(
  commits: DagCommitView[],
  slug: string,
  commit: DagCommitView,
): boolean {
  const byId = new Map(commits.map((c) => [c.id, c]));
  let at = commits.find((c) => c.branchHeads.includes(slug));
  // The newest commit is where the branch is already.
  if (at?.id === commit.id) return false;
  while (at && at.id !== commit.id) at = at.parent === null ? undefined : byId.get(at.parent);
  return (
    at !== undefined &&
    !commits.some((c) => c.id > commit.id && c.timestampMs <= commit.timestampMs)
  );
}
