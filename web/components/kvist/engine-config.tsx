import type { ReactNode } from "react";
import { ExternalLinkIcon } from "lucide-react";
import { api } from "northstack";
import { Button } from "@/components/ui/button";
import { formatBytes, formatDuration, shortPgVersion } from "@/lib/format";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";

export function EngineConfigSection() {
  return (
    <Section
      title="Engine, security & proxy"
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
      <PanelBoundary fallback={<SkeletonRows rows={12} />}>
        <EngineConfig />
      </PanelBoundary>
    </Section>
  );
}

function EngineConfig() {
  const o = api.system.overview.useQuery(null);
  const rows: Array<{ label: string; value: ReactNode; env?: string }> = [
    { label: "Engine", value: "KvistDB (Native Rust CoW)" },
    {
      label: "Wire protocol",
      value: `PostgreSQL v3 (${shortPgVersion(o.pgVersion)})`,
    },
    { label: "Storage driver", value: o.storageDriver },
    {
      label: "Dashboard auth",
      value: o.authRequired ? "Required" : "Disabled (dev)",
      env: "KVIST_AUTH_DISABLED",
    },
    {
      label: "Branch passwords",
      value: o.postgresPasswordRequired ? "Per-branch SCRAM-SHA-256" : "Disabled (dev)",
      env: "KVIST_DB_AUTH_DISABLED",
    },
    {
      label: "Proxy bind",
      value: `${o.proxyBindHost.includes(":") && !o.proxyBindHost.startsWith("[") ? `[${o.proxyBindHost}]` : o.proxyBindHost}:${o.proxyBindPort}`,
      env: "KVIST_PROXY_HOST / KVIST_PROXY_PORT",
    },
    {
      label: "Proxy public host",
      value: o.proxyHost,
      env: "KVIST_PROXY_PUBLIC_HOST",
    },
    {
      label: "Proxy public port",
      value: o.proxyPort,
      env: "KVIST_PROXY_PUBLIC_PORT",
    },
    {
      label: "Proxy TLS",
      value: o.proxyTlsEnabled ? "Enabled" : "Off",
      env: "KVIST_PROXY_TLS_CERT",
    },
    {
      label: "S3 credentials",
      value: o.s3CredentialsConfigured ? "Configured" : "Not set",
      env: "KVIST_S3_ACCESS_KEY_ID",
    },
    {
      label: "Alert webhook",
      value: o.alertWebhookConfigured ? "Configured" : "Off",
      env: "KVIST_ALERT_WEBHOOK_URL",
    },
    {
      label: "Host disk free",
      value:
        o.diskAvailableBytes !== null
          ? `${formatBytes(o.diskAvailableBytes)} (${o.diskUsedPercent ?? 0}% used)`
          : "Unknown",
      env: "KVIST_MIN_FREE_DISK_MB",
    },
    {
      label: "Stop idle listener",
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
