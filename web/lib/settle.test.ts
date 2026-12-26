import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { settle } from "./settle";

beforeEach(() => void jest.useFakeTimers());
afterEach(() => void jest.useRealTimers());

test("a burst runs once, after it goes quiet", () => {
  let runs = 0;
  const settled = settle(() => void runs++, 400, 5_000);
  for (let i = 0; i < 5; i++) {
    settled.request();
    jest.advanceTimersByTime(300);
  }
  expect(runs).toBe(0);
  jest.advanceTimersByTime(100);
  expect(runs).toBe(1);
  jest.advanceTimersByTime(60_000);
  expect(runs).toBe(1);
  expect(jest.getTimerCount()).toBe(0);
});

test("requests that never stop still run after the maximum wait", () => {
  let runs = 0;
  const settled = settle(() => void runs++, 400, 5_000);
  // Three a second for 30 seconds.
  for (let ms = 0; ms < 30_000; ms += 333) {
    settled.request();
    jest.advanceTimersByTime(333);
  }
  expect(runs).toBeGreaterThanOrEqual(5);
  expect(runs).toBeLessThanOrEqual(6);
  // The last request isn't lost either.
  const before = runs;
  settled.request();
  jest.advanceTimersByTime(400);
  expect(runs).toBe(before + 1);
});

test("stopping leaves no timer", () => {
  let runs = 0;
  const settled = settle(() => void runs++, 400, 5_000);
  settled.request();
  settled.stop();
  expect(jest.getTimerCount()).toBe(0);
  jest.advanceTimersByTime(10_000);
  expect(runs).toBe(0);
});
