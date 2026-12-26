// Time zone math on top of Intl. Every `secs` is whole Unix seconds. A "wall"
// value is what a clock on the wall shows there, counted as if it were UTC.

const DAY = 86_400;

/** Offered when the browser can't list every zone. */
export const COMMON_ZONES = [
  "America/Los_Angeles",
  "America/Denver",
  "America/Chicago",
  "America/New_York",
  "America/Sao_Paulo",
  "Europe/London",
  "Europe/Berlin",
  "Europe/Stockholm",
  "Europe/Helsinki",
  "Africa/Johannesburg",
  "Asia/Dubai",
  "Asia/Kolkata",
  "Asia/Singapore",
  "Asia/Tokyo",
  "Australia/Sydney",
  "Pacific/Auckland",
];

export function detectTimeZone(): string {
  return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
}

export function isTimeZone(zone: string): boolean {
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: zone });
    return true;
  } catch {
    return false;
  }
}

/** Every IANA zone the browser knows, or the common ones. UTC is listed separately. */
export function listTimeZones(): string[] {
  const all = Intl.supportedValuesOf?.("timeZone") ?? COMMON_ZONES;
  return all.filter((zone) => zone !== "UTC");
}

const formatters = new Map<string, Intl.DateTimeFormat>();

function wallFormatter(zone: string): Intl.DateTimeFormat {
  let formatter = formatters.get(zone);
  if (!formatter) {
    formatter = new Intl.DateTimeFormat("en-US", {
      timeZone: zone,
      hourCycle: "h23",
      year: "numeric",
      month: "numeric",
      day: "numeric",
      hour: "numeric",
      minute: "numeric",
      second: "numeric",
    });
    formatters.set(zone, formatter);
  }
  return formatter;
}

/** What the clock in `zone` shows at this moment. */
export function toWall(secs: number, zone: string): number {
  const at: Partial<Record<Intl.DateTimeFormatPartTypes, number>> = {};
  for (const { type, value } of wallFormatter(zone).formatToParts(secs * 1000)) {
    at[type] = Number(value);
  }
  const { year = 1970, month = 1, day = 1, hour = 0, minute = 0, second = 0 } = at;
  return Date.UTC(year, month - 1, day, hour, minute, second) / 1000;
}

/** Seconds `zone` is ahead of UTC at this moment. */
export function zoneOffset(secs: number, zone: string): number {
  return toWall(secs, zone) - secs;
}

/**
 * The moments when the clock in `zone` shows `wall`, oldest first. Usually one.
 * Two when clocks go back over it, none when they jump past it.
 */
export function momentsAt(wall: number, zone: string): number[] {
  const offsets = new Set([zoneOffset(wall - DAY, zone), zoneOffset(wall + DAY, zone)]);
  return [...offsets]
    .map((offset) => wall - offset)
    .filter((secs) => toWall(secs, zone) === wall)
    .sort((a, b) => a - b);
}

/** One moment for a wall clock time. A time that was skipped moves past the gap. */
export function fromWall(wall: number, zone: string): number {
  return momentsAt(wall, zone)[0] ?? wall - zoneOffset(wall - DAY, zone);
}

/** `YYYY-MM-DDTHH:mm:ss` in `zone`, as `datetime-local` inputs expect. */
export function toWallInput(secs: number, zone: string): string {
  return new Date(toWall(secs, zone) * 1000).toISOString().slice(0, 19);
}

/** Reads a `datetime-local` value as a time in `zone`. NaN when it isn't complete. */
export function fromWallInput(text: string, zone: string): number {
  const wall = Math.floor(Date.parse(`${text}Z`) / 1000);
  return Number.isNaN(wall) ? NaN : fromWall(wall, zone);
}

/**
 * The moments up to `now` that a `datetime-local` value in `zone` can mean, oldest first.
 * Two when clocks went back over it, none when it is in the future or isn't complete.
 */
export function pastMoments(text: string, zone: string, now: number): number[] {
  const first = fromWallInput(text, zone);
  if (Number.isNaN(first)) return [];
  const all = momentsAt(toWall(first, zone), zone);
  return all.filter((secs) => secs <= now);
}

/** `UTC`, `UTC+1`, `UTC-3:30`. */
export function offsetLabel(secs: number, zone: string): string {
  const mins = Math.round(zoneOffset(secs, zone) / 60);
  if (mins === 0) return "UTC";
  const rest = Math.abs(mins) % 60;
  const hours = Math.floor(Math.abs(mins) / 60);
  return `UTC${mins < 0 ? "-" : "+"}${hours}${rest ? `:${String(rest).padStart(2, "0")}` : ""}`;
}

/** `America/New_York` reads better as `America/New York`. */
export function zoneName(zone: string): string {
  return zone.replaceAll("_", " ");
}

/** `2026-12-24T13:31:05Z`: exact, and pasteable into any tool. */
export function toUtcIso(secs: number): string {
  return new Date(secs * 1000).toISOString().replace(/\.\d+Z$/, "Z");
}
