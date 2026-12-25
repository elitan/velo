import { useMemo, useState, type ReactNode } from "react";
import { ChevronLeftIcon, ChevronRightIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Sheet, SheetContent, SheetDescription, SheetTitle } from "@/components/ui/sheet";
import { formatCount } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";

type Column = { name: string; detail?: string };
type Row = Array<string | null>;

const NUMBER = /^-?\d+(\.\d+)?(e[+-]?\d+)?$/i;

/** Dense, scrollable rows of Postgres text values. A row opens to show every value in full. */
export function ResultGrid({
  columns,
  rows,
  offset = 0,
  className,
}: {
  columns: Column[];
  rows: Row[];
  /** How many rows come before these, for numbering. */
  offset?: number;
  className?: string;
}) {
  const [openRow, setOpenRow] = useState<number | null>(null);
  // Numbers line up on the right, so their size can be compared down a column.
  const isNumeric = useMemo(
    () =>
      columns.map((_, c) => {
        const values = rows.map((row) => row[c]).filter((value) => value != null);
        return values.length > 0 && values.every((value) => NUMBER.test(value));
      }),
    [columns, rows],
  );

  function onRowClick(index: number) {
    // Dragging over text to copy it isn't a click on the row.
    if (window.getSelection()?.toString()) return;
    setOpenRow(index);
  }

  return (
    <>
      <div
        className={cn(
          "overflow-auto outline-none focus-visible:ring-2 focus-visible:ring-ring/50 focus-visible:ring-inset",
          className,
        )}
        tabIndex={0}
        role="region"
        aria-label="Rows"
      >
        <table className="w-max min-w-full border-separate border-spacing-0 text-left font-mono text-xs">
          <thead className="sticky top-0 z-10 bg-card">
            <tr>
              <th scope="col" className="w-0 border-b py-2 pr-2 pl-4">
                <span className="sr-only">Row</span>
              </th>
              {columns.map((column, i) => (
                <th
                  key={i}
                  scope="col"
                  className={cn(
                    "border-b px-3 py-2 align-top font-medium whitespace-nowrap",
                    isNumeric[i] && "text-right",
                  )}
                >
                  {column.name}
                  {column.detail ? (
                    <span className="block font-normal text-muted-foreground">{column.detail}</span>
                  ) : null}
                </th>
              ))}
              {/* Takes the spare width, so short columns stay next to each other. */}
              <th aria-hidden="true" className="w-full border-b" />
            </tr>
          </thead>
          <tbody>
            {rows.map((row, r) => (
              <tr
                key={r}
                onClick={() => onRowClick(r)}
                className={cn(
                  "cursor-pointer hover:bg-accent/40 [&>td]:border-b [&>td]:border-border/60",
                  openRow === r && "bg-accent/60",
                )}
              >
                <td className="py-0 pr-2 pl-4 text-right">
                  <button
                    type="button"
                    aria-label={`Open row ${offset + r + 1}`}
                    className="rounded-sm px-1 text-muted-foreground/70 tabular-nums outline-none select-none focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    {formatCount(offset + r + 1)}
                  </button>
                </td>
                {row.map((value, c) => (
                  <td
                    key={c}
                    className={cn(
                      "max-w-96 truncate px-3 py-1.5 tabular-nums",
                      isNumeric[c] && "text-right",
                    )}
                  >
                    {value === null ? <NullValue /> : value}
                  </td>
                ))}
                <td aria-hidden="true" />
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <RowSheet
        columns={columns}
        rows={rows}
        offset={offset}
        index={openRow}
        onChange={setOpenRow}
      />
    </>
  );
}

function RowSheet({
  columns,
  rows,
  offset,
  index,
  onChange,
}: {
  columns: Column[];
  rows: Row[];
  offset: number;
  index: number | null;
  onChange: (index: number | null) => void;
}) {
  const row = index === null ? undefined : rows[index];
  return (
    <Sheet open={row !== undefined} onOpenChange={(open) => !open && onChange(null)}>
      <SheetContent className="w-full gap-0 sm:max-w-lg">
        <header className="flex h-14 shrink-0 items-center gap-2 border-b pr-12 pl-4">
          <SheetTitle className="text-sm tabular-nums">
            Row {formatCount(offset + (index ?? 0) + 1)}
          </SheetTitle>
          <SheetDescription className="sr-only">Every value in this row, in full</SheetDescription>
          <div className="ml-auto flex gap-1">
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label="Previous row"
              disabled={!index}
              onClick={() => onChange((index ?? 0) - 1)}
            >
              <ChevronLeftIcon />
            </Button>
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label="Next row"
              disabled={index === null || index >= rows.length - 1}
              onClick={() => onChange((index ?? 0) + 1)}
            >
              <ChevronRightIcon />
            </Button>
          </div>
        </header>
        <dl className="min-h-0 flex-1 divide-y overflow-y-auto">
          {columns.map((column, c) => (
            <div key={c} className="flex items-start gap-2 py-3 pr-2 pl-4">
              <div className="min-w-0 flex-1">
                <dt className="font-mono text-xs text-muted-foreground">
                  {column.name}
                  {column.detail ? <span className="opacity-70"> {column.detail}</span> : null}
                </dt>
                <dd className="mt-1 font-mono text-[0.8125rem] leading-relaxed break-words whitespace-pre-wrap">
                  <FullValue value={row?.[c] ?? null} />
                </dd>
              </div>
              {row?.[c] != null ? <CopyButton value={row[c]} label={column.name} /> : null}
            </div>
          ))}
        </dl>
      </SheetContent>
    </Sheet>
  );
}

function FullValue({ value }: { value: string | null }): ReactNode {
  if (value === null) return <NullValue />;
  if (value === "") return <span className="text-muted-foreground italic">empty</span>;
  if (!/^\s*[[{]/.test(value)) return value;
  try {
    // Kept as it was when reprinting would change it, for example by rounding a large number.
    const parsed: unknown = JSON.parse(value);
    const pretty = JSON.stringify(parsed, null, 2);
    return pretty.replace(/\s/g, "") === value.replace(/\s/g, "") ? pretty : value;
  } catch {
    return value;
  }
}

/** Dimmed and slanted, so it never reads as the text "NULL". */
export function NullValue() {
  return <span className="text-muted-foreground/60 italic">NULL</span>;
}
