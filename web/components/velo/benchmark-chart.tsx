import type { BenchmarkStep } from "northstack";
import { formatMs, strategyLabel } from "@/lib/format";
import { cn } from "@/lib/utils";
import { Ms } from "./latency";

/** The six steps the server measures, with the latency Velo normally reaches. */
const STEPS = [
  { id: "warm_standby", label: "Warm Standby Promotion", typicalMs: 22 },
  { id: "checkpoint_cow", label: "Live COW Clone", typicalMs: 70 },
  { id: "tier1_thaw", label: "Tier-1 Frozen Wake + Query", typicalMs: 1.6 },
  { id: "tier2_cold_wake", label: "Tier-2 Cold Wake + Query", typicalMs: 22 },
  { id: "cow_snapshot", label: "COW Snapshot Capture", typicalMs: 7 },
  { id: "snapshot_rollback", label: "Atomic Snapshot Rollback", typicalMs: 66 },
];

/** Round ticks from zero that cover `max` in four or five steps. */
function axisTicks(max: number): number[] {
  const rough = max / 4;
  const magnitude = 10 ** Math.floor(Math.log10(rough));
  const step = ([1, 2, 2.5, 5, 10].find((m) => m * magnitude >= rough) ?? 10) * magnitude;
  return Array.from({ length: Math.ceil(max / step) + 1 }, (_, i) => i * step);
}

export function BenchmarkChart({
  steps,
  pending,
}: {
  steps: BenchmarkStep[] | undefined;
  pending: boolean;
}) {
  const measured = new Map(steps?.map((step) => [step.id, step]));
  const ticks = axisTicks(
    Math.max(...STEPS.map((s) => Math.max(s.typicalMs, measured.get(s.id)?.durationMs ?? 0))),
  );
  const domain = ticks[ticks.length - 1] ?? 100;
  const at = (ms: number) => `${(ms / domain) * 100}%`;

  return (
    <div className="p-4">
      <ol className="flex flex-col">
        {STEPS.map(({ id, label, typicalMs }) => {
          const step = measured.get(id);
          return (
            <li
              key={id}
              className="grid items-center gap-x-6 gap-y-1 py-2.5 md:grid-cols-[17rem_minmax(0,1fr)]"
            >
              <div className="min-w-0">
                <p className="text-sm font-medium">{label}</p>
                <p className="truncate text-xs text-muted-foreground tabular-nums" title={step?.detail}>
                  {step ? step.detail : `Typically ~${typicalMs} ms`}
                </p>
              </div>
              <div className="flex items-center gap-3">
                <div className="relative h-7 min-w-0 flex-1">
                  {ticks.map((tick) => (
                    <span
                      key={tick}
                      aria-hidden="true"
                      className="absolute -inset-y-2.5 w-px bg-foreground/[0.06]"
                      style={{ left: at(tick) }}
                    />
                  ))}
                  {step ? (
                    <span
                      aria-hidden="true"
                      title={`${strategyLabel(step.strategy)}: ${formatMs(step.durationMs)}`}
                      className={cn(
                        "absolute top-2 left-0 h-3 min-w-0.5 rounded-r-sm bg-live transition-[width,opacity] duration-500 ease-out",
                        pending && "opacity-40",
                      )}
                      style={{ width: at(step.durationMs) }}
                    />
                  ) : (
                    <span
                      aria-hidden="true"
                      className={cn(
                        "absolute top-2 left-0 h-3 min-w-0.5 rounded-r-sm bg-foreground/10",
                        pending && "animate-pulse",
                      )}
                      style={{ width: at(typicalMs) }}
                    />
                  )}
                  <span
                    aria-hidden="true"
                    className="absolute top-1 h-5 w-0.5 -translate-x-px bg-foreground/70"
                    style={{ left: at(typicalMs) }}
                  />
                </div>
                <Ms
                  value={step?.durationMs}
                  className={cn("w-20 text-right text-sm", step && "font-medium")}
                />
              </div>
            </li>
          );
        })}
      </ol>
      <div
        aria-hidden="true"
        className="hidden gap-x-6 md:grid md:grid-cols-[17rem_minmax(0,1fr)]"
      >
        <span />
        <div className="relative mr-[5.75rem] h-5 font-mono text-xs text-muted-foreground tabular-nums">
          {ticks.map((tick) => (
            <span
              key={tick}
              className="absolute top-1 -translate-x-1/2 whitespace-nowrap first:translate-x-0"
              style={{ left: at(tick) }}
            >
              {tick === 0 ? "0 ms" : tick}
            </span>
          ))}
        </div>
      </div>
      <p className="mt-4 flex items-center gap-2 text-xs text-muted-foreground">
        <span aria-hidden="true" className="h-3.5 w-0.5 bg-foreground/70" />
        Typical latency for this engine. Your disk and CPU decide the rest.
      </p>
    </div>
  );
}
