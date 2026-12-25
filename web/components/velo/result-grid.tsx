import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

/** Dense, scrollable rows of Postgres text values. */
export function ResultGrid({
  columns,
  rows,
  rowIds,
  className,
}: {
  columns: Array<{ name: string; detail?: ReactNode }>;
  rows: Array<Array<string | null>>;
  /** Physical row locations (`ctid`), shown as a quiet first column. */
  rowIds?: string[];
  className?: string;
}) {
  return (
    <div className={cn("overflow-auto", className)} tabIndex={0} role="region" aria-label="Rows">
      <table className="w-max min-w-full border-separate border-spacing-0 text-left font-mono text-xs">
        <thead className="sticky top-0 z-10 bg-card">
          <tr className="[&>th]:first:pl-4">
            {rowIds ? (
              <th scope="col" className="border-b px-3 py-2 align-top font-normal text-muted-foreground">
                ctid
              </th>
            ) : null}
            {columns.map((column, i) => (
              <th key={i} scope="col" className="border-b px-3 py-2 align-top font-medium whitespace-nowrap">
                {column.name}
                {column.detail ? (
                  <span className="block font-normal text-muted-foreground">{column.detail}</span>
                ) : null}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, r) => (
            <tr key={rowIds?.[r] ?? r} className="hover:bg-accent/40 [&>td]:first:pl-4">
              {rowIds ? (
                <td className="border-b border-border/60 px-3 py-1.5 whitespace-nowrap text-muted-foreground tabular-nums">
                  {rowIds[r]}
                </td>
              ) : null}
              {row.map((value, c) => (
                <td
                  key={c}
                  title={value ?? undefined}
                  className="max-w-96 truncate border-b border-border/60 px-3 py-1.5 tabular-nums"
                >
                  {value === null ? <NullBadge /> : value}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function NullBadge() {
  return (
    <span className="rounded-sm border border-dashed px-1 text-muted-foreground italic">NULL</span>
  );
}
