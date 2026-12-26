import type { DataDiffRowView, MergeConflictView } from "northstack";

type Fields = Record<string, unknown>;

export type FieldChange = { name: string; before: string | null; after: string | null };
export type RowChange = {
  kind: "added" | "removed" | "modified";
  /** `id 42`, enough to recognise the row. */
  key: string | null;
  fields: FieldChange[];
};
export type ColumnChange = {
  kind: "added" | "removed" | "modified";
  name: string;
  before?: string;
  after?: string;
};
export type TableDiff = {
  name: string;
  /** Set when the whole table is new or gone. */
  table?: "added" | "removed";
  columns: ColumnChange[];
  rows: RowChange[];
  /** Rows that differ only because a column was added or dropped, with nothing in it. */
  reshaped: number;
  added: number;
  removed: number;
  modified: number;
};

/** A number as it was written. */
class Digits {
  constructor(readonly text: string) {}
}

/** Rows arrive as JSON objects. Numbers keep their exact digits, so large ids never blur together. */
function parseFields(value: string | null): Fields | null {
  if (value === null) return null;
  try {
    const parsed: unknown = JSON.parse(value, ((_key: string, v: unknown, ctx?: { source?: string }) =>
      typeof v === "number" ? new Digits(ctx?.source ?? String(v)) : v) as (
      key: string,
      v: unknown,
    ) => unknown);
    const isRow = parsed !== null && typeof parsed === "object" && !Array.isArray(parsed);
    return isRow && !(parsed instanceof Digits) ? (parsed as Fields) : null;
  } catch {
    return null;
  }
}

/** Only what the row itself holds: a column may be called `constructor`. */
function field(fields: Fields | null, name: string): unknown {
  return fields && Object.hasOwn(fields, name) ? fields[name] : undefined;
}

/** `JSON.stringify`, with the exact digits of every number. */
function toJson(value: unknown): string {
  if (value instanceof Digits) return value.text;
  if (Array.isArray(value)) return `[${value.map(toJson).join(",")}]`;
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  const fields = Object.entries(value).map(([name, v]) => `${JSON.stringify(name)}:${toJson(v)}`);
  return `{${fields.join(",")}}`;
}

/** A missing column and NULL look the same: nothing is stored either way. */
function show(value: unknown): string | null {
  if (value === null || value === undefined) return null;
  return typeof value === "object" ? toJson(value) : String(value);
}

function rowKey(fields: Fields | null): string | null {
  if (!fields) return null;
  const name = ["id", "uuid", "key", "slug"].find((n) => show(field(fields, n)) !== null);
  return name ? `${name} ${show(field(fields, name))}` : null;
}

function fieldNames(...rows: Array<Fields | null>): string[] {
  return [...new Set(rows.flatMap((row) => Object.keys(row ?? {})))];
}

function changedFields(before: string | null, after: string | null): FieldChange[] {
  const a = parseFields(before);
  const b = parseFields(after);
  // Not an object we understand: compare it as one value.
  if ((before !== null && !a) || (after !== null && !b)) return [{ name: "", before, after }];
  return fieldNames(a, b)
    .map((name) => ({ name, before: show(field(a, name)), after: show(field(b, name)) }))
    .filter((field) => field.before !== field.after);
}

/** `customers(id:int4, total:numeric(10,2))` to its columns. */
function parseColumns(value: string | null): Map<string, string> {
  const columns = new Map<string, string>();
  const body = value?.slice(value.indexOf("(") + 1, value.lastIndexOf(")")) ?? "";
  for (const part of body.split(/,(?![^(]*\))/)) {
    const at = part.indexOf(":");
    if (at > 0) columns.set(part.slice(0, at).trim(), part.slice(at + 1).trim());
  }
  return columns;
}

function changedColumns(before: string | null, after: string | null): ColumnChange[] {
  const a = parseColumns(before);
  const b = parseColumns(after);
  return [...new Set([...a.keys(), ...b.keys()])].flatMap((name): ColumnChange[] => {
    const was = a.get(name);
    const is = b.get(name);
    if (was === is) return [];
    const kind = was === undefined ? "added" : is === undefined ? "removed" : "modified";
    return [{ kind, name, before: was, after: is }];
  });
}

/** Groups a flat diff by table and reduces each row to the fields that differ. */
export function groupByTable(rows: DataDiffRowView[]): TableDiff[] {
  const tables = new Map<string, TableDiff>();
  for (const row of rows) {
    let table = tables.get(row.tableName);
    if (!table) {
      table = { name: row.tableName, columns: [], rows: [], reshaped: 0, added: 0, removed: 0, modified: 0 };
      tables.set(row.tableName, table);
    }
    const kind = row.change === "ADDED" ? "added" : row.change === "REMOVED" ? "removed" : "modified";
    if (row.kind === "schema") {
      if (kind !== "modified") table.table = kind;
      table.columns.push(...changedColumns(row.oldValue, row.newValue));
      continue;
    }
    const fields = changedFields(row.oldValue, row.newValue);
    if (kind === "modified" && fields.length === 0) {
      table.reshaped += 1;
      continue;
    }
    table[kind] += 1;
    table.rows.push({ kind, key: rowKey(parseFields(row.newValue ?? row.oldValue)), fields });
  }
  return [...tables.values()];
}

export type ConflictField = {
  name: string;
  base: string | null;
  target: string | null;
  source: string | null;
};

/** The fields both sides changed, or null when a side deleted the row or it can't be read as one. */
export function conflictFields(conflict: MergeConflictView): ConflictField[] | null {
  const base = parseFields(conflict.baseValue);
  const target = parseFields(conflict.targetValue);
  const source = parseFields(conflict.sourceValue);
  if (!target || !source) return null;
  const fields = fieldNames(target, source)
    .map((name) => ({
      name,
      base: show(field(base, name)),
      target: show(field(target, name)),
      source: show(field(source, name)),
    }))
    .filter((field) => field.target !== field.source);
  return fields.length > 0 ? fields : null;
}

export function conflictKey(conflict: MergeConflictView): string {
  return (
    rowKey(parseFields(conflict.targetValue ?? conflict.sourceValue ?? conflict.baseValue)) ??
    conflict.keyDesc
  );
}
