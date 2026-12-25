import {
  forwardRef,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { SearchIcon, XIcon } from "lucide-react";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";

/** Space kept under a stream panel, matching the page's bottom gutter. */
const BOTTOM_GAP_PX = 24;
const MIN_HEIGHT_PX = 420;

/**
 * Sizes the element so it ends at the bottom of the viewport when the page is
 * scrolled to the top. Its list scrolls inside, so the toolbar never leaves.
 */
function useFillViewport<T extends HTMLElement>() {
  const ref = useRef<T>(null);
  const [height, setHeight] = useState<number | undefined>(undefined);

  useLayoutEffect(function fill() {
    const element = ref.current;
    if (!element) return;
    function measure() {
      if (!element) return;
      const top = element.getBoundingClientRect().top + window.scrollY;
      const next = Math.max(MIN_HEIGHT_PX, Math.floor(window.innerHeight - top - BOTTOM_GAP_PX));
      setHeight((current) => (current === next ? current : next));
    }
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(document.body);
    window.addEventListener("resize", measure);
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", measure);
    };
  }, []);

  return { ref, height };
}

/**
 * A bordered panel that fills the rest of the viewport: a fixed toolbar on
 * top, a scrolling body, and a status bar at the bottom.
 */
export function StreamPanel({
  toolbar,
  children,
  className,
}: {
  toolbar: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  const { ref, height } = useFillViewport<HTMLElement>();
  return (
    <section
      ref={ref}
      style={{ height }}
      className={cn(
        "flex min-h-[420px] min-w-0 flex-col overflow-hidden rounded-lg border bg-card",
        className,
      )}
    >
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b bg-card px-3 py-2.5">
        {toolbar}
      </div>
      <div className="relative flex min-h-0 flex-1 flex-col">{children}</div>
    </section>
  );
}

/** Status bar pinned under a stream's rows. */
export function StreamFooter({ children }: { children: ReactNode }) {
  return (
    <footer className="flex shrink-0 flex-wrap items-center justify-between gap-x-4 gap-y-1 border-t bg-muted/30 px-4 py-1.5 text-xs text-muted-foreground tabular-nums">
      {children}
    </footer>
  );
}

/** Keyboard hints for the status bar. Hidden on touch-sized screens. */
export function KeyHints({ hints }: { hints: ReadonlyArray<[string, string]> }) {
  return (
    <p className="hidden items-center gap-3 md:flex">
      {hints.map(([key, action]) => (
        <span key={key} className="flex items-center gap-1">
          <Kbd>{key}</Kbd>
          {action}
        </span>
      ))}
    </p>
  );
}

/** The scrolling region of a `StreamPanel`. Arrow keys and j/k move between rows. */
export const StreamBody = forwardRef<
  HTMLOListElement,
  { label: string; children: ReactNode; className?: string }
>(function StreamBody({ label, children, className }, ref) {
  return (
    <ol
      ref={ref}
      aria-label={label}
      onKeyDown={moveBetweenRows}
      className={cn("min-h-0 flex-1 overflow-auto overscroll-contain", className)}
    >
      {children}
    </ol>
  );
});

const ROW_SELECTOR = "[data-stream-row]";

function moveBetweenRows(event: KeyboardEvent<HTMLOListElement>) {
  const target = event.target as HTMLElement;
  if (!target.matches(ROW_SELECTOR)) return;
  const rows = Array.from(event.currentTarget.querySelectorAll<HTMLElement>(ROW_SELECTOR));
  const index = rows.indexOf(target);
  let next: number | null = null;
  if (event.key === "ArrowDown" || event.key === "j") next = index + 1;
  else if (event.key === "ArrowUp" || event.key === "k") next = index - 1;
  else if (event.key === "Home") next = 0;
  else if (event.key === "End") next = rows.length - 1;
  if (next === null) return;
  event.preventDefault();
  const row = rows[Math.max(0, Math.min(rows.length - 1, next))];
  row?.focus();
  row?.scrollIntoView({ block: "nearest" });
}

/** Marks an element as a keyboard stop in a `StreamBody`. Non-buttons also need `tabIndex={0}`. */
export const streamRow = { "data-stream-row": "" } as const;

/** Sticky day heading inside a `StreamBody`. */
export function DayDivider({ label, count }: { label: string; count?: string }) {
  return (
    <li
      role="presentation"
      className="sticky top-0 z-10 flex items-center gap-3 border-b bg-card/95 px-4 py-1.5 text-[0.6875rem] font-medium tracking-wide text-muted-foreground uppercase backdrop-blur-sm"
    >
      <span className="text-foreground/80">{label}</span>
      {count ? <span className="font-normal tracking-normal normal-case">{count}</span> : null}
    </li>
  );
}

/** Centered message in an empty stream. */
export function StreamEmpty({ children }: { children: ReactNode }) {
  return (
    <div className="flex flex-1 flex-col items-center justify-center gap-3 px-6 py-12 text-center text-sm text-muted-foreground">
      {children}
    </div>
  );
}

/** Thin bar along the top of the body while newer results load. */
export function StreamProgress({ active }: { active: boolean }) {
  return (
    <div
      aria-hidden="true"
      className={cn(
        "pointer-events-none absolute inset-x-0 top-0 z-20 h-0.5 overflow-hidden transition-opacity",
        active ? "opacity-100" : "opacity-0",
      )}
    >
      <div className="h-full w-1/3 animate-[stream-progress_1s_ease-in-out_infinite] bg-live/70" />
    </div>
  );
}

/**
 * Search box for a stream. `/` focuses it from anywhere on the page and
 * Escape clears it.
 */
export function StreamSearch({
  value,
  onChange,
  label,
  className,
}: {
  value: string;
  onChange: (value: string) => void;
  label: string;
  className?: string;
}) {
  const ref = useRef<HTMLInputElement>(null);

  useEffect(function slashToFocus() {
    function onKeyDown(event: globalThis.KeyboardEvent) {
      if (event.key !== "/" || event.metaKey || event.ctrlKey || event.altKey) return;
      const target = event.target as HTMLElement | null;
      if (target?.closest("input, textarea, select, [contenteditable=true], [role=dialog]")) return;
      event.preventDefault();
      ref.current?.focus();
      ref.current?.select();
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  return (
    <div className={cn("relative min-w-48 flex-1", className)}>
      <SearchIcon
        aria-hidden="true"
        className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground"
      />
      <Input
        ref={ref}
        type="text"
        role="searchbox"
        aria-label={label}
        placeholder={label}
        autoComplete="off"
        spellCheck={false}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Escape" && value) {
            event.preventDefault();
            onChange("");
          }
        }}
        className="h-8 pr-14 pl-8"
      />
      {value ? (
        <button
          type="button"
          aria-label="Clear search"
          onClick={() => {
            onChange("");
            ref.current?.focus();
          }}
          className="absolute top-1/2 right-1.5 flex size-5 -translate-y-1/2 items-center justify-center rounded-sm text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <XIcon className="size-3.5" />
        </button>
      ) : (
        <Kbd className="absolute top-1/2 right-2 -translate-y-1/2">/</Kbd>
      )}
    </div>
  );
}

export function Kbd({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <kbd
      className={cn(
        "pointer-events-none inline-flex h-5 min-w-5 items-center justify-center rounded border bg-muted/60 px-1 font-mono text-[0.625rem] font-medium text-muted-foreground",
        className,
      )}
    >
      {children}
    </kbd>
  );
}

/** A small on/off button for toolbar settings like wrapping or live tail. */
export function ToggleChip({
  pressed,
  onPressedChange,
  children,
  title,
}: {
  pressed: boolean;
  onPressedChange: (next: boolean) => void;
  children: ReactNode;
  title?: string;
}) {
  return (
    <button
      type="button"
      aria-pressed={pressed}
      title={title}
      onClick={() => onPressedChange(!pressed)}
      className={cn(
        "inline-flex h-8 items-center gap-1.5 rounded-md border px-2.5 text-xs font-medium whitespace-nowrap transition-colors outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 [&_svg]:size-3.5",
        pressed
          ? "border-live/40 bg-live/10 text-foreground"
          : "bg-background text-muted-foreground hover:bg-accent hover:text-foreground dark:border-input dark:bg-input/30",
      )}
    >
      {children}
    </button>
  );
}

/** Wraps every case-insensitive match of the search words in `<mark>`. */
export function Highlight({ text, query }: { text: string; query: string }) {
  const words = query
    .trim()
    .split(/\s+/)
    .filter(Boolean)
    .map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  if (words.length === 0) return <>{text}</>;
  const parts = text.split(new RegExp(`(${words.join("|")})`, "gi"));
  return (
    <>
      {parts.map((part, i) =>
        i % 2 === 1 ? (
          <mark key={i} className="rounded-[2px] bg-warn/25 text-foreground">
            {part}
          </mark>
        ) : (
          part
        ),
      )}
    </>
  );
}

/** `Today`, `Yesterday`, `Mon, Dec 22`, or with the year when it isn't this one. */
export function dayLabel(date: Date, now = new Date()): string {
  const start = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((start(now) - start(date)) / 86_400_000);
  if (days === 0) return "Today";
  if (days === 1) return "Yesterday";
  return date.toLocaleDateString(undefined, {
    weekday: "short",
    month: "short",
    day: "numeric",
    year: date.getFullYear() === now.getFullYear() ? undefined : "numeric",
  });
}

/** `14:03:27`, in the browser's zone. */
export function clockTime(date: Date): string {
  return date.toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });
}

/** Splits rows into runs that share a key, keeping their order. */
export function groupRuns<T>(rows: T[], keyOf: (row: T) => string): Array<{ key: string; rows: T[] }> {
  const runs: Array<{ key: string; rows: T[] }> = [];
  for (const row of rows) {
    const key = keyOf(row);
    const last = runs.at(-1);
    if (last && last.key === key) last.rows.push(row);
    else runs.push({ key, rows: [row] });
  }
  return runs;
}

/** Which rows are expanded, by id. */
export function useToggleSet() {
  const [open, setOpen] = useState<ReadonlySet<string>>(() => new Set());
  const toggle = useCallback((id: string) => {
    setOpen((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);
  return { open, toggle };
}
