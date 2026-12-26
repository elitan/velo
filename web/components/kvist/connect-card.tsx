import { useState } from "react";
import { EyeIcon, EyeOffIcon, KeyRoundIcon, RefreshCwIcon } from "lucide-react";
import type { BranchView } from "northstack";
import { Button } from "@/components/ui/button";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { envLine, maskPassword } from "@/lib/connect-snippets";
import { CopyButton } from "./copy-button";
import { useOpenDialog } from "./dialogs";
import { Section } from "./section";
import { TimeAgo } from "./time";

export function ConnectCard({ view }: { view: BranchView }) {
  const { branch, connection } = view;
  const openDialog = useOpenDialog();
  const [format, setFormat] = useState("env");
  const [revealed, setRevealed] = useState(false);

  const formats = [
    {
      id: "env",
      label: ".env",
      copyLabel: "DATABASE_URL line",
      value: envLine(connection.uri),
      hint: "For pg, Kysely, Drizzle, Prisma with @prisma/adapter-pg, and other Postgres clients.",
    },
    {
      id: "uri",
      label: "URI",
      copyLabel: "connection URI",
      value: connection.uri,
      hint: connection.password
        ? "For any Postgres client. Each branch has its own SCRAM-SHA-256 password."
        : "For any Postgres client.",
    },
    {
      id: "psql",
      label: "psql",
      copyLabel: "psql command",
      value: connection.psqlCommand,
      hint: "Paste into a terminal.",
    },
    {
      id: "neon",
      label: "Neon options",
      copyLabel: "Neon connection URI",
      value: connection.neonUri,
      hint: "For tools that route with Neon's endpoint option.",
    },
  ];

  const encodedRoute = connection.routeKey.replaceAll("/", "%2F");

  return (
    <Tabs value={format} onValueChange={setFormat} asChild>
      <div>
        <Section
          title="Connect"
          description={
            connection.password
              ? "One port serves every branch. Credentials only open this branch."
              : "One port serves every branch. A sleeping branch wakes when you connect."
          }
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
          {formats.map(({ id, copyLabel, value, hint }) => {
            const displayed = revealed ? value : maskPassword(value, connection.password);
            return (
              <TabsContent key={id} value={id} className="p-4">
                <div className="flex flex-wrap items-start gap-2 sm:flex-nowrap">
                  <code className="min-w-0 flex-1 rounded-md border bg-background px-3 py-2 font-mono text-[0.8125rem] leading-relaxed break-all">
                    <Highlight text={displayed} part={encodedRoute} />
                  </code>
                  {connection.password ? (
                    <Button
                      type="button"
                      variant="outline"
                      size="icon"
                      className="size-9 shrink-0"
                      aria-label={revealed ? "Hide password" : "Reveal password"}
                      aria-pressed={revealed}
                      title={revealed ? "Hide password" : "Reveal password"}
                      onClick={() => setRevealed((prev) => !prev)}
                    >
                      {revealed ? <EyeOffIcon className="size-4" /> : <EyeIcon className="size-4" />}
                    </Button>
                  ) : null}
                  <CopyButton value={value} label={copyLabel} className="h-9">
                    Copy
                  </CopyButton>
                </div>
                <p className="mt-2 text-xs text-muted-foreground">{hint}</p>
              </TabsContent>
            );
          })}
          {connection.password ? (
            <div className="flex flex-wrap items-center justify-between gap-3 border-t px-4 py-2.5 text-xs text-muted-foreground">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                <KeyRoundIcon aria-hidden="true" className="size-3.5 text-foreground" />
                <span className="font-medium text-foreground">
                  Branch password v{connection.passwordVersion}
                </span>
                <span>·</span>
                <span>SCRAM-SHA-256</span>
                {branch.passwordRotatedAt ? (
                  <>
                    <span>·</span>
                    <span>
                      rotated <TimeAgo iso={branch.passwordRotatedAt} />
                    </span>
                  </>
                ) : null}
              </div>
              <div className="flex items-center gap-2">
                <CopyButton value={connection.password} label="branch password">
                  Copy password
                </CopyButton>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => openDialog({ kind: "rotate-password", view })}
                >
                  <RefreshCwIcon />
                  Rotate password
                </Button>
              </div>
            </div>
          ) : null}
        </Section>
      </div>
    </Tabs>
  );
}

/** Picks out the route key, the branch identifier inside the URI. */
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
