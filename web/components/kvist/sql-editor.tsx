import { useMemo, type KeyboardEvent } from "react";
import { tokenizeSql, type SqlTokenKind } from "@/lib/sql";
import { cn } from "@/lib/utils";

const TONE: Record<SqlTokenKind, string | undefined> = {
  keyword: "text-frozen",
  string: "text-warn",
  number: "text-warn",
  comment: "text-muted-foreground italic",
  plain: undefined,
};

// The colored copy and the real textarea share one grid cell, so they must wrap alike.
const TEXT =
  "col-start-1 row-start-1 m-0 min-w-0 border-0 px-4 py-3 font-mono text-base leading-6 break-words whitespace-pre-wrap md:text-[0.8125rem]";

/** A plain textarea with colored SQL underneath. It grows with its text; the parent scrolls. */
export function SqlEditor({
  value,
  onChange,
  onRun,
  className,
}: {
  value: string;
  onChange: (sql: string) => void;
  /** ⌘↵. Gets the selected text, or an empty string when nothing is selected. */
  onRun: (selection: string) => void;
  className?: string;
}) {
  const tokens = useMemo(() => tokenizeSql(value), [value]);

  function onKeyDown(event: KeyboardEvent<HTMLTextAreaElement>) {
    if (event.key !== "Enter" || !(event.metaKey || event.ctrlKey)) return;
    event.preventDefault();
    const { selectionStart, selectionEnd } = event.currentTarget;
    onRun(value.slice(selectionStart, selectionEnd));
  }

  return (
    <div
      className={cn(
        "overflow-y-auto has-focus-visible:ring-2 has-focus-visible:ring-ring/50 has-focus-visible:ring-inset",
        className,
      )}
    >
      <div className="grid min-h-full grid-cols-[minmax(0,1fr)]">
        <pre aria-hidden="true" className={cn(TEXT, "pointer-events-none")}>
          {tokens.map(({ kind, text }, i) => (
            <span key={i} className={TONE[kind]}>
              {text}
            </span>
          ))}
          {/* Gives a trailing empty line its height. */}
          {"\u200b"}
        </pre>
        <textarea
          aria-label="SQL"
          value={value}
          onChange={(event) => onChange(event.target.value)}
          onKeyDown={onKeyDown}
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          placeholder="SELECT 1;"
          className={cn(
            TEXT,
            "resize-none overflow-hidden bg-transparent text-transparent caret-foreground outline-none selection:bg-live/25 selection:text-transparent placeholder:text-muted-foreground",
          )}
        />
      </div>
    </div>
  );
}
