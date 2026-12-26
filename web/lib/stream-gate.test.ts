import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { streamGate } from "./stream-gate";

beforeEach(() => void jest.useFakeTimers());
afterEach(() => void jest.useRealTimers());

function setUp(isVisible = true) {
  const seen = { changes: 0 };
  const gate = streamGate(isVisible);
  gate.subscribe(() => void seen.changes++);
  return { gate, seen };
}

test("a visible tab holds the stream, and its first one has nothing to catch up on", () => {
  const { gate, seen } = setUp();
  expect(gate.isOpen()).toBe(true);
  gate.setStatus("idle");
  gate.setStatus("connecting");
  expect(gate.setStatus("open")).toBeUndefined();
  expect(gate.isOpen()).toBe(true);
  expect(seen.changes).toBe(0);
});

test("a hidden tab lets go of it, and catches up when it is back", () => {
  const { gate, seen } = setUp();
  gate.setStatus("open");
  gate.setVisible(false);
  expect(gate.isOpen()).toBe(false);
  expect(gate.setStatus("idle")).toBeUndefined();
  jest.advanceTimersByTime(60_000);
  expect(gate.isOpen()).toBe(false);
  expect(jest.getTimerCount()).toBe(0);

  gate.setVisible(true);
  expect(gate.isOpen()).toBe(true);
  expect(gate.setStatus("connecting")).toBeUndefined();
  expect(gate.setStatus("open")).toBe("back");
  expect(seen.changes).toBe(2);
  // The browser's own reconnect refetches by itself.
  gate.setStatus("reconnecting");
  expect(gate.setStatus("open")).toBeUndefined();
});

test("a tab opened in the background catches up when it is first looked at", () => {
  const { gate } = setUp(false);
  expect(gate.isOpen()).toBe(false);
  gate.setVisible(true);
  gate.setStatus("connecting");
  expect(gate.setStatus("open")).toBe("back");
});

test("a rejected stream is tried again until it works, less and less often", () => {
  const { gate } = setUp();
  gate.setStatus("open");
  gate.setStatus("reconnecting");
  const waits: number[] = [];
  for (let i = 0; i < 8; i++) {
    expect(gate.setStatus("idle")).toBe("refused");
    expect(gate.isOpen()).toBe(false);
    let wait = 0;
    for (; !gate.isOpen(); wait += 50) jest.advanceTimersByTime(50);
    waits.push(wait);
    gate.setStatus("connecting");
  }
  expect(waits[0]).toBeGreaterThanOrEqual(750);
  expect(waits[0]).toBeLessThanOrEqual(1_300);
  expect(waits[2]).toBeGreaterThan(waits[0]!);
  expect(Math.max(...waits)).toBeLessThanOrEqual(18_800);
  expect(waits.at(-1)).toBeGreaterThanOrEqual(11_250);
  expect(gate.setStatus("open")).toBe("back");

  // It worked, so the next time starts with a short wait again.
  gate.setStatus("idle");
  jest.advanceTimersByTime(1_300);
  expect(gate.isOpen()).toBe(true);
});

test("looking at the tab again doesn't wait for the next attempt", () => {
  const { gate } = setUp();
  gate.setStatus("connecting");
  gate.setStatus("idle");
  gate.setVisible(false);
  expect(jest.getTimerCount()).toBe(0);
  gate.setVisible(true);
  expect(gate.isOpen()).toBe(true);
});

test("stopping leaves no timer, and starting again is no failure", () => {
  const { gate } = setUp();
  gate.setStatus("open");
  gate.setStatus("idle");
  gate.stop();
  expect(jest.getTimerCount()).toBe(0);
  gate.setStatus("open");
  gate.stop();
  gate.setStatus("idle");
  expect(gate.isOpen()).toBe(true);
});
