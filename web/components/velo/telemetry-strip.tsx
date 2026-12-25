import { ZapIcon } from "lucide-react";
import { api } from "northstack";
import { plural, shortPgVersion } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { MicroBar, Ms } from "./latency";
import { Stat } from "./section";

export function TelemetryStrip() {
  const o = api.system.overview.useQuery(null);
  const proxy = `${o.proxyHost}:${o.proxyPort}`;
  return (
    <dl className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border bg-border md:grid-cols-3 xl:grid-cols-6">
      <Stat label="Postgres" detail={plural(o.projectCount, "project")}>
        <span className="font-mono tabular-nums">{shortPgVersion(o.pgVersion)}</span>
      </Stat>
      <Stat label="Storage" detail={o.isCow ? "Copy-on-write" : "Full copies, slower clones"}>
        <span className="font-mono">{o.storageDriver}</span>
      </Stat>
      <Stat
        label="Proxy"
        detail={plural(o.activeProxyConnections, "active connection")}
      >
        <span className="flex h-5 items-center gap-1">
          <span className="truncate font-mono text-[0.8125rem] tabular-nums">{proxy}</span>
          <CopyButton value={proxy} label="proxy address" className="size-6" />
        </span>
      </Stat>
      <Stat
        label="Warm standbys"
        detail={o.warmPoolEnabled ? "Ready to promote" : "Pool is off"}
      >
        <span className="flex items-center gap-1.5">
          <ZapIcon
            aria-hidden="true"
            className={cn("size-3.5", o.warmStandbysReady > 0 ? "text-live" : "text-idle")}
          />
          <span className="tabular-nums">{o.warmStandbysReady} ready</span>
        </span>
      </Stat>
      <Stat label="Average create" detail={<MicroBar value={o.avgBranchCreateMs} />}>
        <Ms value={o.avgBranchCreateMs} />
      </Stat>
      <Stat label="Average wake" detail={<MicroBar value={o.avgWakeMs} />}>
        <Ms value={o.avgWakeMs} />
      </Stat>
    </dl>
  );
}

export function TelemetryStripFallback() {
  return <div className="h-[86px] rounded-lg border bg-card" aria-hidden="true" />;
}
