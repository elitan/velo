import type { ReactNode } from "react";
import { ExternalLinkIcon } from "lucide-react";
import { api } from "northstack";
import { Button } from "@/components/ui/button";
import { formatDuration, shortPgVersion } from "@/lib/format";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";

export function EngineConfigSection() {
  return (
    <Section
      title="Engine and proxy"
      description="Read from the environment when Velo starts. Change a variable, then restart."
      actions={
        <Button variant="outline" size="sm" asChild>
          <a href="/_admin" target="_blank" rel="noreferrer">
            Ops console
            <ExternalLinkIcon />
          </a>
        </Button>
      }
    >
      <PanelBoundary fallback={<SkeletonRows rows={6} />}>
        <EngineConfig />
      </PanelBoundary>
    </Section>
  );
}

function EngineConfig() {
  const o = api.system.overview.useQuery(null);
  const rows: Array<{ label: string; value: ReactNode; env?: string }> = [
    { label: "Proxy host", value: o.proxyHost, env: "VELO_PROXY_HOST" },
    { label: "Proxy port", value: o.proxyPort, env: "VELO_PROXY_PORT" },
    {
      label: "Storage driver",
      value: `${o.storageDriver}${o.isCow ? "" : " (no copy-on-write)"}`,
      env: "VELO_STORAGE",
    },
    {
      label: "Freeze after idle",
      value: o.freezeTimeoutSecs > 0 ? formatDuration(o.freezeTimeoutSecs) : "Off",
      env: "VELO_FREEZE_TIMEOUT_SECS",
    },
    {
      label: "Stop after idle",
      value: o.idleTimeoutSecs > 0 ? formatDuration(o.idleTimeoutSecs) : "Off",
      env: "VELO_IDLE_TIMEOUT_SECS",
    },
    { label: "Warm standby pool", value: o.warmPoolEnabled ? "On" : "Off" },
    { label: "Postgres", value: shortPgVersion(o.pgVersion) },
  ];
  return (
    <dl className="divide-y">
      {rows.map(({ label, value, env }) => (
        <div
          key={label}
          className="grid grid-cols-2 items-baseline gap-x-4 px-4 py-2.5 text-sm sm:grid-cols-3"
        >
          <dt className="text-muted-foreground">{label}</dt>
          <dd className="font-mono text-[0.8125rem] tabular-nums">{value}</dd>
          <dd className="hidden font-mono text-xs text-muted-foreground sm:block">{env}</dd>
        </div>
      ))}
    </dl>
  );
}
