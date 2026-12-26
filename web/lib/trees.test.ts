import { expect, test } from "bun:test";
import type { BranchView, DagCommitView, DiffLine } from "northstack";
import { branchesWith, historyOf, isOwnMoment, layoutCommits } from "./commit-graph";
import { toHunks, toSplitRows } from "./schema-diff";
import { flattenTree, withAncestors } from "./tree";

const branch = (id: string, parentBranchId: string | null) =>
  ({ branch: { id, parentBranchId } }) as BranchView;
const commit = (id: number, parent: number | null, heads: string[] = [], secondParent: number | null = null) =>
  ({ id, parent, secondParent, branchHeads: heads }) as DagCommitView;

test("the branch tree keeps branches whose parent is gone", () => {
  const branches = [branch("main", null), branch("a", "main"), branch("b", "a"), branch("lost", "gone")];
  const rows = flattenTree(branches).map((row) => [row.view.branch.id, row.depth, row.isLast]);
  expect(rows).toEqual([
    ["main", 0, false],
    ["a", 1, true],
    ["b", 2, true],
    ["lost", 0, true],
  ]);
  expect(flattenTree([])).toEqual([]);
});

test("a search keeps the way to each match", () => {
  const branches = [branch("main", null), branch("a", "main"), branch("b", "a"), branch("c", "main")];
  const found = withAncestors(branches, (view) => view.branch.id === "b");
  expect(found.branches.map((view) => view.branch.id)).toEqual(["main", "a", "b"]);
  expect([...found.matchIds]).toEqual(["b"]);
  // Branches that name each other as parent must not loop.
  const loop = [branch("x", "y"), branch("y", "x")];
  expect(withAncestors(loop, () => true).branches).toHaveLength(2);
});

test("the commit graph copes with history that is cut off", () => {
  expect(layoutCommits([], "main")).toEqual({ lanes: [], width: 1, edges: [] });
  const commits = [commit(5, 3, ["main"], 4), commit(4, 2, ["a"]), commit(3, 2), commit(2, 1)];
  const graph = layoutCommits(commits, "main");
  expect(graph.lanes[0]).toBe(0);
  expect(graph.edges.find((edge) => edge.parentId === 1)?.to).toBeNull();
  expect([...historyOf(commits, "a")].sort()).toEqual([1, 2, 4]);
  expect(historyOf(commits, "missing").size).toBe(0);
});

test("a schema diff shows only what changed", () => {
  const line = (kind: string, content: string, n: number) =>
    ({
      kind,
      content,
      baseLine: kind === "added" ? null : n,
      targetLine: kind === "removed" ? null : n,
    }) as DiffLine;
  expect(toHunks([])).toEqual({ hunks: [], added: 0, removed: 0 });
  expect(toHunks([line("context", "a", 1), line("added", "", 2)]).hunks).toEqual([]);
  const lines = Array.from({ length: 30 }, (_, i) => line("context", `line ${i + 1}`, i + 1));
  lines[14] = line("removed", "old", 15);
  const diff = toHunks(lines);
  expect([diff.added, diff.removed]).toEqual([0, 1]);
  expect(diff.hunks[0]!.lines).toHaveLength(7);
  expect(diff.hunks[0]!.header).toBe("@@ -12,7 +12,7 @@");
});

test("a commit knows its branches and whether its time is its own", () => {
  const at = (id: number, parent: number | null, timestampMs: number, heads: string[] = []) => ({
    ...commit(id, parent, heads),
    timestampMs,
  });
  const commits = [at(4, 2, 30, ["a"]), at(3, 2, 20, ["main"]), at(2, 1, 20), at(1, null, 10)];
  expect(branchesWith(commits, 2)).toEqual(["a", "main"]);
  expect(branchesWith(commits, 4)).toEqual(["a"]);
  expect(branchesWith(commits, 9)).toEqual([]);
  // Commit 3 shares a millisecond with commit 2, but only on main.
  expect(isOwnMoment(commits, historyOf(commits, "main"), commits[2]!)).toBe(false);
  expect(isOwnMoment(commits, historyOf(commits, "a"), commits[2]!)).toBe(true);
  expect(isOwnMoment(commits, historyOf(commits, "main"), commits[3]!)).toBe(true);
});

test("a side-by-side diff lines up what replaced what", () => {
  const line = (kind: string, content: string) => ({ kind, content }) as DiffLine;
  const lines = [
    line("context", "a"),
    line("removed", "b"),
    line("removed", "c"),
    line("added", "B"),
    line("context", "d"),
    line("added", "e"),
  ];
  const rows = toSplitRows(lines).map((r) => [r.base?.content ?? null, r.target?.content ?? null]);
  expect(rows).toEqual([
    ["a", "a"],
    ["b", "B"],
    ["c", null],
    ["d", "d"],
    [null, "e"],
  ]);
  // A new table above a changed one must not take its place.
  const moved = toSplitRows([
    line("removed", "users(id:int4)"),
    line("added", "CREATE TABLE orders(id:int4);"),
    line("added", "users(id:int8)"),
  ]);
  expect(moved.map((r) => [r.base?.content ?? null, r.target?.content ?? null])).toEqual([
    [null, "CREATE TABLE orders(id:int4);"],
    ["users(id:int4)", "users(id:int8)"],
  ]);
  expect(toSplitRows([])).toEqual([]);
});
