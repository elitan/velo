import { expect, test } from "bun:test";
import type { BranchView, DagCommitView, DiffLine } from "northstack";
import { historyOf, layoutCommits } from "./commit-graph";
import { toHunks } from "./schema-diff";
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
