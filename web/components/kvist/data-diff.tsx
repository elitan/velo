import { useState } from "react";
import { ChevronRightIcon } from "lucide-react";
import type { DataDiffOutput } from "northstack";
import { Button } from "@/components/ui/button";
import {
  type ColumnChange,
  type FieldChange,
  type RowChange,
  type TableDiff,
} from "@/lib/data-diff";
import { formatCount, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { NullValue } from "./result-grid";

/** Rows shown per table until asked for more. */
const ROWS_SHOWN = 20;

const SIGN = { added: "+", removed: "−", modified: "~" } as const;
const SIGN_LABEL = { added: "Added", removed: "Removed", modified: "Changed" } as const;
const SIGN_TONE = { added: "text-live", removed: "text-destructive", modified: "text-warn" } as const;
const ROW_TONE = { added: "bg-live/[0.07]", removed: "bg-destructive/[0.07]", modified: "" } as const;

type Kind = keyof typeof SIGN;

/** `+1 −1 ~2`. Zero counts are left out. */
export function ChangeCounts({ added, removed, modified }: Record<Kind, number>) {
  const counts = { added, removed, modified };
  if (added + removed + modified === 0) return null;
  return (
    <span className="inline-flex gap-2 font-mono text-xs tabular-nums">
      {(["added", "removed", "modified"] as const).map((kind) =>
        counts[kind] > 0 ? (
          <span key={kind} className={SIGN_TONE[kind]} title={`${SIGN_LABEL[kind]} rows`}>
            <span className="sr-only">{SIGN_LABEL[kind]} </span>
            <span aria-hidden="true">{SIGN[kind]}</span>
            {formatCount(counts[kind])}
          </span>
        ) : null,
      )}
    </span>
  );
}

export function TableDiffs({ tables, diff }: { tables: TableDiff[]; diff: DataDiffOutput }) {
  return (
    <div className="divide-y">
      {tables.map((table) => (
        <TableChanges key={table.name} table={table} />
      ))}
      {diff.truncated ? (
        <p className="px-4 py-3 text-xs text-warn">
          Only the first {formatCount(diff.rows.length)} differences are listed.
        </p>
      ) : null}
    </div>
  );
}

function TableChanges({ table }: { table: TableDiff }) {
  const [open, setOpen] = useState(true);
  const [showAll, setShowAll] = useState(false);
  const rows = showAll ? table.rows : table.rows.slice(0, ROWS_SHOWN);
  return (
    <section>
      <h3>
        <button
          type="button"
          aria-expanded={open}
          onClick={() => setOpen(!open)}
          className="flex min-h-10 w-full flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2 text-left outline-none hover:bg-muted/50 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
        >
          <ChevronRightIcon
            aria-hidden="true"
            className={cn("size-3.5 text-muted-foreground transition-transform", open && "rotate-90")}
          />
          <span className="font-mono text-[0.8125rem] font-medium break-all">{table.name}</span>
          {table.table ? (
            <span className={cn("text-xs", SIGN_TONE[table.table])}>
              {table.table === "added" ? "New table" : "Dropped table"}
            </span>
          ) : null}
          <ChangeCounts {...table} />
        </button>
      </h3>
      {open ? (
        <div className="pb-3">
          {table.columns.length > 0 ? <Columns columns={table.columns} /> : null}
          {rows.length > 0 ? (
            <ul className="font-mono text-xs leading-5">
              {rows.map((row, i) => (
                <RowLine key={i} row={row} />
              ))}
            </ul>
          ) : null}
          {table.rows.length > rows.length ? (
            <Button variant="ghost" size="xs" className="mt-1 ml-9" onClick={() => setShowAll(true)}>
              Show all {plural(table.rows.length, "row")}
            </Button>
          ) : null}
          {table.reshaped > 0 ? (
            <p className="px-4 pt-1.5 pl-11 text-xs text-muted-foreground">
              {plural(table.reshaped, "other row")} differ{table.reshaped === 1 ? "s" : ""} only by the
              column change. No values in {table.reshaped === 1 ? "it" : "them"} changed.
            </p>
          ) : null}
        </div>
      ) : null}
    </section>
  );
}

function Sign({ kind }: { kind: Kind }) {
  return (
    <span className={cn("w-4 shrink-0 text-center select-none", SIGN_TONE[kind])}>
      <span className="sr-only">{SIGN_LABEL[kind]}</span>
      <span aria-hidden="true">{SIGN[kind]}</span>
    </span>
  );
}

function Columns({ columns }: { columns: ColumnChange[] }) {
  return (
    <ul className="font-mono text-xs leading-5">
      {columns.map(({ kind, name, before, after }) => (
        <li key={name} className={cn("flex gap-3 px-4 py-1", ROW_TONE[kind])}>
          <Sign kind={kind} />
          <span className="min-w-0 break-words">
            <span className="text-muted-foreground">column </span>
            {name}{" "}
            <span className="text-muted-foreground">
              {kind === "modified" ? `${before} → ${after}` : (after ?? before)}
            </span>
          </span>
        </li>
      ))}
    </ul>
  );
}

function RowLine({ row }: { row: RowChange }) {
  // The key is already in front of an added or removed row.
  const fields = row.fields.filter(
    ({ name, before, after }) => row.kind === "modified" || row.key !== `${name} ${after ?? before}`,
  );
  return (
    <li className={cn("flex gap-3 px-4 py-1", ROW_TONE[row.kind])}>
      <Sign kind={row.kind} />
      {row.key ? (
        <span className="w-20 shrink-0 truncate text-muted-foreground tabular-nums" title={row.key}>
          {row.key}
        </span>
      ) : null}
      <span className="flex min-w-0 flex-wrap gap-x-4">
        {fields.map((field) => (
          <Field key={field.name} field={field} kind={row.kind} />
        ))}
      </span>
    </li>
  );
}

function Field({ field, kind }: { field: FieldChange; kind: Kind }) {
  const { name, before, after } = field;
  return (
    <span className="min-w-0 break-words">
      {name ? <span className="text-muted-foreground">{name} </span> : null}
      {kind === "modified" ? (
        <>
          <span className="text-destructive">
            <Value value={before} />
          </span>
          <span className="text-muted-foreground">
            <span className="sr-only"> became </span>
            <span aria-hidden="true"> → </span>
          </span>
          <span className="text-live">
            <Value value={after} />
          </span>
        </>
      ) : (
        <Value value={kind === "added" ? after : before} />
      )}
    </span>
  );
}

function Value({ value }: { value: string | null }) {
  if (value === null) return <NullValue />;
  if (value === "") return <span className="opacity-60">''</span>;
  return value.length > 160 ? <span title={value}>{value.slice(0, 160)}…</span> : value;
}
