import { describe, expect, test } from "bun:test";
import { isReadOnly, quoteIdent, toCsv, tokenizeSql } from "./sql";

describe("tokenizeSql", () => {
  test("gives back the exact input", () => {
    for (const sql of [
      "",
      "SELECT 1",
      "SELECT 'it''s', \"a\"\"b\" -- end",
      "SELECT 'open",
      '"open',
      "/* open",
      "/* a /* b */ c */ SELECT 1",
      "$tag$ body $$ $tag$ x",
      "$tag$ open",
      "E'\\'' || 'x'",
      "\u{1F980} 'å'\r\n\0",
    ]) {
      expect(tokenizeSql(sql).map((t) => t.text).join("")).toBe(sql);
    }
  });

  test("ends strings and comments where the server does", () => {
    const strings = (sql: string) =>
      tokenizeSql(sql).filter((t) => t.kind === "string").map((t) => t.text);
    expect(strings(String.raw`SELECT E'a\'b', 1`)).toEqual([String.raw`E'a\'b'`]);
    // A backslash is plain text in a normal string.
    expect(strings(String.raw`SELECT 'a\', 1`)).toEqual([String.raw`'a\'`]);
    // The E belongs to the name before the string.
    expect(strings(String.raw`SELECT date'a\', 1`)).toEqual([String.raw`'a\'`]);
    expect(tokenizeSql("/* a /* b */ c */ SELECT")[0]).toEqual({
      kind: "comment",
      text: "/* a /* b */ c */",
    });
    // Parameters are not dollar quotes, and neither is a dollar inside a name.
    expect(strings("SELECT $1, $2")).toEqual([]);
    expect(strings("SELECT a$b$, c$b$")).toEqual([]);
  });
});

describe("isReadOnly", () => {
  test("accepts one statement that reads", () => {
    for (const sql of [
      "select 1",
      "  SELECT 1 ;  ",
      "SELECT 'delete; drop'",
      'SELECT "update" FROM t',
      "-- delete\nSELECT 1; -- done",
      "WITH a AS (SELECT 1) SELECT * FROM a",
      "EXPLAIN SELECT 1",
      "SELECT $$ ; delete $$",
      String.raw`SELECT E'it\'s; delete'`,
    ]) {
      expect([sql, isReadOnly(sql)]).toEqual([sql, true]);
    }
  });

  test("refuses everything that could write", () => {
    for (const sql of [
      "",
      "DELETE FROM t",
      "SELECT 1; DELETE FROM t",
      "WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a",
      "SELECT nextval('s')",
      "EXPLAIN ANALYZE DELETE FROM t",
      String.raw`SELECT E'\''; DROP TABLE users --'`,
      String.raw`SELECT e'\\\''; DROP TABLE users --'`,
      "SELECT 1 /* /* */ ' */ ; DROP TABLE users -- '",
      "SELECT a$b$ FROM t; DROP TABLE users; SELECT a$b$",
      "SELECT $1$; DROP TABLE users; SELECT $1$",
    ]) {
      expect([sql, isReadOnly(sql)]).toEqual([sql, false]);
    }
  });
});

describe("quoteIdent", () => {
  test("quotes only what needs it", () => {
    for (const name of ["users", "_a1", "order_items", "name", "status"]) {
      expect(quoteIdent(name)).toBe(name);
    }
    for (const name of ["User", "1a", "a b", "", "näme", "a-b", 'a"b', "a;b"]) {
      expect(quoteIdent(name)).toBe(`"${name.replaceAll('"', '""')}"`);
    }
  });

  test("quotes every word that can't name a table", () => {
    const reserved =
      "all analyse analyze and any array as asc asymmetric authorization binary both case cast " +
      "check collate collation column concurrently constraint create cross current_catalog " +
      "current_date current_role current_schema current_time current_timestamp current_user " +
      "default deferrable desc distinct do else end except false fetch for foreign freeze from " +
      "full grant group having ilike in initially inner intersect into is isnull join lateral " +
      "leading left like limit localtime localtimestamp natural not notnull null offset on only " +
      "or order outer overlaps placing primary references returning right select session_user " +
      "similar some symmetric system_user table tablesample then to trailing true union unique " +
      "user using variadic verbose when where window with";
    for (const word of reserved.split(" ")) expect(quoteIdent(word)).toBe(`"${word}"`);
  });
});

test("toCsv tells NULL from an empty string, and quotes what it must", () => {
  const rows = [
    [null, "", "plain"],
    ['say "hi"', "a,b", "two\nlines"],
  ];
  expect(toCsv(["a", "b,c", "d"], rows)).toBe(
    'a,"b,c",d\n,"",plain\n"say ""hi""","a,b","two\nlines"',
  );
  expect(toCsv([], [])).toBe("");
});
