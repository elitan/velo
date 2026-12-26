import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { inTurn } from "./in-turn";

beforeEach(() => void jest.useFakeTimers());
afterEach(() => void jest.useRealTimers());

const advance = async (ms: number) => {
  for (let i = 0; i < ms; i += 10) {
    jest.advanceTimersByTime(10);
    for (let n = 0; n < 20; n++) await Promise.resolve();
  }
};

/** A server that takes `ms` for each answer, and answers with what it knew when asked. */
function server(ms: number) {
  const log = { value: 0, asked: 0, aborted: 0, isDown: false };
  const request = (signal: AbortSignal) => {
    log.asked++;
    const { value, isDown } = log;
    return new Promise<number>((resolve, reject) => {
      if (!isDown) setTimeout(() => resolve(value), ms);
      signal.addEventListener("abort", () => {
        log.aborted++;
        reject(signal.reason);
      });
    });
  };
  return { log, request };
}

test("one request at a time is just a request", async () => {
  const { log, request } = server(400);
  const early: number[] = [];
  const ask = inTurn(request, (n) => early.push(n));
  for (log.value = 1; log.value <= 3; log.value++) {
    const answer = ask();
    await advance(500);
    expect(await answer).toBe(log.value);
  }
  expect(log.asked).toBe(3);
  expect(early).toEqual([]);
});

test("a burst starts over and only the last request is answered", async () => {
  const { log, request } = server(400);
  const ask = inTurn(request, () => {});
  void ask().catch(() => {});
  await advance(20);
  log.value = 1;
  const last = ask();
  await advance(400);
  expect(await last).toBe(1);
  expect(log).toMatchObject({ asked: 2, aborted: 1 });
});

test("who asks while a request is busy shares the next one, which sees every change", async () => {
  const { log, request } = server(1_000);
  const early: number[] = [];
  const ask = inTurn(request, (n) => early.push(n));
  const first = ask();
  await advance(500);
  log.value = 1;
  const second = ask();
  await advance(100);
  log.value = 2;
  const third = ask();
  expect(third).toBe(second);
  await advance(2_500);
  expect(await first).toBe(0);
  expect(await third).toBe(2);
  expect(early).toEqual([0]);
  expect(log).toMatchObject({ asked: 2, aborted: 0 });
});

test("a failed request doesn't hold up the next", async () => {
  let asked = 0;
  const ask = inTurn(async () => {
    await new Promise((resolve) => setTimeout(resolve, 400));
    if (++asked === 1) throw new Error("dropped");
    return asked;
  }, () => {});
  const first = ask().catch((error: Error) => error.message);
  await advance(300);
  const second = ask();
  await advance(2_000);
  expect(await first).toBe("dropped");
  expect(await second).toBe(2);
});

test("a connection that went silent is given up", async () => {
  const { log, request } = server(100);
  const ask = inTurn(request, () => {});
  log.isDown = true;
  const lost = ask().catch((error: Error) => error.message);
  await advance(1_000);
  log.isDown = false;
  const next = ask();
  await advance(31_000);
  expect(await lost).toBe("The server did not answer.");
  expect(await next).toBe(0);
});

test("a query that is invalidated faster than it is answered still moves on", async () => {
  const { log, request } = server(600);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const load = inTurn(request, (n) => client.setQueryData(["list"], n));
  const query = new QueryObserver<number>(client, { queryKey: ["list"], queryFn: load });
  const seen = new Set<number | undefined>();
  const stop = query.subscribe(({ data }) => void seen.add(data));
  await advance(1_000);
  for (log.value = 1; log.value < 100; log.value++) {
    void client.invalidateQueries({ queryKey: ["list"] });
    await advance(100);
  }
  void client.invalidateQueries({ queryKey: ["list"] });
  await advance(3_000);
  stop();
  client.clear();
  expect(query.getCurrentResult().data).toBe(100);
  expect(seen.size).toBeGreaterThan(5);
  expect(log.asked).toBeLessThan(20);
});
