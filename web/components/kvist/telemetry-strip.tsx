import { ZapIcon } from "lucide-react";
import { api } from "northstack";
import { plural, shortPgVersion } from "@/lib/format";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { MicroBar, Ms } from "./latency";
import { Stat } from "./section";

export function TelemetryStrip() {
  const o = api.system.overview.useQuery(null);
  const formattedHost =
    o.proxyHost.includes(":") && !o.proxyHost.startsWith("[")
      ? `[${o.proxyHost}]`
      : o.proxyHost;
  const proxy = `${formattedHost}:${o.proxyPort}`;
  const isNative = o.storageDriver.startsWith("kvistdb");
  const showWarmPool = !isNative || o.warmPoolEnabled;
  return (
    <dl
      className={cn(
        "grid grid-cols-2 gap-px bg-border md:grid-cols-3",
        showWarmPool ? "xl:grid-cols-6" : "xl:grid-cols-5",
      )}
    >
      <Stat label={isNative ? "Wire protocol" : "Postgres"} detail={plural(o.projectCount, "project")}>
        <span className="font-mono tabular-nums">
          {isNative ? `PG ${shortPgVersion(o.pgVersion)}` : shortPgVersion(o.pgVersion)}
        </span>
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
      {showWarmPool ? (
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
      ) : null}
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
  return <div className="h-64 md:h-[171px] xl:h-[85px]" aria-hidden="true" />;
}
