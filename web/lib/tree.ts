import type { BranchListItem } from "northstack";

export type TreeNode = {
  view: BranchListItem;
  depth: number;
  hasChildren: boolean;
  /** No later sibling under the same parent. */
  isLast: boolean;
  /** For each ancestor level below the root: does its line continue past this row? */
  rails: boolean[];
};

/** The branches that pass `test`, plus every ancestor needed to place them in the tree. */
export function withAncestors(
  branches: BranchListItem[],
  test: (view: BranchListItem) => boolean,
): { branches: BranchListItem[]; matchIds: Set<string> } {
  const byId = new Map(branches.map((b) => [b.branch.id, b]));
  const matchIds = new Set<string>();
  const keep = new Set<string>();
  for (const view of branches) {
    if (!test(view)) continue;
    matchIds.add(view.branch.id);
    let at: BranchListItem | undefined = view;
    while (at && !keep.has(at.branch.id)) {
      keep.add(at.branch.id);
      at = at.branch.parentBranchId === null ? undefined : byId.get(at.branch.parentBranchId);
    }
  }
  return { branches: branches.filter((b) => keep.has(b.branch.id)), matchIds };
}

/** Depth-first rows for a branch tree. Branches whose parent is gone sit at the top level. */
export function flattenTree(branches: BranchListItem[]): TreeNode[] {
  const ids = new Set(branches.map((b) => b.branch.id));
  const children = new Map<string | null, BranchListItem[]>();
  for (const view of branches) {
    const parentId = view.branch.parentBranchId;
    const key = parentId !== null && ids.has(parentId) ? parentId : null;
    const siblings = children.get(key);
    if (siblings) siblings.push(view);
    else children.set(key, [view]);
  }

  const rows: TreeNode[] = [];
  function visit(siblings: BranchListItem[], depth: number, rails: boolean[]) {
    siblings.forEach(function addRow(view, index) {
      const isLast = index === siblings.length - 1;
      const kids = children.get(view.branch.id) ?? [];
      rows.push({ view, depth, hasChildren: kids.length > 0, isLast, rails });
      visit(kids, depth + 1, depth === 0 ? [] : [...rails, !isLast]);
    });
  }
  visit(children.get(null) ?? [], 0, []);
  return rows;
}
