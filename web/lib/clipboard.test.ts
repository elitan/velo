import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import { copyToClipboard } from "./clipboard";

beforeEach(() => void jest.useFakeTimers());
afterEach(() => void jest.useRealTimers());

const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

/** A clipboard that takes a text or a promise of one, like the browser's. */
function clipboard() {
  const board = { text: "", isBlocked: false };
  const write = async (value: string | Promise<string>) => {
    const text = await value;
    if (board.isBlocked) throw new Error("not allowed");
    board.text = text;
  };
  return { board, write };
}

/** A text that the test lets arrive, or fail, by hand. */
function answer() {
  let give!: (text: string) => void;
  let fail!: (error: Error) => void;
  const promise = new Promise<string>((resolve, reject) => {
    give = resolve;
    fail = reject;
  });
  return { load: () => promise, give, fail };
}

test("a late answer doesn't replace what a newer click copied", async () => {
  const { board, write } = clipboard();
  const [main, dev] = [answer(), answer()];
  const first = copyToClipboard(main.load, write);
  const second = copyToClipboard(dev.load, write);
  dev.give("dev");
  expect(await second).toEqual({ status: "copied" });
  main.give("main");
  expect(await first).toEqual({ status: "superseded" });
  expect(board.text).toBe("dev");
});

test("a text that needs no loading counts as a newer click too", async () => {
  const { board, write } = clipboard();
  const main = answer();
  const first = copyToClipboard(main.load, write);
  expect(await copyToClipboard("plain", write)).toEqual({ status: "copied" });
  main.give("main");
  expect(await first).toEqual({ status: "superseded" });
  expect(board.text).toBe("plain");
});

test("only the latest click reports that it was blocked or failed", async () => {
  const { board, write } = clipboard();
  board.isBlocked = true;
  const [main, test1, dev] = [answer(), answer(), answer()];
  const first = copyToClipboard(main.load, write);
  const second = copyToClipboard(test1.load, write);
  const third = copyToClipboard(dev.load, write);
  dev.give("dev");
  expect(await third).toEqual({ status: "blocked", text: "dev" });
  main.give("main");
  test1.fail(new Error("offline"));
  expect(await first).toEqual({ status: "superseded" });
  expect(await second).toEqual({ status: "superseded" });
});

test("a load that hangs is given up", async () => {
  const { write } = clipboard();
  const result = copyToClipboard(
    (signal) =>
      new Promise((_, reject) => signal.addEventListener("abort", () => reject(signal.reason))),
    write,
  ).catch((error: Error) => error.message);
  jest.advanceTimersByTime(15_000);
  await settle();
  expect(await result).toBe("The server did not answer.");
});
