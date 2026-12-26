import { describe, expect, test } from "bun:test";
import type { DataDiffRowView, MergeConflictView } from "northstack";
import { conflictFields, conflictKey, groupByTable } from "./data-diff";

function row(change: string, before: unknown, after: unknown, tableName = "t"): DataDiffRowView {
  const text = (v: unknown) => (v === null || typeof v === "string" ? v : JSON.stringify(v));
  return {
    kind: "data",
    change,
    tableName,
    oldValue: text(before),
    newValue: text(after),
  } as unknown as DataDiffRowView;
}

const only = (rows: DataDiffRowView[]) => groupByTable(rows)[0]!;

describe("groupByTable", () => {
  test("keeps only the fields that differ", () => {
    const table = only([row("MODIFIED", { id: 1, a: "x", b: 2 }, { id: 1, a: "y", b: 2 })]);
    expect(table).toMatchObject({ added: 0, removed: 0, modified: 1, reshaped: 0 });
    expect(table.rows[0]).toEqual({
      kind: "modified",
      key: "id 1",
      fields: [{ name: "a", before: "x", after: "y" }],
    });
  });

  test("keeps every digit of large numbers", () => {
    const { rows } = only([
      row("MODIFIED", '{"id":9007199254740993,"n":1.10}', '{"id":9007199254740993,"n":1.1}'),
      row("MODIFIED", '{"id":1,"n":9007199254740992}', '{"id":1,"n":9007199254740993}'),
    ]);
    expect(rows[0]!.key).toBe("id 9007199254740993");
    expect(rows[1]!.fields).toEqual([
      { name: "n", before: "9007199254740992", after: "9007199254740993" },
    ]);
  });

  test("shows a JSON value as it is", () => {
    const { rows, reshaped } = only([
      row("MODIFIED", '{"id":1,"doc":{"a":1}}', '{"id":1,"doc":{"a":"1"}}'),
      row("ADDED", null, '{"id":2,"doc":{"a":[1,2.50,9007199254740993],"b":null,"c":true}}'),
    ]);
    expect(reshaped).toBe(0);
    expect(rows[0]!.fields).toEqual([{ name: "doc", before: '{"a":1}', after: '{"a":"1"}' }]);
    expect(rows[1]!.fields[1]!.after).toBe('{"a":[1,2.50,9007199254740993],"b":null,"c":true}');
  });

  test("tells NULL from text that says null, and from nothing at all", () => {
    const { rows } = only([row("MODIFIED", { id: 1, v: null }, { id: 1, v: "null" })]);
    expect(rows[0]!.fields).toEqual([{ name: "v", before: null, after: "null" }]);
    // A dropped or added empty column changes no data.
    expect(only([row("MODIFIED", { id: 1 }, { id: 1, extra: null })]).reshaped).toBe(1);
  });

  test("copes with rows that are not objects, and with odd column names", () => {
    const { rows } = only([
      row("MODIFIED", "not json", "[1,2]"),
      row("ADDED", null, '{"__proto__":"p","constructor":"c","toString":"s"}'),
    ]);
    expect(rows[0]!.fields).toEqual([{ name: "", before: "not json", after: "[1,2]" }]);
    expect(rows[1]!.key).toBeNull();
    expect(rows[1]!.fields.map((f) => f.after)).toEqual(["p", "c", "s"]);
  });

  test("does not mistake a new column for something every object has", () => {
    const { rows } = only([row("MODIFIED", '{"id":1}', '{"id":1,"constructor":"c","toString":"s"}')]);
    expect(rows[0]!.fields.map((f) => f.before)).toEqual([null, null]);
  });

  test("lists the columns of a schema change", () => {
    const schema = (change: string, oldValue: string | null, newValue: string | null) =>
      ({ kind: "schema", change, tableName: "t", oldValue, newValue }) as unknown as DataDiffRowView;
    const table = only([schema("MODIFIED", "t(id:int4, n:numeric(10,2))", "t(id:int8, note:text)")]);
    expect(table.table).toBeUndefined();
    expect(table.columns).toEqual([
      { kind: "modified", name: "id", before: "int4", after: "int8" },
      { kind: "removed", name: "n", before: "numeric(10,2)", after: undefined },
      { kind: "added", name: "note", before: undefined, after: "text" },
    ]);
    expect(only([schema("ADDED", null, "t()")])).toMatchObject({ table: "added", columns: [] });
    expect(groupByTable([])).toEqual([]);
  });
});

describe("conflicts", () => {
  const conflict = (base: string | null, target: string | null, source: string | null) =>
    ({ keyDesc: "t/1", baseValue: base, targetValue: target, sourceValue: source }) as MergeConflictView;

  test("show the fields the two sides disagree on", () => {
    const both = conflict('{"id":1,"n":1,"d":{"x":1}}', '{"id":1,"n":2,"d":{"x":1}}', '{"id":1,"n":3,"d":{"x":"1"}}');
    expect(conflictFields(both)).toEqual([
      { name: "n", base: "1", target: "2", source: "3" },
      { name: "d", base: '{"x":1}', target: '{"x":1}', source: '{"x":"1"}' },
    ]);
    expect(conflictKey(both)).toBe("id 1");
  });

  test("fall back when a side deleted the row", () => {
    const deleted = conflict('{"id":1}', null, '{"id":1,"n":3}');
    expect(conflictFields(deleted)).toBeNull();
    expect(conflictKey(deleted)).toBe("id 1");
    expect(conflictKey(conflict(null, null, "?"))).toBe("t/1");
  });
});
