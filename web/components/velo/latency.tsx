import { formatMs } from "@/lib/format";
import { cn } from "@/lib/utils";

/** A measured duration in tabular mono, or a dash when it was never measured. */
export function Ms({ value, className }: { value: number | null | undefined; className?: string }) {
  if (value === null || value === undefined) {
    return (
      <span className={cn("font-mono text-muted-foreground/60", className)}>
        <span aria-hidden="true">–</span>
        <span className="sr-only">not measured</span>
      </span>
    );
  }
  return (
    <span className={cn("font-mono whitespace-nowrap tabular-nums", className)}>
      {formatMs(value)}
    </span>
  );
}

/** Every micro bar shares this scale, so bars compare across rows and pages. */
export const MICRO_BAR_MAX_MS = 100;

/** A tiny linear bar, 0 to 100 ms. Slower operations fill it. */
export function MicroBar({ value, className }: { value: number | null; className?: string }) {
  if (value === null) return null;
  const pct = Math.min(100, Math.max(3, (value / MICRO_BAR_MAX_MS) * 100));
  return (
    <span
      aria-hidden="true"
      className={cn("block h-0.5 w-12 overflow-hidden rounded-full bg-foreground/10", className)}
    >
      <span className="block h-full rounded-full bg-live/80" style={{ width: `${pct}%` }} />
    </span>
  );
}
