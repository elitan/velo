import type { DiffLine, SchemaDiffResult } from "northstack";

export type Hunk = { header: string; lines: DiffLine[] };
export type HunkedDiff = { hunks: Hunk[]; added: number; removed: number };

/** Unchanged lines shown around each change, like git. */
const CONTEXT = 3;

const isBlank = (line: DiffLine) => line.content.trim() === "";
const isChange = (line: DiffLine) => line.kind !== "context";

/**
 * Cuts a full-file diff down to the parts that changed. pg_dump leaves runs of
 * blank lines between statements; they are squeezed to one and never counted.
 */
export function toHunks(all: DiffLine[]): HunkedDiff {
  const lines = all.filter((line, i) => {
    const before = all[i - 1];
    return !(isBlank(line) && (before === undefined || isBlank(before)));
  });
  const changes = lines.flatMap((line, i) => (isChange(line) && !isBlank(line) ? [i] : []));

  const ranges: Array<{ from: number; to: number }> = [];
  for (const i of changes) {
    const from = Math.max(0, i - CONTEXT);
    const to = Math.min(lines.length, i + CONTEXT + 1);
    const last = ranges.at(-1);
    if (last && from <= last.to) last.to = to;
    else ranges.push({ from, to });
  }

  return {
    hunks: ranges.map(({ from, to }) => ({
      header: hunkHeader(lines, from, to),
      lines: lines.slice(from, to),
    })),
    added: changes.filter((i) => lines[i]?.kind === "added").length,
    removed: changes.filter((i) => lines[i]?.kind === "removed").length,
  };
}

/** `@@ -12,7 +12,8 @@ CREATE TABLE public.users (`: where it is, and inside which statement. */
function hunkHeader(lines: DiffLine[], from: number, to: number): string {
  // Closest first.
  const above = lines.slice(0, from).reverse();
  function span(side: "baseLine" | "targetLine"): string {
    const inside = lines.slice(from, to).flatMap((line) => line[side] ?? []);
    const first = inside[0];
    if (first !== undefined) return `${first},${(inside.at(-1) ?? first) - first + 1}`;
    const before = above.find((line) => line[side] !== null)?.[side];
    return `${before ?? 0},0`;
  }
  // Only a hunk that starts mid-statement needs to say which one.
  const startsInside = /^\s+\S/.test(lines[from]?.content ?? "");
  const statement = startsInside
    ? above.find((line) => /^\S/.test(line.content))?.content
    : undefined;
  const position = `@@ -${span("baseLine")} +${span("targetLine")} @@`;
  return statement ? `${position} ${statement}` : position;
}

/** One row of a side-by-side diff. A side is null where only the other one has a line. */
export type SplitRow = { base: DiffLine | null; target: DiffLine | null };

/** What a line of SQL is about: `users` for `CREATE TABLE users (`, `email` for `email text`. */
function subject(line: DiffLine): string | undefined {
  return line.content.match(/^\s*(?:[A-Z]+\s+)*([\w".]+)/)?.[1];
}

/** Puts removed lines next to the added ones that took their place, matched by name first. */
export function toSplitRows(lines: DiffLine[]): SplitRow[] {
  const rows: SplitRow[] = [];
  let removed: DiffLine[] = [];
  let added: DiffLine[] = [];
  function pairUp(base: DiffLine[], target: DiffLine[]) {
    for (let i = 0; i < Math.max(base.length, target.length); i++) {
      rows.push({ base: base[i] ?? null, target: target[i] ?? null });
    }
  }
  function flush() {
    // Lines without a match so far start here.
    let base = 0;
    let target = 0;
    removed.forEach((line, i) => {
      const name = subject(line);
      const match =
        name === undefined ? -1 : added.findIndex((a, j) => j >= target && subject(a) === name);
      if (match === -1) return;
      pairUp(removed.slice(base, i), added.slice(target, match));
      rows.push({ base: line, target: added[match] ?? null });
      base = i + 1;
      target = match + 1;
    });
    pairUp(removed.slice(base), added.slice(target));
    removed = [];
    added = [];
  }
  for (const line of lines) {
    if (line.kind === "removed") removed.push(line);
    else if (line.kind === "added") added.push(line);
    else {
      flush();
      rows.push({ base: line, target: line });
    }
  }
  flush();
  return rows;
}

const PREFIX: Record<string, string> = { added: "+", removed: "-" };

export function linePrefix(line: DiffLine): string {
  return PREFIX[line.kind] ?? " ";
}

/** Plain text, ready to paste into a pull request. */
export function diffText(
  { baseLabel, targetLabel, database }: SchemaDiffResult,
  hunks: Hunk[],
): string {
  return [
    `--- ${baseLabel} (${database})`,
    `+++ ${targetLabel} (${database})`,
    ...hunks.flatMap(({ header, lines }) => [
      header,
      ...lines.map((line) => linePrefix(line) + line.content),
    ]),
    "",
  ].join("\n");
}
