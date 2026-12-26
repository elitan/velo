import type { QueryClient } from "@tanstack/react-query";
import type { BranchOverview } from "northstack";

/** Where the query cache keeps the list of all branches. */
export const BRANCH_LIST_KEY = ["branches", "overview", null] as const;

/** The list of all branches, if it has loaded. */
export function getBranchList(client: QueryClient): BranchOverview | undefined {
  return client.getQueryData<BranchOverview>(BRANCH_LIST_KEY);
}
