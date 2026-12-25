import { useState } from "react";
import { PlayIcon } from "lucide-react";
import { api, type BenchmarkResult } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { BenchmarkChart } from "@/components/kvist/benchmark-chart";
import { NATIVE_ROWS, POSTGRES_ROWS } from "@/components/kvist/benchmark-steps";
import { FormError } from "@/components/kvist/confirm-dialog";
import { NoProject } from "@/components/kvist/no-project";
import { PanelBoundary, SkeletonRows } from "@/components/kvist/panel-boundary";
import { ScaleRail } from "@/components/kvist/scale-rail";
import { Page, PageHeader, Section } from "@/components/kvist/section";
import { TimeAgo } from "@/components/kvist/time";
import { useActiveProject } from "@/components/kvist/use-active-project";
import { useIsNativeEngine } from "@/components/kvist/use-native-engine";
import { shortPgVersion } from "@/lib/format";

const STRATEGIES = [
  {
    name: "Warm standby",
    how: "Promotes a replica that already streams from the parent, once it has replayed the parent's latest write.",
    typical: "~22 ms",
    use: "The default. Current data, fastest create.",
  },
  {
    name: "Clean snapshot",
    how: "Clones files from a parent or snapshot that was shut down cleanly, so boot has no WAL to replay.",
    typical: "~28 ms",
    use: "Branching from a snapshot.",
  },
  {
    name: "Checkpoint COW",
    how: "Checkpoints the running parent, clones its files, then boots the copy.",
    typical: "~70 ms",
    use: "When no standby is ready.",
  },
  {
    name: "Crash COW",
    how: "Clones live files without a checkpoint and lets Postgres recover from WAL on boot.",
    typical: "Varies with WAL",
    use: "When a checkpoint would cost the parent too much.",
  },
];

type Run = { projectId: string; result: BenchmarkResult; at: string };

// Keeps the latest run while you visit other pages.
let latestRun: Run | undefined;

export default function BenchmarkPage() {
  const { active } = useActiveProject();
  const project = active?.project;
  const [lastRun, setLastRun] = useState(latestRun);
  const run = lastRun && lastRun.projectId === project?.id ? lastRun : undefined;
  const benchmark = api.system.runBenchmark.useMutation({
    onSuccess: (result, { projectId }) => {
      if (!projectId) return;
      latestRun = { projectId, result, at: new Date().toISOString() };
      setLastRun(latestRun);
      toast.success(`Benchmark finished, ${result.steps.length} steps measured`);
    },
  });

  return (
    <Page>
      <title>Benchmark Lab · Kvist</title>
      <PageHeader
        title="Benchmark Lab"
        description={
          project
            ? `Times real branching operations on ${project.name}, on this machine. The test branches are removed afterwards.`
            : undefined
        }
        actions={
          project ? (
            <Button
              size="sm"
              disabled={benchmark.isPending}
              onClick={() => benchmark.mutate({ projectId: project.id })}
            >
              <PlayIcon />
              {benchmark.isPending ? "Measuring…" : run ? "Run again" : "Run benchmark"}
            </Button>
          ) : undefined
        }
      />
      {project ? (
        <>
          <FormError message={benchmark.error?.message} />
          <Section
            title="Latency"
            description={
              run ? (
                <span className="tabular-nums">
                  {describeEngine(run.result)}, <TimeAgo iso={run.at} />
                </span>
              ) : (
                "Not measured yet. The bars show typical values."
              )
            }
          >
            <PanelBoundary fallback={<SkeletonRows rows={6} className="min-h-96" />}>
              <LatencyChart run={run} pending={benchmark.isPending} />
            </PanelBoundary>
          </Section>
          <PanelBoundary fallback={null} className="rounded-lg border">
            <HowItWorks />
          </PanelBoundary>
        </>
      ) : (
        <NoProject>The benchmark needs a database to branch from.</NoProject>
      )}
    </Page>
  );
}

function describeEngine({ storageDriver, pgVersion }: BenchmarkResult): string {
  return storageDriver.startsWith("kvistdb")
    ? "Measured on KvistDB"
    : `Measured on Postgres ${shortPgVersion(pgVersion)} with ${storageDriver}`;
}

function LatencyChart({ run, pending }: { run: Run | undefined; pending: boolean }) {
  const rows = useIsNativeEngine() ? NATIVE_ROWS : POSTGRES_ROWS;
  return <BenchmarkChart rows={rows} steps={run?.result.steps} pending={pending} />;
}

/** Each engine gets there its own way, so only the one that is running is explained. */
function HowItWorks() {
  return useIsNativeEngine() ? <NativeEngine /> : <PostgresEngine />;
}

function NativeEngine() {
  return (
    <Section
      title="Why it takes microseconds"
      description="KvistDB stores every write as a commit, and a branch is a name for one of them."
    >
      <dl className="grid gap-px bg-border md:grid-cols-3">
        {[
          ["No data is copied", "A new branch points at its parent's commit. Pages are copied one at a time, when you change them."],
          ["No process to start", "Every branch runs inside Kvist itself, so there is no database server to boot or keep warm."],
          ["Only changes are read", "Comparing and merging skip every page two branches still share, however big the database is."],
        ].map(([term, detail]) => (
          <div key={term} className="bg-card px-4 py-3">
            <dt className="text-sm font-medium">{term}</dt>
            <dd className="mt-1 max-w-prose text-xs leading-relaxed text-muted-foreground">{detail}</dd>
          </div>
        ))}
      </dl>
    </Section>
  );
}

function PostgresEngine() {
  const { freezeTimeoutSecs, idleTimeoutSecs } = api.system.overview.useQuery(null);
  return (
    <>
      <Section
        title="Branching strategies"
        description="Four ways to get a writable copy of a running database."
      >
        <ul className="divide-y">
          {STRATEGIES.map(({ name, how, typical, use }) => (
            <li
              key={name}
              className="grid gap-x-8 gap-y-1 px-4 py-3 text-sm md:grid-cols-[10rem_minmax(0,1fr)_minmax(0,18rem)]"
            >
              <div className="flex items-baseline justify-between gap-3 md:flex-col md:justify-start md:gap-0.5">
                <h3 className="font-medium">{name}</h3>
                <p className="font-mono text-xs text-muted-foreground tabular-nums">{typical}</p>
              </div>
              <p className="max-w-prose text-muted-foreground">{how}</p>
              <p className="max-md:text-xs">{use}</p>
            </li>
          ))}
        </ul>
        <p className="border-t px-4 py-3 text-xs text-muted-foreground">
          The native KvistDB engine branches in microseconds instead. Start Kvist with{" "}
          <code className="font-mono text-foreground">KVIST_ENGINE=kvistdb</code> to try it.
        </p>
      </Section>
      <Section
        title="Scale to zero"
        description="Idle branches sleep in two steps. Any new connection through the proxy wakes them."
      >
        <ScaleRail freezeSecs={freezeTimeoutSecs} stopSecs={idleTimeoutSecs} />
      </Section>
    </>
  );
}
