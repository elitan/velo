import { useState } from "react";
import type { BranchConnectionInfo } from "northstack";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { CopyButton } from "./copy-button";
import { Section } from "./section";

export function ConnectCard({ connection }: { connection: BranchConnectionInfo }) {
  const [format, setFormat] = useState("uri");
  const formats = [
    {
      id: "uri",
      label: "URI",
      value: connection.uri,
      hint: "Works with any Postgres client. The branch is part of the user name.",
    },
    {
      id: "neon",
      label: "Neon options",
      value: connection.neonUri,
      hint: "For tools that route with Neon's endpoint option.",
    },
    {
      id: "psql",
      label: "psql",
      value: connection.psqlCommand,
      hint: "Paste into a terminal.",
    },
  ];

  return (
    <Tabs value={format} onValueChange={setFormat} asChild>
      <div>
        <Section
          title="Connect"
          description="One port serves every branch. A sleeping branch wakes when you connect."
          actions={
            <TabsList className="h-8">
              {formats.map(({ id, label }) => (
                <TabsTrigger key={id} value={id} className="px-2.5 text-xs">
                  {label}
                </TabsTrigger>
              ))}
            </TabsList>
          }
        >
          {formats.map(({ id, label, value, hint }) => (
            <TabsContent key={id} value={id} className="p-4">
              <div className="flex flex-wrap items-start gap-3 sm:flex-nowrap">
                <code className="min-w-0 flex-1 rounded-md border bg-background px-3 py-2 font-mono text-[0.8125rem] leading-relaxed break-all">
                  <Highlight text={value} part={connection.routeKey} />
                </code>
                <CopyButton value={value} label={label} className="h-9">
                  Copy
                </CopyButton>
              </div>
              <p className="mt-2 text-xs text-muted-foreground">{hint}</p>
            </TabsContent>
          ))}
        </Section>
      </div>
    </Tabs>
  );
}

/** Picks out the route key, the only part that differs between branches. */
function Highlight({ text, part }: { text: string; part: string }) {
  const marker = ["%40", "%3D"].map((m) => m + part).find((m) => text.includes(m));
  if (!marker) return text;
  const start = text.indexOf(marker) + 3;
  return (
    <>
      <span className="text-muted-foreground">{text.slice(0, start)}</span>
      <span className="text-live">{part}</span>
      <span className="text-muted-foreground">{text.slice(start + part.length)}</span>
    </>
  );
}
