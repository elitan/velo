import { afterEach, beforeEach, expect, jest, test } from "bun:test";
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
  const log = { value: 0, asked: 0, aborted: 0 };
  const request = (signal: AbortSignal) => {
    log.asked++;
    const { value } = log;
    return new Promise<number>((resolve, reject) => {
      setTimeout(() => resolve(value), ms);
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
  const { ask } = inTurn(request, (n) => early.push(n));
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
  const { ask } = inTurn(request, () => {});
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
  const { ask } = inTurn(request, (n) => early.push(n));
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
  const { ask } = inTurn(async () => {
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

/** A server that never answers the requests that `hangs` picks. */
function flaky(hangs: (asked: number) => boolean, ms: number) {
  const log = { asked: 0, startedAt: [] as number[] };
  const request = (signal: AbortSignal) => {
    const asked = ++log.asked;
    log.startedAt.push(Date.now());
    return new Promise<number>((resolve, reject) => {
      if (!hangs(asked)) setTimeout(() => resolve(asked), ms);
      signal.addEventListener("abort", () => reject(signal.reason));
    });
  };
  return { log, request };
}

const outcome = (answer: Promise<number>) => answer.catch((error: Error) => error.message);

test("a silent request holds up the next one for five seconds, not longer", async () => {
  const { log, request } = flaky((asked) => asked === 1, 100);
  const { ask } = inTurn(request, () => {});
  const start = Date.now();
  const lost = outcome(ask());
  await advance(1_000);
  const next = ask();
  await advance(6_000);
  expect(await lost).toBe("The server did not answer.");
  expect(await next).toBe(2);
  expect((log.startedAt[1] ?? 0) - start).toBeLessThanOrEqual(6_600);
});

test("a silent request that nobody waits behind is given up too", async () => {
  const { request } = flaky(() => true, 0);
  const { ask } = inTurn(request, () => {});
  const lost = outcome(ask());
  await advance(29_000);
  expect(await Promise.race([lost, "busy"])).toBe("busy");
  await advance(2_000);
  expect(await lost).toBe("The server did not answer.");
});

test("a list that takes longer than the limit is given more time until it loads", async () => {
  const { log, request } = flaky(() => false, 50_000);
  const { ask } = inTurn(request, () => {});
  const first = outcome(ask());
  await advance(31_000);
  expect(await first).toBe("The server did not answer.");
  const second = outcome(ask());
  await advance(51_000);
  expect(await second).toBe(2);

  // Now it knows how slow this connection is, and changes don't cut it short.
  const third = outcome(ask());
  await advance(1_000);
  const fourth = outcome(ask());
  await advance(105_000);
  expect(await third).toBe(3);
  expect(await fourth).toBe(4);
  expect(log.asked).toBe(4);
});

test("a laptop that slept during a request doesn't make the next limit hours long", async () => {
  const { log, request } = flaky((asked) => asked > 1, 1_000);
  const { ask } = inTurn(request, () => {});
  const first = outcome(ask());
  await advance(500);
  jest.setSystemTime(Date.now() + 8 * 3_600_000);
  await advance(600);
  expect(await first).toBe(1);

  const second = outcome(ask());
  await advance(180_100);
  expect(await second).toBe("The server did not answer.");
  expect(log.asked).toBe(2);
});

test("a request from before a reconnect doesn't hold up the next one", async () => {
  const { request } = flaky((asked) => asked === 1, 100);
  const { ask, setConnected } = inTurn(request, () => {});
  setConnected(true);
  const lost = outcome(ask());
  await advance(1_000);
  setConnected(false);
  await advance(1_000);
  const next = ask();
  setConnected(true);
  await advance(700);
  expect(await lost).toBe("The connection was lost.");
  expect(await next).toBe(2);
});

test("connecting, and a request from after the loss, stop nothing", async () => {
  const { request } = flaky(() => false, 400);
  const { ask, setConnected } = inTurn(request, () => {});
  const first = outcome(ask());
  setConnected(false);
  setConnected(true);
  await advance(500);
  expect(await first).toBe(1);

  setConnected(false);
  const second = outcome(ask());
  setConnected(true);
  await advance(500);
  expect(await second).toBe(2);
});
