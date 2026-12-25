import { api, type BranchView } from "northstack";
import { formatBytes, formatCount, plural, strategyLabel } from "@/lib/format";
import { ConnectCard } from "./connect-card";
import { MicroBar, Ms } from "./latency";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { ScaleRail } from "./scale-rail";
import { Section, Stat } from "./section";
import { TimeAgo } from "./time";

export function OverviewTab({ view }: { view: BranchView }) {
  const { branch } = view;
  return (
    <div className="flex flex-col gap-6">
      <ConnectCard connection={view.connection} />
      <dl className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border bg-border md:grid-cols-3 xl:grid-cols-6">
        <Stat label="Created in" detail={strategyLabel(branch.cloneStrategy)}>
          <Ms value={branch.lastCreateMs} />
        </Stat>
        <Stat
          label="Last wake"
          detail={
            branch.lastWakeMs === null ? "Has not slept yet" : <MicroBar value={branch.lastWakeMs} />
          }
        >
          <Ms value={branch.lastWakeMs} />
        </Stat>
        <Stat label="Connections" detail={`${formatCount(view.totalConnections)} since start`}>
          <span className="tabular-nums">{view.activeConnections} active</span>
        </Stat>
        <Stat label="Wakes" detail="Since Velo started">
          <span className="tabular-nums">{formatCount(view.wakeCount)}</span>
        </Stat>
        <Stat label="Logical size" detail="Shared blocks included">
          <span className="font-mono tabular-nums">
            {branch.logicalBytes > 0 ? formatBytes(branch.logicalBytes) : "–"}
          </span>
        </Stat>
        <Stat label="Last active" detail={plural(view.snapshotCount, "snapshot")}>
          <TimeAgo iso={branch.lastActiveAt} />
        </Stat>
      </dl>
      <PanelBoundary fallback={<SkeletonRows rows={2} />} className="rounded-lg border">
        <ScaleToZeroPanel view={view} />
      </PanelBoundary>
    </div>
  );
}

function ScaleToZeroPanel({ view: { branch } }: { view: BranchView }) {
  const { freezeTimeoutSecs, idleTimeoutSecs } = api.system.overview.useQuery(null);
  const isOff = branch.isRoot || !branch.autoScaleToZero;
  const description = branch.isRoot
    ? "The root branch never sleeps. Its children do, in two steps."
    : isOff
      ? "Off for this branch. It keeps running until you freeze or stop it."
      : "An idle branch sleeps in two steps. The next connection wakes it, with no change for the client.";
  return (
    <Section title="Scale to zero" description={description}>
      <ScaleRail
        freezeSecs={isOff && !branch.isRoot ? 0 : freezeTimeoutSecs}
        stopSecs={isOff && !branch.isRoot ? 0 : idleTimeoutSecs}
        current={branch.status}
      />
    </Section>
  );
}
