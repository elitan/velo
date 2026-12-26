import { afterEach, describe, expect, setSystemTime, test } from "bun:test";
import {
  describePhases,
  formatAge,
  formatBytes,
  formatDateTime,
  formatDuration,
  formatMs,
  formatPercent,
  formatSavings,
  formatSpan,
  plural,
  previewSlug,
  shortPgVersion,
} from "./format";

afterEach(() => setSystemTime());

const plain = (text: string) => text.replaceAll("\u00a0", " ");

test("formatMs keeps three digits or so", () => {
  const cases: Array<[number, string]> = [
    [0, "0.00 ms"],
    [0.0271, "27 µs"],
    [1.619, "1.62 ms"],
    [9.996, "10.0 ms"],
    [22.41, "22.4 ms"],
    [99.96, "100 ms"],
    [184.4, "184 ms"],
    [999.6, "1.00 s"],
    [1240, "1.24 s"],
  ];
  for (const [ms, text] of cases) expect(plain(formatMs(ms))).toBe(text);
});

test("formatBytes moves to the next unit instead of showing 1024", () => {
  const cases: Array<[number, string]> = [
    [0, "0 B"],
    [1023, "1023 B"],
    [1024, "1.0 kB"],
    [10_230, "10 kB"],
    [1024 * 1024 - 1, "1.0 MB"],
    [5 * 1024 ** 3, "5.0 GB"],
    [3 * 1024 ** 5, "3072 TB"],
  ];
  for (const [bytes, text] of cases) expect(formatBytes(bytes)).toBe(text);
});

test("formatPercent rounds down, but not past the number itself", () => {
  const cases: Array<[number, string]> = [
    [100, "100%"],
    [99.99, "99.9%"],
    [64.1, "64.1%"],
    [(1001 / 1000) * 100, "100.1%"],
    [0.57 * 100, "57%"],
    [0, "0%"],
  ];
  for (const [pct, text] of cases) expect(formatPercent(pct)).toBe(text);
});

test("durations and spans use the units people say", () => {
  expect(formatDuration(-5)).toBe("0s");
  expect(formatDuration(59.6)).toBe("1m");
  expect(formatDuration(4800)).toBe("1h 20m");
  expect(formatDuration(6 * 86_400 + 23 * 3600)).toBe("6d 23h");
  expect(formatSpan(45)).toBe("45 seconds");
  expect(formatSpan(10 * 86_400)).toBe("10 days");
  expect(formatSpan(800 * 86_400)).toBe("2 years");
  expect(formatAge(3)).toBe("just now");
  expect(plural(1, "row")).toBe("1 row");
  expect(plural(1200, "query", "queries")).toBe("1,200 queries");
  expect(formatSavings(0, 0)).toBeNull();
  expect(formatSavings(25, 100)).toBe("75% saved");
});

describe("formatDateTime", () => {
  test("goes by the year in the zone it shows", () => {
    // New Year in Tokyo, still December in UTC and further west.
    setSystemTime(new Date("2026-06-01T00:00:00Z"));
    const iso = "2025-12-31T20:00:00Z";
    expect(formatDateTime(iso, "Asia/Tokyo")).not.toContain("2026");
    expect(formatDateTime(iso, "America/New_York")).toContain("2025");
    setSystemTime(new Date("2025-12-31T21:00:00Z"));
    expect(formatDateTime(iso, "Asia/Tokyo")).not.toContain("2026");
  });

  test("survives a time it can't read", () => {
    expect(formatDateTime("nonsense")).toBe("Invalid Date");
  });
});

test("previewSlug shows what the server makes of a name", () => {
  expect(previewSlug("  Fix Login! ")).toBe("fix-login-");
  expect(previewSlug("a.b/c_d-1")).toBe("a-b-c_d-1");
  // The server counts characters, so one emoji is one dash.
  expect(previewSlug("a\u{1F980}b")).toBe("a-b");
  expect(previewSlug("å")).toBe("-");
});

test("the rest", () => {
  expect(shortPgVersion("postgres (PostgreSQL) 18.6 (Homebrew)")).toBe("18.6");
  expect(shortPgVersion("dev")).toBe("dev");
  const none = { quiesce_ms: 0, clone_ms: 0, prepare_ms: 0, spawn_ms: 0, ready_ms: 0, total_ms: 0 };
  const phases = { ...none, strategy: "x", clone_ms: 1.2 } as unknown as Parameters<typeof describePhases>[0];
  expect(plain(describePhases(phases))).toBe("clone 1.20 ms");
});
