// Work with the data, compare it, go back in time, then run it.
export const BRANCH_TABS = [
  { id: "overview", label: "Overview" },
  { id: "sql", label: "SQL editor" },
  { id: "tables", label: "Tables" },
  { id: "diff", label: "Diff" },
  { id: "history", label: "History" },
  { id: "snapshots", label: "Snapshots" },
  { id: "monitoring", label: "Monitoring" },
  { id: "roles", label: "Roles & DBs" },
  { id: "events", label: "Events" },
] as const;

export type BranchTab = (typeof BRANCH_TABS)[number]["id"];

/** Tabs that became part of another one. Bookmarks still have these names. */
const MOVED: Record<string, BranchTab> = { "git-studio": "diff", "schema-diff": "diff" };

/** The tab for `?tab=`. Anything unknown opens the overview. */
export function branchTab(param: string | null | undefined): BranchTab {
  const known = BRANCH_TABS.find(({ id }) => id === param)?.id;
  if (known) return known;
  return param && Object.hasOwn(MOVED, param) ? (MOVED[param] ?? "overview") : "overview";
}
