import { expect, test } from "bun:test";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { BRANCH_LIST_KEY } from "./branch-list";
import { isDiffCurrent, refetchAfterCommits, refetchInTurn } from "./commit-refetch";

const settled = () => new Promise((resolve) => setTimeout(resolve, 5));

/** A promise that the test resolves by hand. */
function answer<T>() {
  let give!: (value: T) => void;
  const promise = new Promise<T>((resolve) => (give = resolve));
  return { promise, give };
}

test("a refetch lets the request in flight finish, then asks again", async () => {
  const client = new QueryClient();
  const asked: Array<{ signal: AbortSignal; give: (value: string) => void }> = [];
  const observer = new QueryObserver(client, {
    queryKey: ["explorer", "rows"],
    queryFn: ({ signal }) => {
      const next = answer<string>();
      asked.push({ signal, give: next.give });
      return next.promise;
    },
  });
  const unsubscribe = observer.subscribe(() => {});
  await settled();
  asked[0]?.give("before the commit");
  await settled();

  // Another refetch is under way when the commit arrives. It may have read too early.
  void client.invalidateQueries({ queryKey: ["explorer"] });
  await settled();
  const done = refetchInTurn(client, { queryKey: ["explorer"] });
  await settled();
  expect(asked.length).toBe(2);
  expect(asked[1]?.signal.aborted).toBe(false);

  asked[1]?.give("maybe before the commit");
  await settled();
  expect(asked.length).toBe(3);
  asked[2]?.give("after the commit");
  await done;
  expect(observer.getCurrentResult().data).toBe("after the commit");
  unsubscribe();
  client.clear();
});

test("a refetch marks queries stale that no component shows", async () => {
  const client = new QueryClient();
  client.setQueryData(["explorer", "rows"], "old");
  await refetchInTurn(client, { queryKey: ["explorer"] });
  expect(client.getQueryState(["explorer", "rows"])?.isInvalidated).toBe(true);
  client.clear();
});

const branch = (id: string, slug: string, projectId = "p") => ({ branch: { id, slug, projectId } });
const DAG = ["branches", "commitDag", { projectId: "p" }];
const OTHER_DAG = ["branches", "commitDag", { projectId: "q" }];
const diffOf = (sourceBranchId: string, targetBranchId: string) => [
  "branches",
  "dataDiff",
  { sourceBranchId, targetBranchId },
];
const rowsOf = (branchId: string) => ["explorer", "rows", { branchId, table: "t" }];

function dashboard() {
  const client = new QueryClient();
  client.setQueryData(BRANCH_LIST_KEY, {
    branches: [branch("1", "main"), branch("2", "dev"), branch("3", "test"), branch("4", "main", "q")],
  });
  const keys = [DAG, OTHER_DAG, diffOf("2", "1"), diffOf("3", "1"), rowsOf("1"), rowsOf("2"), rowsOf("9")];
  for (const key of keys) client.setQueryData(key, "old");
  const stale = () => keys.filter((key) => client.getQueryState(key)?.isInvalidated);
  return { client, stale };
}

test("a commit marks the diffs, commit list and tables of its branch stale", async () => {
  const { client, stale } = dashboard();
  await refetchAfterCommits(client, [{ projectId: "p", branch: "dev", commitId: 1 }]);
  await settled();
  // Branch 9 isn't in the list yet, so it may be the one that changed.
  expect(stale()).toEqual([DAG, diffOf("2", "1"), rowsOf("2"), rowsOf("9")]);
  client.clear();
});

test("the same branch name in another project is another branch", async () => {
  const { client, stale } = dashboard();
  await refetchAfterCommits(client, [{ projectId: "q", branch: "main", commitId: 1 }]);
  await settled();
  expect(stale()).toEqual([OTHER_DAG, rowsOf("9")]);
  client.clear();
});

test("a slow diff doesn't hold back tables, and is stale once it arrives", async () => {
  const { client } = dashboard();
  const diff = answer<string>();
  const loading = client.fetchQuery({ queryKey: diffOf("2", "1"), queryFn: () => diff.promise });
  await refetchAfterCommits(client, [{ projectId: "p", branch: "dev", commitId: 1 }]);
  expect(client.getQueryState(rowsOf("2"))?.isInvalidated).toBe(true);
  diff.give("read before the commit");
  await loading;
  await settled();
  expect(client.getQueryState(diffOf("2", "1"))?.isInvalidated).toBe(true);
  client.clear();
});

test("a diff is current until one of its branches moves, also while it is loading", async () => {
  const client = new QueryClient();
  const input = { sourceBranchId: "2", targetBranchId: "1" };
  const now = { sourceCommit: 7, targetCommit: 3 };
  const isCurrent = () => isDiffCurrent(client, input, async () => ({ ...now }));
  const diff = answer<typeof now>();
  const loading = client.fetchQuery({ queryKey: diffOf("2", "1"), queryFn: () => diff.promise });

  const whileLoading = isCurrent();
  now.sourceCommit = 8;
  diff.give({ sourceCommit: 7, targetCommit: 3 });
  await loading;
  expect(await whileLoading).toBe(false);

  client.setQueryData(diffOf("2", "1"), { ...now });
  expect(await isCurrent()).toBe(true);
  now.targetCommit = 2; // the target was reset
  expect(await isCurrent()).toBe(false);
  client.clear();
});
