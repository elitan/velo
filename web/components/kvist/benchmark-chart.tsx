import type { BenchmarkStep } from "northstack";
import { formatMs, strategyLabel } from "@/lib/format";
import { cn } from "@/lib/utils";
import type { BenchmarkRow } from "./benchmark-steps";

/** Round ticks from zero that cover `max` in four or five steps. */
function axisTicks(max: number): number[] {
  const safeMax = Math.max(max, 0.01);
  const rough = safeMax / 4;
  const magnitude = 10 ** Math.floor(Math.log10(rough));
  const step = ([1, 2, 2.5, 5, 10].find((m) => m * magnitude >= rough) ?? 10) * magnitude;
  const count = Math.ceil(safeMax / step);
  return Array.from({ length: count + 1 }, (_, i) => Number((i * step).toPrecision(3)));
}

/** One unit for the whole axis: microseconds once every tick fits under a millisecond. */
function axisLabel(tick: number, domain: number): string {
  const [value, unit] = domain <= 1 ? [Math.round(tick * 1000), "µs"] : [tick, "ms"];
  return tick === 0 ? `0 ${unit}` : String(value);
}

// The label column, the bars, and the value column. The gridlines and the axis line up with these.
const COLUMNS = "md:grid-cols-[16rem_minmax(0,1fr)]";
const BAR_AREA = "left-0 right-24 md:left-[17.5rem]";

export function BenchmarkChart({
  rows,
  steps,
  pending,
}: {
  rows: BenchmarkRow[];
  steps: BenchmarkStep[] | undefined;
  pending: boolean;
}) {
  const measured = new Map(steps?.map((step) => [step.id, step]));
  const ticks = axisTicks(
    Math.max(...rows.map((r) => Math.max(r.typicalMs, measured.get(r.id)?.durationMs ?? 0))),
  );
  const domain = ticks[ticks.length - 1] ?? 100;
  const at = (ms: number) => `${Math.min((ms / domain) * 100, 100)}%`;

  return (
    <div className="p-4" aria-busy={pending}>
      <div className="relative">
        <div aria-hidden="true" className={cn("absolute inset-y-0 max-md:hidden", BAR_AREA)}>
          {ticks.map((tick) => (
            <span
              key={tick}
              className={cn(
                "absolute inset-y-0 w-px",
                tick === 0 ? "bg-foreground/20" : "bg-foreground/[0.06]",
              )}
              style={{ left: at(tick) }}
            />
          ))}
        </div>
        <ol className="relative flex flex-col">
          {rows.map(({ id, label, about, typicalMs }) => {
            const step = measured.get(id);
            return (
              <li key={id} className={cn("grid items-center gap-x-6 gap-y-1 py-2.5", COLUMNS)}>
                <div className="min-w-0">
                  <p className="text-sm font-medium">{label}</p>
                  <p className="text-xs text-muted-foreground tabular-nums">
                    {step ? withoutTotal(step.detail) : about}
                  </p>
                </div>
                <div className="flex items-center">
                  <div aria-hidden="true" className="relative h-7 min-w-0 flex-1">
                    <span
                      title={step ? strategyLabel(step.strategy) : undefined}
                      className={cn(
                        "absolute top-2 left-0 h-3 min-w-0.5 rounded-r-sm transition-[width,opacity,background-color] duration-500 ease-out",
                        step ? "bg-live" : "bg-foreground/10",
                        pending && (step ? "opacity-40" : "animate-pulse"),
                      )}
                      style={{ width: at(step?.durationMs ?? typicalMs) }}
                    />
                    <span
                      title={`Typically ${formatMs(typicalMs)}`}
                      className="absolute top-1 h-5 w-0.5 -translate-x-px rounded-full bg-foreground/70"
                      style={{ left: at(typicalMs) }}
                    />
                  </div>
                  <p className="w-24 shrink-0 text-right font-mono text-sm whitespace-nowrap tabular-nums">
                    {step ? (
                      <span className={cn("font-medium", pending && "opacity-40")}>
                        {formatMs(step.durationMs)}
                      </span>
                    ) : (
                      <span className="text-xs text-muted-foreground">
                        <span className="sr-only">Typically </span>~{typicalLabel(typicalMs)}
                      </span>
                    )}
                  </p>
                </div>
              </li>
            );
          })}
        </ol>
      </div>
      <div aria-hidden="true" className="relative h-6 max-md:hidden">
        <div className={cn("absolute inset-y-0 font-mono text-xs text-muted-foreground tabular-nums", BAR_AREA)}>
          {ticks.map((tick) => (
            <span
              key={tick}
              className="absolute top-1.5 -translate-x-1/2 whitespace-nowrap first:translate-x-0"
              style={{ left: at(tick) }}
            >
              {axisLabel(tick, domain)}
            </span>
          ))}
        </div>
      </div>
      <p className="mt-4 flex items-center gap-2 text-xs text-muted-foreground">
        <span aria-hidden="true" className="h-3.5 w-0.5 shrink-0 rounded-full bg-foreground/70" />
        Typical latency on this engine. Your disk and CPU decide the rest.
      </p>
    </div>
  );
}

/** Some steps repeat their total in the detail, as in `Immutable commit pin (21.3 µs)`. */
function withoutTotal(detail: string): string {
  return detail.replace(/ \([\d.]+ µs[^)]*\)$/, "").replace(" -> ", " → ");
}

/** A round figure, so it doesn't read as a measurement. */
function typicalLabel(ms: number): string {
  return ms < 1 ? `${Math.round(ms * 1000)} µs` : `${ms} ms`;
}
