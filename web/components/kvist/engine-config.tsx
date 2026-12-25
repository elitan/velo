import type { ReactNode } from "react";
import { ExternalLinkIcon } from "lucide-react";
import { api } from "northstack";
import { Button } from "@/components/ui/button";
import { formatDuration, shortPgVersion } from "@/lib/format";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { useIsNativeEngine } from "./use-native-engine";

export function EngineConfigSection() {
  return (
    <Section
      title="Engine and proxy"
      description="Read from the environment when Kvist starts. Change a variable, then restart."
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
  const isNative = useIsNativeEngine();
  const rows: Array<{ label: string; value: ReactNode; env?: string }> = [
    { label: "Engine", value: isNative ? "KvistDB" : "Postgres", env: "KVIST_ENGINE" },
    {
      label: isNative ? "Compatible with" : "Version",
      value: `Postgres ${shortPgVersion(o.pgVersion)}`,
    },
    { label: "Proxy host", value: o.proxyHost, env: "KVIST_PROXY_HOST" },
    { label: "Proxy port", value: o.proxyPort, env: "KVIST_PROXY_PORT" },
    {
      label: "Storage driver",
      value: `${o.storageDriver}${o.isCow ? "" : " (no copy-on-write)"}`,
      // The native engine brings its own storage.
      env: isNative ? undefined : "KVIST_STORAGE",
    },
    // Native branches have no process of their own to freeze or keep warm.
    ...(isNative
      ? []
      : [
          { label: "Warm standby pool", value: o.warmPoolEnabled ? "On" : "Off" },
          {
            label: "Freeze after idle",
            value: o.freezeTimeoutSecs > 0 ? formatDuration(o.freezeTimeoutSecs) : "Off",
            env: "KVIST_FREEZE_TIMEOUT_SECS",
          },
        ]),
    {
      label: "Stop after idle",
      value: o.idleTimeoutSecs > 0 ? formatDuration(o.idleTimeoutSecs) : "Off",
      env: "KVIST_IDLE_TIMEOUT_SECS",
    },
  ];
  return (
    <dl className="divide-y">
      {rows.map(({ label, value, env }) => (
        <div
          key={label}
          className="grid grid-cols-[minmax(0,1.6fr)_minmax(0,1fr)] items-baseline gap-x-4 px-4 py-2.5 text-sm sm:grid-cols-3"
        >
          <dt className="min-w-0 text-muted-foreground">
            {label}
            {env ? (
              <span className="mt-0.5 block font-mono text-xs break-all sm:hidden">{env}</span>
            ) : null}
          </dt>
          <dd className="font-mono text-[0.8125rem] tabular-nums">{value}</dd>
          <dd className="hidden font-mono text-xs text-muted-foreground sm:block">{env}</dd>
        </div>
      ))}
    </dl>
  );
}
