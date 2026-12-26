import { expect, test } from "bun:test";
import { nextPath } from "./next-path";

const ORIGIN = "https://kvist.example";

test("goes back to the page that asked for a login", () => {
  expect(nextPath("?next=%2Fbranches%2F1%3Ftab%3Dsql%23x", ORIGIN)).toBe("/branches/1?tab=sql#x");
  expect(nextPath("?next=%2F", ORIGIN)).toBe("/");
  expect(nextPath("", ORIGIN)).toBe("/");
  expect(nextPath("?next=", ORIGIN)).toBe("/");
});

test("never leaves the site, whatever the link says", () => {
  for (const next of [
    "//evil.example",
    "/\\evil.example",
    "\\\\evil.example",
    "/\t/evil.example",
    "/\n/evil.example",
    " //evil.example",
    "https://evil.example/",
    "https:evil.example",
    "javascript:alert(1)",
    "https://kvist.example.evil.example/",
    "//",
    "http://[",
  ]) {
    const path = nextPath(`?next=${encodeURIComponent(next)}`, ORIGIN);
    expect([next, new URL(path, ORIGIN).origin]).toEqual([next, ORIGIN]);
    expect([next, path.startsWith("//")]).toEqual([next, false]);
  }
});

test("does not send a signed-in visitor back to the login page", () => {
  expect(nextPath("?next=%2Flogin", ORIGIN)).toBe("/");
  expect(nextPath("?next=%2Flogin%3Fnext%3D%252F", ORIGIN)).toBe("/");
});
