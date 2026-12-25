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
