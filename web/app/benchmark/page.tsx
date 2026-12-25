import { useState } from "react";
import { PlayIcon } from "lucide-react";
import { api, type BenchmarkResult } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { BenchmarkChart } from "@/components/velo/benchmark-chart";
import { FormError } from "@/components/velo/confirm-dialog";
import { PanelBoundary, SkeletonRows } from "@/components/velo/panel-boundary";
import { ScaleRail } from "@/components/velo/scale-rail";
import { Page, PageHeader, Section } from "@/components/velo/section";
import { TimeAgo } from "@/components/velo/time";
import { useActiveProject } from "@/components/velo/use-active-project";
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
    typical: "varies with WAL",
    use: "When a checkpoint would cost the parent too much.",
  },
];

type Run = { projectId: string | undefined; result: BenchmarkResult; at: string };

// Keeps the latest run while you visit other pages.
let latestRun: Run | undefined;

export default function BenchmarkPage() {
  const { active } = useActiveProject();
  const projectId = active?.project.id;
  const [lastRun, setLastRun] = useState(latestRun);
  const run = lastRun?.projectId === projectId ? lastRun : undefined;
  const benchmark = api.system.runBenchmark.useMutation({
    onSuccess: (result, input) => {
      latestRun = { projectId: input.projectId, result, at: new Date().toISOString() };
      setLastRun(latestRun);
      toast.success(`Benchmark finished, ${result.steps.length} steps measured`);
    },
  });

  return (
    <Page>
      <title>Benchmark Lab · Velo</title>
      <PageHeader
        title="Benchmark Lab"
        description={`Times six branching operations against the root branch of ${active?.project.name ?? "this project"}, on this machine. Every test branch is removed afterwards.`}
        actions={
          <Button
            size="lg"
            disabled={benchmark.isPending || !active}
            onClick={() => benchmark.mutate({ projectId })}
          >
            <PlayIcon />
            {benchmark.isPending ? "Measuring…" : run ? "Run again" : "Run live benchmark"}
          </Button>
        }
      />
      <FormError message={benchmark.error?.message} />

      <Section
        title="Measured latency"
        description={
          run ? (
            <span className="tabular-nums">
              Postgres {shortPgVersion(run.result.pgVersion)} on {run.result.storageDriver},{" "}
              <TimeAgo iso={run.at} />
            </span>
          ) : (
            "Not measured yet. Grey bars show typical values."
          )
        }
      >
        <BenchmarkChart steps={run?.result.steps} pending={benchmark.isPending} />
      </Section>

      <Section title="Branching strategies" description="Four ways to get a writable copy.">
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              {["Strategy", "What happens", "Typical", "Good for"].map((heading) => (
                <TableHead
                  key={heading}
                  className="text-xs font-normal text-muted-foreground first:pl-4 last:pr-4"
                >
                  {heading}
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {STRATEGIES.map((strategy) => (
              <TableRow key={strategy.name}>
                <TableCell className="pl-4 align-top font-medium">{strategy.name}</TableCell>
                <TableCell className="min-w-72 align-top whitespace-normal text-muted-foreground">
                  {strategy.how}
                </TableCell>
                <TableCell className="align-top font-mono text-xs leading-5 tabular-nums">
                  {strategy.typical}
                </TableCell>
                <TableCell className="min-w-52 pr-4 align-top whitespace-normal text-muted-foreground">
                  {strategy.use}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </Section>

      <Section
        title="Two-tier scale to zero"
        description="Idle branches sleep in two steps. Any new connection through the proxy wakes them."
      >
        <PanelBoundary fallback={<SkeletonRows rows={2} />}>
          <EngineRail />
        </PanelBoundary>
      </Section>
    </Page>
  );
}

function EngineRail() {
  const { freezeTimeoutSecs, idleTimeoutSecs } = api.system.overview.useQuery(null);
  return <ScaleRail freezeSecs={freezeTimeoutSecs} stopSecs={idleTimeoutSecs} />;
}
