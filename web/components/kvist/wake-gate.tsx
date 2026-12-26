import type { ReactNode } from "react";
import { PlayIcon } from "lucide-react";
import { useQueryClient } from "@tanstack/react-query";
import { api, type BranchListItem } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { formatMs } from "@/lib/format";
import { Section } from "./section";
import { statusLabel } from "./status";
import { toastError } from "./use-branch-actions";
import { isAwake, liveKey } from "./use-live-query";

/** Wakes every branch in the list that is asleep. */
export function useWake(views: BranchListItem[]) {
  const wake = api.branches.wake.useMutation({
    onSuccess: ({ branch, wakeMs }) => {
      toast.success(`Woke ${branch.branch.slug} in ${formatMs(wakeMs)}`);
    },
  });
  /** True when all of them are awake afterwards. */
  async function run(): Promise<boolean> {
    for (const { branch } of views.filter((view) => !isAwake(view))) {
      try {
        await wake.mutateAsync({ id: branch.id });
      } catch (error) {
        toastError(`Could not wake ${branch.slug}`)(error as Error);
        return false;
      }
    }
    return true;
  }
  return { run, isPending: wake.isPending };
}

function canWake({ branch: { status } }: BranchListItem): boolean {
  return status === "frozen" || status === "stopped";
}

/** `feature-x is frozen`, or `main and feature-x are asleep`. */
function describeAsleep(asleep: BranchListItem[]): string {
  const [first] = asleep;
  if (asleep.length === 1 && first) {
    return `${first.branch.slug} is ${statusLabel(first.branch.status).toLowerCase()}`;
  }
  return `${asleep.map((view) => view.branch.slug).join(" and ")} are asleep`;
}

/** Asks before waking, so opening a tab keeps a sleeping branch asleep. */
export function WakeGate({
  views,
  reason,
  action,
}: {
  views: BranchListItem[];
  /** Why this needs a running server. */
  reason: string;
  action: string;
}) {
  const wake = useWake(views);
  const asleep = views.filter((view) => !isAwake(view));
  const isWakeable = asleep.every(canWake);
  const isCold = asleep.some((view) => view.branch.status === "stopped");
  return (
    <Section>
      <div className="flex flex-col items-start gap-3 p-6">
        <div>
          <h2 className="text-sm font-medium">{describeAsleep(asleep)}</h2>
          <p className="mt-1 max-w-prose text-sm text-muted-foreground">
            {reason}{" "}
            {isWakeable
              ? `Waking takes ${isCold ? "about 25 ms" : "about 2 ms"}.`
              : "It shows up here once the branch is running."}
          </p>
        </div>
        {isWakeable ? (
          <Button size="sm" disabled={wake.isPending} onClick={wake.run}>
            <PlayIcon />
            {wake.isPending ? "Waking…" : action}
          </Button>
        ) : null}
      </div>
    </Section>
  );
}

/**
 * Shows `children` while the branches run. If one falls asleep later, what was
 * already loaded stays readable under a notice. `query` is the main thing the
 * children load.
 */
export function LiveGate({
  views,
  query: [procedure, input],
  children,
  ...prompt
}: {
  views: BranchListItem[];
  query: [procedure: { name: string }, input: unknown];
  reason: string;
  action: string;
  children: ReactNode;
}) {
  const state = useQueryClient().getQueryState(liveKey(procedure, input));
  const asleep = views.filter((view) => !isAwake(view));
  if (asleep.length > 0 && state?.data === undefined) {
    return <WakeGate views={views} {...prompt} />;
  }
  return (
    <div className="flex min-w-0 flex-col gap-4">
      {asleep.length > 0 ? (
        <AsleepNotice views={views} loadedAt={state?.dataUpdatedAt ?? 0} />
      ) : null}
      {children}
    </div>
  );
}

function AsleepNotice({ views, loadedAt }: { views: BranchListItem[]; loadedAt: number }) {
  const wake = useWake(views);
  const asleep = views.filter((view) => !isAwake(view));
  return (
    <div
      role="status"
      className="flex min-h-10 flex-wrap items-center justify-between gap-x-4 gap-y-2 rounded-lg border border-frozen/25 bg-frozen/[0.06] py-1.5 pr-2 pl-4 text-xs"
    >
      <p>
        {describeAsleep(asleep)}.{" "}
        <span className="text-muted-foreground tabular-nums">
          This was loaded at {new Date(loadedAt).toLocaleTimeString()}.
        </span>
      </p>
      {asleep.every(canWake) ? (
        <Button variant="outline" size="xs" disabled={wake.isPending} onClick={wake.run}>
          <PlayIcon />
          {wake.isPending ? "Waking…" : "Wake"}
        </Button>
      ) : null}
    </div>
  );
}
