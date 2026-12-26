import { expect, test } from "bun:test";
import { fromWallInput, isTimeZone, momentsAt, offsetLabel, pastMoments, toUtcIso, toWall, toWallInput } from "./timezone";

const at = (iso: string) => Date.parse(iso) / 1000;

test("a wall clock time comes back as the same moment, in any zone", () => {
  for (const zone of ["UTC", "Europe/Stockholm", "Asia/Kolkata", "Pacific/Auckland", "America/St_Johns"]) {
    for (const iso of ["2026-01-01T00:00:00Z", "2026-07-15T12:34:56Z", "2024-02-29T23:59:59Z"]) {
      const secs = at(iso);
      expect([zone, toUtcIso(fromWallInput(toWallInput(secs, zone), zone))]).toEqual([zone, iso]);
    }
  }
});

test("clocks that go back show an hour twice, and skip one going forward", () => {
  const zone = "Europe/Stockholm";
  const twice = momentsAt(toWall(at("2026-10-25T00:30:00Z"), zone), zone);
  expect(twice.map(toUtcIso)).toEqual(["2026-10-25T00:30:00Z", "2026-10-25T01:30:00Z"]);
  // 02:30 does not exist that night.
  expect(momentsAt(at("2026-03-29T02:30:00Z"), zone)).toEqual([]);
  expect(toUtcIso(fromWallInput("2026-03-29T02:30", zone))).toBe("2026-03-29T01:30:00Z");
});

test("unfinished input is not a time", () => {
  for (const text of ["", "2026-13-01T00:00", "nonsense"]) {
    expect([text, fromWallInput(text, "UTC")]).toEqual([text, NaN]);
  }
  expect(isTimeZone("Mars/Olympus")).toBe(false);
  expect(offsetLabel(at("2026-01-01T00:00:00Z"), "America/St_Johns")).toBe("UTC-3:30");
});

test("typed input gives every past moment it can mean", () => {
  const zone = "Europe/Stockholm";
  const meant = (text: string, now: string) => pastMoments(text, zone, at(now)).map(toUtcIso);
  const both = ["2026-10-25T00:25:00Z", "2026-10-25T01:25:00Z"];
  expect(meant("2026-10-25T02:25:00", "2026-10-25T01:30:00Z")).toEqual(both);
  // The second one has not happened yet.
  expect(meant("2026-10-25T02:25:00", "2026-10-25T00:30:00Z")).toEqual(both.slice(0, 1));
  // Skipped when clocks went forward.
  expect(meant("2026-03-29T02:30", "2026-04-01T00:00:00Z")).toEqual(["2026-03-29T01:30:00Z"]);
  expect(meant("2030-01-01T00:00", "2026-04-01T00:00:00Z")).toEqual([]);
  expect(meant("", "2026-04-01T00:00:00Z")).toEqual([]);
});
