import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { refreshUntil, steadyQuery } from "./steady-query";

beforeEach(() => void jest.useFakeTimers());
afterEach(() => {
  stop();
  jest.useRealTimers();
});

let stop = () => {};

const advance = async (ms: number) => {
  for (let i = 0; i < ms; i += 10) {
    jest.advanceTimersByTime(10);
    for (let n = 0; n < 20; n++) await Promise.resolve();
  }
};

/** A page that shows a list which takes `ms` to load. No answer comes while `isHung`. */
function page(ms: number, isHung = false) {
  const server = { value: 0, asked: 0, isHung };
  const { setConnected, ...options } = steadyQuery(["list"], (signal) => {
    server.asked++;
    const { value, isHung } = server;
    return new Promise<number>((resolve, reject) => {
      if (!isHung) setTimeout(() => resolve(value), ms);
      signal.addEventListener("abort", () => reject(signal.reason));
    });
  });
  // Retries are off outside a browser unless asked for.
  const client = new QueryClient({ defaultOptions: { queries: { retry: 2 } } });
  const query = new QueryObserver<number>(client, { ...options, staleTime: 10_000 });
  const seen: number[] = [];
  const unsubscribe = query.subscribe(({ data }) => {
    if (data !== undefined && data !== seen.at(-1)) seen.push(data);
  });
  stop = () => {
    unsubscribe();
    client.clear();
  };
  const change = () => {
    server.value++;
    void client.invalidateQueries({ queryKey: ["list"] });
  };
  return { server, client, query, seen, change, setConnected };
}

test("a list that changes faster than it loads still moves on", async () => {
  const { server, seen, change } = page(600);
  await advance(1_000);
  for (let i = 0; i < 100; i++) {
    change();
    await advance(100);
  }
  await advance(3_000);
  expect(seen.at(-1)).toBe(100);
  expect(seen.length).toBeGreaterThan(5);
  expect(server.asked).toBeLessThan(20);
});

test("a change during the first load isn't lost", async () => {
  const { server, seen, change } = page(600);
  await advance(300);
  change();
  await advance(400);
  expect(seen).toEqual([0]);
  await advance(700);
  expect(seen).toEqual([0, 1]);
  await advance(5_000);
  expect(server.asked).toBe(2);
});

test("a first load without changes asks once", async () => {
  const { server } = page(600);
  await advance(5_000);
  expect(server.asked).toBe(1);
});

test("a refetch that hangs when the connection drops is replaced on reconnect", async () => {
  const { server, client, seen, change, setConnected } = page(100);
  setConnected(true);
  await advance(500);
  server.isHung = true;
  change();
  await advance(1_000);
  setConnected(false);
  await advance(1_000);

  // As northstack does it: refetch everything first, then report the new state.
  server.isHung = false;
  server.value++;
  void client.invalidateQueries();
  setConnected(true);
  await advance(700);
  expect(seen).toEqual([0, 2]);
});

test("a first load that hangs when the connection drops is asked again soon after a reconnect", async () => {
  const { server, seen, setConnected } = page(100, true);
  setConnected(true);
  await advance(1_000);
  setConnected(false);
  server.isHung = false;
  setConnected(true);
  await advance(15_200);
  expect(seen).toEqual([0]);
});

test("reconnects during a slow first load neither fail it nor start it over", async () => {
  const { server, seen, setConnected } = page(12_000);
  setConnected(true);
  for (let i = 0; i < 6; i++) {
    await advance(1_500);
    setConnected(false);
    await advance(300);
    setConnected(true);
  }
  await advance(2_000);
  expect(seen).toEqual([0]);
  expect(server.asked).toBe(1);
});

test("one reconnect doesn't start a slow first load over", async () => {
  const { server, seen, setConnected } = page(12_000);
  setConnected(true);
  await advance(1_000);
  setConnected(false);
  setConnected(true);
  await advance(11_500);
  expect(seen).toEqual([0]);
  expect(server.asked).toBe(1);
});

test("giving up a first load after a reconnect isn't a failed try", async () => {
  const { server, seen, setConnected, query } = page(100, true);
  for (let i = 0; i < 4; i++) {
    setConnected(true);
    await advance(1_000);
    setConnected(false);
    await advance(100);
    setConnected(true);
    await advance(15_000 * 2 ** i);
  }
  expect(server.asked).toBe(5);
  expect(query.getCurrentResult()).toMatchObject({ status: "pending", failureCount: 0 });
  server.isHung = false;
  setConnected(false);
  setConnected(true);
  await advance(181_000);
  expect(seen).toEqual([0]);
});

test("waiting for a new item ends while changes keep coming", async () => {
  const { server, client, change } = page(600);
  await advance(1_000);
  const added = ++server.value;
  let isDone = false;
  const isThere = () => (client.getQueryData<number>(["list"]) ?? 0) >= added;
  void refreshUntil(client, isThere).then(() => (isDone = true));
  for (let i = 0; i < 20; i++) {
    change();
    await advance(100);
  }
  expect(isDone).toBe(true);
  expect(client.isFetching()).toBe(1);
  // Nothing is left listening.
  expect(client.getQueryCache().hasListeners()).toBe(false);
});

test("waiting for a new item ends when it can't be loaded", async () => {
  const client = new QueryClient();
  const query = new QueryObserver(client, {
    queryKey: ["list"],
    queryFn: () => Promise.reject(new Error("offline")),
    retry: false,
  });
  stop = query.subscribe(() => {});
  await advance(10);
  await refreshUntil(client, () => false);
  expect(client.getQueryCache().hasListeners()).toBe(false);
});
