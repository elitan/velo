import { useState } from "react";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { cn } from "@/lib/utils";
import { CopyButton } from "./copy-button";
import { Section } from "./section";

type Endpoint = { id: string; method: "GET" | "POST"; path: string; about: string; curl: string };

function buildEndpoints(origin: string, project: string, slug: string): Endpoint[] {
  const auth = `  -H "Authorization: Bearer $VELO_API_KEY"`;
  const json = `  -H "Content-Type: application/json"`;
  const base = `${origin}/api/v1`;
  return [
    {
      id: "list",
      method: "GET",
      path: "/api/v1/branches",
      about: "Every branch with its state, latency and connection strings.",
      curl: [`curl ${base}/branches \\`, auth].join("\n"),
    },
    {
      id: "create",
      method: "POST",
      path: "/api/v1/branches",
      about: "Create a branch, for example one per pull request. Returns connection strings and timings.",
      curl: [
        `curl -X POST ${base}/branches \\`,
        `${auth} \\`,
        `${json} \\`,
        `  -d '{`,
        `    "name": "pr-142",`,
        `    "project": "${project}",`,
        `    "parent": "main",`,
        `    "strategy": "warm_standby",`,
        `    "ttlHours": 24`,
        `  }'`,
      ].join("\n"),
    },
    {
      id: "reset",
      method: "POST",
      path: "/api/v1/branches/{slug}/reset",
      about: "Replace a branch with a fresh copy of its parent. The connection string stays the same.",
      curl: [`curl -X POST ${base}/branches/${slug}/reset \\`, auth].join("\n"),
    },
    {
      id: "snapshot",
      method: "POST",
      path: "/api/v1/branches/{slug}/snapshots",
      about: "Capture a snapshot you can roll back to or branch from.",
      curl: [
        `curl -X POST ${base}/branches/${slug}/snapshots \\`,
        `${auth} \\`,
        `${json} \\`,
        `  -d '{"name":"before-migration"}'`,
      ].join("\n"),
    },
    {
      id: "openapi",
      method: "GET",
      path: "/api/v1/openapi.json",
      about: "The OpenAPI document, for client generators and agents. No key needed.",
      curl: `curl ${base}/openapi.json`,
    },
  ];
}

export function RestSnippets({ project, slug }: { project: string; slug: string }) {
  const [current, setCurrent] = useState("list");
  const endpoints = buildEndpoints(location.origin, project, slug);
  return (
    <Section
      title="REST API"
      description={
        <>
          Set <code className="font-mono text-foreground">VELO_API_KEY</code> in your shell, then
          paste.
        </>
      }
    >
      <Tabs
        orientation="vertical"
        value={current}
        onValueChange={setCurrent}
        className="grid gap-0 lg:grid-cols-[22rem_minmax(0,1fr)]"
      >
        <TabsList className="h-auto w-full flex-col items-stretch justify-start gap-0.5 rounded-none border-b bg-transparent p-2 lg:border-r lg:border-b-0">
          {endpoints.map(({ id, method, path }) => (
            <TabsTrigger
              key={id}
              value={id}
              className="h-8 flex-none justify-start gap-3 px-2 font-mono text-xs font-normal"
            >
              <span className={cn("w-8 text-left", method === "GET" ? "text-frozen" : "text-live")}>
                {method}
              </span>
              <span className="truncate">{path}</span>
            </TabsTrigger>
          ))}
        </TabsList>
        {endpoints.map(({ id, about, curl }) => (
          <TabsContent key={id} value={id} className="flex min-w-0 flex-col gap-3 p-4">
            <div className="flex items-start justify-between gap-4">
              <p className="text-sm text-muted-foreground">{about}</p>
              <CopyButton value={curl} label="curl command">
                Copy
              </CopyButton>
            </div>
            <pre className="overflow-x-auto rounded-md border bg-background p-3 font-mono text-[0.8125rem] leading-relaxed">
              {curl}
            </pre>
          </TabsContent>
        ))}
      </Tabs>
    </Section>
  );
}
