import type { BranchStatus } from "northstack";
import { formatDuration } from "@/lib/format";
import { cn } from "@/lib/utils";
import { StatusDot } from "./status";

type Tier = {
  status: BranchStatus;
  name: string;
  when: string;
  cost: string;
  wake: string;
  tone: string;
};

/** The two scale-to-zero tiers in the order an idle branch passes through them. */
export function ScaleRail({
  freezeSecs,
  stopSecs,
  current,
}: {
  freezeSecs: number;
  stopSecs: number;
  current?: BranchStatus;
}) {
  const tiers: Tier[] = [
    {
      status: "running",
      name: "Running",
      when: "While connections are open",
      cost: "CPU and RAM in use",
      wake: "Already awake",
      tone: "border-live",
    },
    {
      status: "frozen",
      name: "Tier 1, frozen",
      when: freezeSecs > 0 ? `After ${formatDuration(freezeSecs)} idle` : "Only when you freeze it",
      cost: "0% CPU, RAM stays warm",
      wake: "Wakes in ~1.6 ms",
      tone: "border-frozen",
    },
    {
      status: "stopped",
      name: "Tier 2, stopped",
      when: stopSecs > 0 ? `After ${formatDuration(stopSecs)} idle` : "Only when you stop it",
      cost: "0% CPU, 0 MB RAM",
      wake: "Wakes in ~20–25 ms",
      tone: "border-idle",
    },
  ];
  return (
    <ol className="grid gap-px bg-border sm:grid-cols-3">
      {tiers.map((tier) => {
        const isCurrent = tier.status === current;
        return (
          <li
            key={tier.status}
            aria-current={isCurrent ? "step" : undefined}
            className="relative bg-card px-4 py-3"
          >
            {isCurrent ? (
              <span aria-hidden="true" className={cn("absolute inset-x-0 top-0 border-t-2", tier.tone)} />
            ) : null}
            <p className="flex items-center gap-2 text-sm font-medium">
              <StatusDot status={tier.status} />
              {tier.name}
              {isCurrent ? (
                <span className="ml-auto text-xs font-normal text-muted-foreground">Now</span>
              ) : null}
            </p>
            <ul className="mt-2 flex flex-col gap-0.5 text-xs text-muted-foreground tabular-nums">
              <li>{tier.when}</li>
              <li>{tier.cost}</li>
              <li className="text-foreground">{tier.wake}</li>
            </ul>
          </li>
        );
      })}
    </ol>
  );
}
