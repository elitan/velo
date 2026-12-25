import type { BranchView } from "northstack";

export type TreeNode = {
  view: BranchView;
  depth: number;
  hasChildren: boolean;
  /** No later sibling under the same parent. */
  isLast: boolean;
  /** For each ancestor level below the root: does its line continue past this row? */
  rails: boolean[];
};

/** Depth-first rows for a branch tree. Branches whose parent is gone sit at the top level. */
export function flattenTree(branches: BranchView[]): TreeNode[] {
  const ids = new Set(branches.map((b) => b.branch.id));
  const children = new Map<string | null, BranchView[]>();
  for (const view of branches) {
    const parentId = view.branch.parentBranchId;
    const key = parentId !== null && ids.has(parentId) ? parentId : null;
    const siblings = children.get(key);
    if (siblings) siblings.push(view);
    else children.set(key, [view]);
  }

  const rows: TreeNode[] = [];
  function visit(siblings: BranchView[], depth: number, rails: boolean[]) {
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
