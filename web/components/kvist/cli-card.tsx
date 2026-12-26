import type { ReactNode } from "react";
import type { BranchView } from "northstack";
import { branchSync, cliSetup, importDump } from "@/lib/connect-snippets";
import { CopyButton } from "./copy-button";
import { Section } from "./section";
import { projectHref, useProjectBranches } from "./use-active-project";

/** The two commands that replace a Neon setup: a branch per worktree, and moving the data over. */
export function CliCard({ view: { branch, projectSlug } }: { view: BranchView }) {
  const root = useProjectBranches(branch.projectId).find((b) => b.branch.isRoot);
  const rootSlug = root?.branch.slug ?? "main";
  return (
    <Section
      title="Work from your terminal"
      description="A database branch for every git branch, and your data from PostgreSQL or Neon."
    >
      <div className="grid divide-y lg:grid-cols-2 lg:divide-x lg:divide-y-0">
        <Snippet
          title="Sync with your git branch"
          label="sync command"
          code={branchSync(rootSlug)}
        >
          Run it in a checkout or worktree. It creates the database branch for the current git
          branch from {rootSlug}, or reuses it, and puts its <Code>DATABASE_URL</Code> in{" "}
          <Code>.env</Code>.
        </Snippet>
        <Snippet
          title="Import from PostgreSQL or Neon"
          label="import commands"
          code={importDump(branch.slug)}
        >
          Loads a plain <Code>pg_dump</Code> into {branch.slug}. Set <Code>OLD_DATABASE_URL</Code>{" "}
          to the database you are moving from.
        </Snippet>
      </div>
      <div className="border-t">
        <Snippet
          title="First time? Connect the CLI to this server"
          label="CLI setup"
          code={cliSetup(location.origin, projectSlug)}
        >
          Use an API key with the Write role.{" "}
          <a
            href={projectHref("/settings", branch.projectId)}
            className="text-foreground underline decoration-foreground/30 underline-offset-4 hover:decoration-foreground"
          >
            Create an API key
          </a>
        </Snippet>
      </div>
    </Section>
  );
}

function Snippet({
  title,
  label,
  code,
  children,
}: {
  title: string;
  label: string;
  code: string;
  children: ReactNode;
}) {
  return (
    <div className="flex min-w-0 flex-col gap-2 p-4">
      <div className="flex min-h-8 items-center justify-between gap-4">
        <h3 className="text-sm font-medium">{title}</h3>
        <CopyButton value={code} label={label}>
          Copy
        </CopyButton>
      </div>
      <pre
        className="rounded-md border bg-background px-3 py-2 font-mono text-[0.8125rem] leading-relaxed break-words whitespace-pre-wrap"
      >
        {code}
      </pre>
      <p className="max-w-prose text-xs text-muted-foreground">{children}</p>
    </div>
  );
}

function Code({ children }: { children: string }) {
  return <code className="font-mono text-foreground">{children}</code>;
}
