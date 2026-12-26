import { useState } from "react";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { CopyButton } from "./copy-button";
import { Section } from "./section";

type Endpoint = { id: string; method: "GET" | "POST" | "PATCH" | "DELETE"; path: string; about: string; curl: string };

// A made-up branch, the one the create example makes. These commands get pasted
// as they are, and two of them destroy data.
const EXAMPLE_SLUG = "pr-142";

function buildEndpoints(origin: string, project: string): Endpoint[] {
  const auth = `  -H "Authorization: Bearer $KVIST_API_KEY"`;
  const json = `  -H "Content-Type: application/json"`;
  const base = `${origin}/api/v1`;
  // Slugs repeat across projects, so say which one. Quoted, because shells read "?" as a pattern.
  const branch = (action = "") => `"${base}/branches/${EXAMPLE_SLUG}${action}?project=${project}"`;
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
        `    "name": "${EXAMPLE_SLUG}",`,
        `    "project": "${project}",`,
        `    "parent": "main",`,
        `    "ttlHours": 24`,
        `  }'`,
      ].join("\n"),
    },
    {
      id: "connection",
      method: "GET",
      path: "/api/v1/branches/{slug}/connection",
      about: "Fetch the copyable per-branch connection strings and SCRAM-SHA-256 password.",
      curl: [`curl ${branch("/connection")} \\`, auth].join("\n"),
    },
    {
      id: "rotate-password",
      method: "POST",
      path: "/api/v1/branches/{slug}/rotate-password",
      about: "Rotate a branch's database password and immediately drop open connections.",
      curl: [`curl -X POST ${branch("/rotate-password")} \\`, auth].join("\n"),
    },
    {
      id: "reset",
      method: "POST",
      path: "/api/v1/branches/{slug}/reset",
      about: "Replace a branch with a fresh copy of its parent. The connection string stays the same.",
      curl: [`curl -X POST ${branch("/reset")} \\`, auth].join("\n"),
    },
    {
      id: "snapshot",
      method: "POST",
      path: "/api/v1/branches/{slug}/snapshots",
      about: "Capture a snapshot you can roll back to or branch from.",
      curl: [
        `curl -X POST ${branch("/snapshots")} \\`,
        `${auth} \\`,
        `${json} \\`,
        `  -d '{"name":"before-migration"}'`,
      ].join("\n"),
    },
    {
      id: "query",
      method: "POST",
      path: "/api/v1/branches/{slug}/query",
      about: "Run SQL on a branch. A read key can only run SQL that reads.",
      curl: [
        `curl -X POST ${branch("/query")} \\`,
        `${auth} \\`,
        `${json} \\`,
        `  -d '{"sql":"SELECT 1"}'`,
      ].join("\n"),
    },
    {
      id: "data-diff",
      method: "GET",
      path: "/api/v1/branches/{slug}/data-diff",
      about: "The rows a branch changed compared to its parent, and what a merge would conflict on.",
      curl: [`curl ${branch("/data-diff")} \\`, auth].join("\n"),
    },
    {
      id: "merge",
      method: "POST",
      path: "/api/v1/branches/{slug}/merge",
      about:
        "Merge a branch into its parent. Conflicts change nothing, unless you choose a side with strategy. A protected parent needs confirmProtectedWrite.",
      curl: [
        `curl -X POST ${branch("/merge")} \\`,
        `${auth} \\`,
        `${json} \\`,
        `  -d '{"strategy":"abort"}'`,
      ].join("\n"),
    },
    {
      id: "update",
      method: "PATCH",
      path: "/api/v1/branches/{slug}",
      about: "Change when a branch deletes itself, or its protection.",
      curl: [
        `curl -X PATCH ${branch()} \\`,
        `${auth} \\`,
        `${json} \\`,
        `  -d '{"ttlHours":48}'`,
      ].join("\n"),
    },
    {
      id: "delete",
      method: "DELETE",
      path: "/api/v1/branches/{slug}",
      about: "Delete a branch and its data, for example when its pull request closes.",
      curl: [`curl -X DELETE ${branch()} \\`, auth].join("\n"),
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

export function RestSnippets({ project }: { project: string }) {
  const [current, setCurrent] = useState("list");
  const endpoints = buildEndpoints(location.origin, project);
  return (
    <Section
      title="REST API"
      description={
        <>
          Set <code className="font-mono text-foreground">KVIST_API_KEY</code> in your shell, then
          paste.
        </>
      }
    >
      <Tabs
        orientation="vertical"
        value={current}
        onValueChange={setCurrent}
        className="grid gap-0 lg:grid-cols-[23rem_minmax(0,1fr)]"
      >
        <TabsList className="h-auto w-full flex-col items-stretch justify-start gap-0.5 rounded-none border-b bg-transparent p-2 lg:border-r lg:border-b-0">
          {endpoints.map(({ id, method, path }) => (
            <TabsTrigger
              key={id}
              value={id}
              className="h-8 flex-none justify-start gap-3 px-2 font-mono text-xs font-normal"
            >
              <span className="w-11 text-left text-muted-foreground">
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
              <Curl text={curl} />
            </pre>
          </TabsContent>
        ))}
      </Tabs>
    </Section>
  );
}

/** Steps the boilerplate back, so what differs between calls stands out. */
function Curl({ text }: { text: string }) {
  return text.split("\n").map((line, i) => (
    <span
      key={i}
      className={line.trimStart().startsWith("-H ") ? "block text-muted-foreground" : "block"}
    >
      {line}
    </span>
  ));
}
