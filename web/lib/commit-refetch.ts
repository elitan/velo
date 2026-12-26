import type { QueryClient, QueryFilters } from "@tanstack/react-query";
import type {
  CommitDagInput,
  DataDiffInput,
  DataDiffOutput,
  DiffCommitsOutput,
  ExplorerMetadataInput,
  ListBranchesOutput,
} from "northstack";

/** The branches that advanced since the last event. The server sends a few of these a second at most. */
export type CommitsEvent = Array<{ projectId: string; branch: string; commitId: number }>;

/**
 * Refetches the matching queries without cancelling a request that is already on
 * its way. Cancelling would mean that nothing ever arrives when changes come in
 * faster than the network can answer. Resolves when the new answers are in.
 */
export async function refetchInTurn(client: QueryClient, filters: QueryFilters): Promise<void> {
  await requestsInFlight(client, filters);
  await client.invalidateQueries(filters, { cancelRefetch: false });
}

/** A request sent before a change may carry the old data, so let it finish first. */
function requestsInFlight(client: QueryClient, filters: QueryFilters): Promise<unknown> {
  const queries = client.getQueryCache().findAll({ ...filters, fetchStatus: "fetching" });
  return Promise.allSettled(queries.map((query) => query.promise));
}

/**
 * Whether the diff in the cache was read at the commits its branches are at now.
 * Asking for the commits is cheap, asking for the diff again may take seconds.
 */
export async function isDiffCurrent(
  client: QueryClient,
  input: DataDiffInput,
  askCommits: (input: DataDiffInput) => Promise<DiffCommitsOutput>,
): Promise<boolean> {
  const queryKey = ["branches", "dataDiff", input];
  await requestsInFlight(client, { queryKey, exact: true });
  const now = await askCommits(input);
  const shown = client.getQueryData<DataDiffOutput>(queryKey);
  // Without an answer there is an error on screen, with its own way to try again.
  if (!shown) return true;
  return shown.sourceCommit === now.sourceCommit && shown.targetCommit === now.targetCommit;
}

const keyOf = (projectId: string, slug: string) => `${projectId}/${slug}`;

/**
 * Brings the cache up to date after commits. Table lists and rows on screen
 * refetch, and the promise resolves when they have. Diffs and commit lists cost
 * more, so they are only marked stale: the tabs that show them decide when to
 * refetch, and one that is opened later does it then.
 */
export async function refetchAfterCommits(client: QueryClient, commits: CommitsEvent): Promise<void> {
  const changed = new Set(commits.map((commit) => keyOf(commit.projectId, commit.branch)));
  const projects = new Set(commits.map((commit) => commit.projectId));
  // Commits carry a slug, queries a branch id. Slugs never change.
  const list = client.getQueryData<ListBranchesOutput>(["branches", "list", {}]);
  const keys = new Map(
    list?.branches.map(({ branch }) => [branch.id, keyOf(branch.projectId, branch.slug)]),
  );
  function isChanged(branchId: string) {
    const key = keys.get(branchId);
    // A branch that isn't in the list yet may be the one that changed.
    return key === undefined || changed.has(key);
  }

  void markStale(client, {
    queryKey: ["branches", "commitDag"],
    predicate: ({ queryKey }) => projects.has((queryKey[2] as CommitDagInput).projectId),
  });
  void markStale(client, {
    queryKey: ["branches", "dataDiff"],
    predicate: ({ queryKey }) => {
      const { sourceBranchId, targetBranchId } = queryKey[2] as DataDiffInput;
      return isChanged(sourceBranchId) || isChanged(targetBranchId);
    },
  });
  await refetchInTurn(client, {
    queryKey: ["explorer"],
    predicate: ({ queryKey }) => isChanged((queryKey[2] as ExplorerMetadataInput).branchId),
  });
}

/** An answer that arrives makes a query fresh again, so this waits for it too. */
async function markStale(client: QueryClient, filters: QueryFilters): Promise<void> {
  await requestsInFlight(client, filters);
  await client.invalidateQueries({ ...filters, refetchType: "none" });
}
