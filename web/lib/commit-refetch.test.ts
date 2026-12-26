import { expect, jest, test } from "bun:test";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { BRANCH_LIST_KEY } from "./branch-list";
import {
  isDiffCurrent,
  refetchAfterAbsence,
  refetchAfterCommits,
  refetchInTurn,
} from "./commit-refetch";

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

/** A query on screen that the test answers by hand. */
function onScreen(client: QueryClient, queryKey: unknown[]) {
  const asked: Array<{ signal: AbortSignal; give: (value: string) => void }> = [];
  client.setQueryData(queryKey, "old");
  const observer = new QueryObserver(client, {
    queryKey,
    staleTime: Infinity,
    queryFn: ({ signal }) => {
      const next = answer<string>();
      asked.push({ signal, give: next.give });
      return next.promise;
    },
  });
  observer.subscribe(() => {});
  return { asked, shown: () => observer.getCurrentResult().data };
}

test("after an absence, what is on screen is asked once and shows what was missed", async () => {
  const client = new QueryClient();
  const rows = onScreen(client, rowsOf("1"));
  const done = refetchAfterAbsence(client);
  await settled();
  expect(rows.asked.length).toBe(1);
  rows.asked[0]?.give("changed while away");
  await done;
  expect(rows.shown()).toBe("changed while away");
  client.clear();
});

test("after an absence, a request in flight finishes and is made again, and holds up no other", async () => {
  const client = new QueryClient();
  const rows = onScreen(client, rowsOf("1"));
  const list = onScreen(client, ["projects", "list", null]);
  // The browser window got the focus back, just before the stream is open.
  void client.refetchQueries({ queryKey: ["explorer"] });
  await settled();
  const done = refetchAfterAbsence(client);
  await settled();
  expect(rows.asked.length).toBe(1);
  expect(rows.asked[0]?.signal.aborted).toBe(false);
  expect(list.asked.length).toBe(1);
  list.asked[0]?.give("new list");

  rows.asked[0]?.give("read before the last change");
  await settled();
  expect(rows.asked.length).toBe(2);
  rows.asked[1]?.give("after the last change");
  await done;
  expect(rows.shown()).toBe("after the last change");
  client.clear();
});

test("after an absence, diffs and commit lists are left to the tabs that show them", async () => {
  const { client, stale } = dashboard();
  const diff = onScreen(client, diffOf("2", "1"));
  const dag = onScreen(client, DAG);
  await refetchAfterAbsence(client);
  await settled();
  expect(diff.asked.length + dag.asked.length).toBe(0);
  // The next focus must not ask for them just because of this.
  expect(stale()).toEqual([OTHER_DAG, diffOf("3", "1"), rowsOf("1"), rowsOf("2"), rowsOf("9")]);
  client.clear();
});

test("after an absence, a request that never gets an answer is made again", async () => {
  jest.useFakeTimers();
  try {
    const client = new QueryClient();
    const rows = onScreen(client, rowsOf("1"));
    void client.refetchQueries({ queryKey: ["explorer"] });
    const done = refetchAfterAbsence(client);
    for (let ms = 0; ms < 6_000; ms += 100) {
      jest.advanceTimersByTime(100);
      await Promise.resolve();
    }
    expect(rows.asked.length).toBe(2);
    expect(rows.asked[0]?.signal.aborted).toBe(true);
    rows.asked[1]?.give("new");
    for (let i = 0; i < 20; i++) {
      jest.advanceTimersByTime(10);
      await Promise.resolve();
    }
    await done;
    expect(rows.shown()).toBe("new");
    client.clear();
  } finally {
    jest.useRealTimers();
  }
});
