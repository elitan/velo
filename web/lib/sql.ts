export type SqlTokenKind = "comment" | "string" | "number" | "keyword" | "plain";
export type SqlToken = { kind: SqlTokenKind; text: string };

const KEYWORDS = new Set(
  (
    "select from where and or not in is null as on join inner left right full outer cross lateral " +
    "group by order having limit offset union all distinct except intersect with recursive case when " +
    "then else end insert into values update set delete returning create alter drop table view index " +
    "schema database role add column constraint primary key foreign references unique check default " +
    "if exists begin commit rollback explain analyze show true false between like ilike asc desc " +
    "nulls first last interval cast using truncate grant revoke to of over partition filter for " +
    "conflict do nothing extension function trigger type cascade"
  ).split(" "),
);

/** Words Postgres does not take as a name without quotes, on top of the ones in `KEYWORDS`. */
const RESERVED = new Set(
  (
    "analyse any array asymmetric authorization binary both collate collation concurrently " +
    "current_catalog current_date current_role current_schema current_time current_timestamp " +
    "current_user deferrable fetch freeze initially isnull leading localtime localtimestamp " +
    "natural notnull only overlaps placing session_user similar some symmetric " +
    "system_user tablesample trailing user variadic verbose window"
  ).split(" "),
);

// In order: line comment, start of a block comment, string (escape, plain or dollar-quoted), quoted
// name, number, word. Every other character stands alone.
const TOKEN =
  /(--[^\n]*)|(\/\*)|([eE]'(?:[^'\\]|\\[\s\S]?|'')*(?:'|$)|'(?:[^']|'')*(?:'|$)|\$((?:[A-Za-z_\u0080-\uffff][\w\u0080-\uffff]*)?)\$[\s\S]*?(?:\$\4\$|$))|("(?:[^"]|"")*(?:"|$))|(\b\d+(?:\.\d+)?\b)|([A-Za-z_\u0080-\uffff][\w$\u0080-\uffff]*)|[\s\S]/y;

/** Where the block comment that starts at `start` ends. They nest in Postgres. */
function commentEnd(sql: string, start: number): number {
  const mark = /\/\*|\*\//g;
  mark.lastIndex = start;
  let depth = 0;
  for (let found = mark.exec(sql); found; found = mark.exec(sql)) {
    depth += found[0] === "/*" ? 1 : -1;
    if (depth === 0) return mark.lastIndex;
  }
  return sql.length;
}

/** Splits SQL for coloring. Joining every `text` gives back the exact input. */
export function tokenizeSql(sql: string): SqlToken[] {
  const tokens: SqlToken[] = [];
  for (let at = 0; at < sql.length; ) {
    TOKEN.lastIndex = at;
    const match = TOKEN.exec(sql);
    if (!match) break;
    const [, line, block, string, , , number, word] = match;
    const end = block ? commentEnd(sql, at) : TOKEN.lastIndex;
    const text = sql.slice(at, end);
    at = end;
    const kind: SqlTokenKind = line || block
      ? "comment"
      : string
        ? "string"
        : number
          ? "number"
          : word && KEYWORDS.has(word.toLowerCase())
            ? "keyword"
            : "plain";
    const last = tokens.at(-1);
    if (last && last.kind === kind) last.text += text;
    else tokens.push({ kind, text });
  }
  return tokens;
}

const READS = /^\s*(select|with|show|explain|table|values)\b/i;
const WRITES =
  /\b(insert|update|delete|merge|into|create|alter|drop|truncate|grant|revoke|call|do|copy|refresh|nextval|setval)\b/i;

/**
 * True for one statement that only reads. A live query reruns on every commit,
 * so one that writes (`WITH … INSERT`, `SELECT 1; DELETE …`) would trigger itself.
 */
export function isReadOnly(sql: string): boolean {
  const code = tokenizeSql(sql)
    .map(({ kind, text }) => (kind === "comment" ? " " : kind === "string" ? "''" : text))
    .join("")
    .replace(/"(?:[^"]|"")*"/g, '""')
    .trim()
    .replace(/;\s*$/, "");
  return READS.test(code) && !WRITES.test(code) && !code.includes(";");
}

/** `"Name"` only where Postgres may need it. */
export function quoteIdent(name: string): string {
  return /^[a-z_][a-z0-9_]*$/.test(name) && !KEYWORDS.has(name) && !RESERVED.has(name)
    ? name
    : `"${name.replaceAll('"', '""')}"`;
}

export function toCsv(columns: string[], rows: Array<Array<string | null>>): string {
  const cell = (value: string | null) =>
    value === null ? "" : /[",\r\n]/.test(value) || value === "" ? `"${value.replaceAll('"', '""')}"` : value;
  return [columns, ...rows].map((row) => row.map(cell).join(",")).join("\n");
}
