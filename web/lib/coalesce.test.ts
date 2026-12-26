import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { coalesce } from "./coalesce";
import { refetchInTurn } from "./refetch";

beforeEach(() => void jest.useFakeTimers());
afterEach(() => void jest.useRealTimers());

const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};
const advance = async (ms: number) => {
  jest.advanceTimersByTime(ms);
  await settle();
};

/** A promise that the test resolves by hand. */
function answer<T>() {
  let give!: (value: T) => void;
  const promise = new Promise<T>((resolve) => (give = resolve));
  return { promise, give };
}

test("one request runs once, at once", async () => {
  let runs = 0;
  const job = coalesce(() => void runs++, 250);
  job.request();
  expect(runs).toBe(1);
  await settle();
  await advance(5_000);
  expect(runs).toBe(1);
  expect(jest.getTimerCount()).toBe(0);
});

test("a burst shares runs, and the last request always gets one after it", async () => {
  let latest = 0;
  const seen: number[] = [];
  const job = coalesce(() => void seen.push(latest), 250);
  for (latest = 1; latest < 1_000; latest++) {
    job.request();
    await advance(1);
  }
  job.request();
  await advance(1_000);
  expect(seen[0]).toBe(1);
  expect(seen.at(-1)).toBe(1_000);
  expect(seen.length).toBeLessThanOrEqual(6);
  expect(jest.getTimerCount()).toBe(0);
});

test("runs never overlap, and a request during a slow run isn't lost", async () => {
  const answers: Array<ReturnType<typeof answer<void>>> = [];
  const job = coalesce(() => {
    const next = answer<void>();
    answers.push(next);
    return next.promise;
  }, 250);
  job.request();
  job.request();
  await advance(10_000);
  expect(answers.length).toBe(1);
  answers[0]?.give();
  await settle();
  await advance(5_000);
  expect(answers.length).toBe(2);
});

test("a failed run doesn't end the series", async () => {
  const log = console.error;
  console.error = () => {};
  let runs = 0;
  const job = coalesce(() => {
    runs++;
    return Promise.reject(new Error("offline"));
  }, 250);
  job.request();
  job.request();
  await settle();
  await advance(250);
  expect(runs).toBe(2);
  console.error = log;
});

test("stopping leaves no timer and no later run", async () => {
  let runs = 0;
  const job = coalesce(() => void runs++, 250);
  job.request();
  await settle();
  job.request();
  job.stop();
  expect(jest.getTimerCount()).toBe(0);
  job.request();
  await advance(5_000);
  expect(runs).toBe(1);
});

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
  await settle();
  asked[0]?.give("before the commit");
  await settle();

  // Another refetch is under way when the commit arrives. It may have read too early.
  void client.invalidateQueries({ queryKey: ["explorer"] });
  await settle();
  const done = refetchInTurn(client, { queryKey: ["explorer"] });
  await settle();
  expect(asked.length).toBe(2);
  expect(asked[1]?.signal.aborted).toBe(false);

  asked[1]?.give("maybe before the commit");
  await advance(0);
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
