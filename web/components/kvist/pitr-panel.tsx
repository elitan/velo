import { useState, type ReactNode } from "react";
import { GitBranchPlusIcon, HistoryIcon } from "lucide-react";
import { api, type BackupStatusOutput } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  formatBytes,
  formatCount,
  formatDateTime,
  formatDuration,
  formatSpan,
  plural,
} from "@/lib/format";
import { fromWallInput, momentsAt, offsetLabel, toUtcIso, toWall, toWallInput } from "@/lib/timezone";
import { FormError } from "./confirm-dialog";
import { toastBackedUp } from "./create-backup-dialog";
import { useOpenDialog } from "./dialogs";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { PitrLegend, PitrScrubber, type Anchor } from "./pitr-scrubber";
import { Section, Stat } from "./section";
import { TimeAgo } from "./time";
import { TimeZoneSelect } from "./time-zone-select";
import { useIsNativeEngine } from "./use-native-engine";
import type { RecoverySource } from "./use-recovery";
import { useTimeZone } from "./use-time-zone";

// Every time in this file is in whole Unix seconds.

type PanelProps = { projectId: string; rootId: string | undefined; rootSlug: string };

const DEFAULT_WINDOW_HOURS = 168;

const PRESETS = [
  { label: "1m ago", secs: 60 },
  { label: "5m ago", secs: 300 },
  { label: "15m ago", secs: 900 },
  { label: "1h ago", secs: 3600 },
  { label: "1d ago", secs: 86_400 },
];

export function PitrPanel(props: PanelProps) {
  return (
    <Section
      title="Point-in-time recovery"
      description={`Rewind ${props.rootSlug} to any second, like the one right before a bad migration.`}
    >
      <PanelBoundary fallback={<SkeletonRows rows={5} className="min-h-80" />}>
        <PitrBody {...props} />
      </PanelBoundary>
    </Section>
  );
}

function PitrBody(props: PanelProps) {
  const { projectId, rootSlug } = props;
  // The window's end is "now" on the server, so it has to keep moving.
  const status = api.backups.status.useQuery({ projectId }, { refetchInterval: 10_000 });

  if (!status.pitrEnabled) return <PitrOff projectId={projectId} rootSlug={rootSlug} />;
  if (status.pitrEarliestAt === null || status.pitrLatestAt === null) {
    return <NoAnchor status={status} rootSlug={rootSlug} />;
  }
  return (
    <Recovery
      {...props}
      status={status}
      window={recoverableWindow(status, status.pitrEarliestAt, status.pitrLatestAt)}
    />
  );
}

/** Whole seconds inside the window the server will accept. */
function recoverableWindow(status: BackupStatusOutput, earliestAt: string, latestAt: string) {
  const earliest = Date.parse(earliestAt) / 1000;
  const latest = Date.parse(latestAt) / 1000;
  const floor = latest - status.policy.pitrRetentionHours * 3600;
  // At the retention limit the oldest second expires while you look at it, so
  // leave time to confirm.
  const margin = earliest - floor < 60 ? 60 : 0;
  const end = Math.floor(latest);
  return { start: Math.min(end, Math.ceil(earliest) + margin), end };
}

type Selection = { kind: "ago"; secs: number } | { kind: "at"; time: number };

function Recovery({
  projectId,
  rootId,
  rootSlug,
  status,
  window: { start, end },
}: PanelProps & { status: BackupStatusOutput; window: { start: number; end: number } }) {
  const openDialog = useOpenDialog();
  const anchors = useAnchors(projectId, rootId);
  const isNative = useIsNativeEngine();
  const { zone } = useTimeZone();
  const [selection, setSelection] = useState<Selection>({ kind: "ago", secs: 300 });

  const wanted = selection.kind === "ago" ? end - selection.secs : selection.time;
  const value = Math.min(end, Math.max(start, wanted));
  const iso = new Date(value * 1000).toISOString();
  const nearest = anchors.filter((anchor) => anchor.time <= value).at(-1);
  // When clocks go back, one hour happens twice. Offer the other one.
  const twin = momentsAt(toWall(value, zone), zone).find(
    (time) => time !== value && time >= start && time <= end,
  );
  const source: RecoverySource = { kind: "pitr", projectId, targetTime: iso };

  return (
    <>
      <div className="flex flex-col gap-5 p-4">
        <div className="flex flex-wrap items-start justify-between gap-x-8 gap-y-4">
          <div className="min-w-0">
            <p className="text-xs text-muted-foreground">Recover {rootSlug} as it was at</p>
            <p className="mt-1 text-2xl font-semibold tracking-tight tabular-nums">
              {formatDateTime(iso, zone)}{" "}
              <span className="text-sm font-normal tracking-normal text-muted-foreground">
                {offsetLabel(value, zone)}
              </span>
            </p>
            <p className="mt-1 text-xs text-muted-foreground tabular-nums">
              {value === end ? "Now" : `${formatSpan(end - value)} before now`},{" "}
              <time dateTime={iso} title="The exact moment in UTC" className="font-mono">
                {toUtcIso(value)}
              </time>
            </p>
            {twin === undefined ? null : (
              <p className="mt-1.5 text-xs text-warn">
                Clocks went back, so this time happened twice.{" "}
                <button
                  type="button"
                  className="rounded-sm underline underline-offset-4 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  onClick={() => setSelection({ kind: "at", time: twin })}
                >
                  Use the {twin < value ? "first" : "second"} one ({offsetLabel(twin, zone)})
                </button>
              </p>
            )}
          </div>
          <div className="flex w-full flex-wrap items-start gap-x-4 gap-y-3 sm:w-auto">
            <ExactTimeInput
              zone={zone}
              value={value}
              start={start}
              end={end}
              onChange={(time) => setSelection({ kind: "at", time })}
            />
            <div className="flex w-full min-w-0 flex-col gap-1.5 sm:w-auto">
              <Label htmlFor="pitr-zone" className="text-xs font-normal text-muted-foreground">
                Time zone
              </Label>
              <TimeZoneSelect id="pitr-zone" at={value} />
            </div>
          </div>
        </div>

        <PitrScrubber
          start={start}
          end={end}
          value={value}
          anchors={anchors}
          replayFrom={isNative ? undefined : nearest?.time}
          zone={zone}
          quickPicks={
            <div role="group" aria-label="Quick picks" className="flex flex-wrap gap-1.5">
              {PRESETS.map(({ label, secs }) => (
                <Button
                  key={label}
                  variant="outline"
                  size="xs"
                  disabled={end - secs < start}
                  aria-pressed={selection.kind === "ago" && value === end - secs}
                  className="font-normal text-muted-foreground tabular-nums aria-pressed:border-foreground/30 aria-pressed:bg-accent aria-pressed:text-foreground dark:aria-pressed:border-foreground/30 dark:aria-pressed:bg-accent"
                  onClick={() => setSelection({ kind: "ago", secs })}
                >
                  {label}
                </Button>
              ))}
            </div>
          }
          onChange={(time) => setSelection({ kind: "at", time })}
        />

        <div className="flex flex-wrap items-end justify-between gap-x-6 gap-y-4">
          <div className="flex min-w-64 flex-1 flex-col gap-2">
            <PitrLegend replays={!isNative && nearest !== undefined} />
            <p className="text-xs text-muted-foreground tabular-nums">
              {isNative ? (
                <>
                  Opens the commit history at that second. There is nothing to replay.{" "}
                  {rootId ? (
                    <a
                      href={`/branches/${rootId}?tab=history`}
                      className="text-foreground underline decoration-foreground/30 underline-offset-4 hover:decoration-foreground"
                    >
                      Pick a commit instead
                    </a>
                  ) : null}
                </>
              ) : nearest ? (
                describeReplay(nearest, value)
              ) : null}
            </p>
          </div>
          <div className="flex flex-wrap-reverse items-center gap-2 max-sm:w-full max-sm:[&>*]:w-full">
            <Button
              variant="outline"
              size="sm"
              onClick={() => openDialog({ kind: "restore-in-place", source })}
            >
              <HistoryIcon />
              Restore in place
            </Button>
            <Button size="sm" onClick={() => openDialog({ kind: "recover-to-branch", source })}>
              <GitBranchPlusIcon />
              Branch from this moment
            </Button>
          </div>
        </div>
      </div>
      <PitrStats status={status} rootSlug={rootSlug} covered={end - start} isNative={isNative} />
    </>
  );
}

/** Points recovery can start from: snapshots and backups of the root branch, oldest first. */
function useAnchors(projectId: string, rootId: string | undefined): Anchor[] {
  const { snapshots } = api.snapshots.list.useQuery({ projectId });
  const { backups } = api.backups.list.useQuery({ projectId });
  const anchors: Anchor[] = [];
  for (const { branchId, createdAt, name } of snapshots) {
    if (branchId === rootId) {
      anchors.push({ kind: "snapshot", time: Date.parse(createdAt) / 1000, name });
    }
  }
  for (const { branchId, createdAt, name, status } of backups) {
    if (branchId === rootId && status === "ready") {
      anchors.push({ kind: "backup", time: Date.parse(createdAt) / 1000, name });
    }
  }
  return anchors.sort((a, b) => a.time - b.time);
}

/** Less WAL to replay means a faster recovery, so say how much there is. */
function describeReplay(nearest: Anchor, value: number): ReactNode {
  return (
    <>
      Starts from {nearest.kind} <span className="font-mono break-all text-foreground">{nearest.name}</span>{" "}
      and replays {formatDuration(value - nearest.time)} of changes.
    </>
  );
}

function ExactTimeInput({
  zone,
  value,
  start,
  end,
  onChange,
}: {
  zone: string;
  value: number;
  start: number;
  end: number;
  onChange: (time: number) => void;
}) {
  // While you type, the text is yours. Leaving the field snaps it into the window.
  const [draft, setDraft] = useState<string | null>(null);
  const typed = draft ? fromWallInput(draft, zone) : NaN;
  const isOutside = typed < start || typed > end;
  const show = (secs: number) => toWallInput(secs, zone);

  return (
    <div className="flex w-full flex-col gap-1.5 sm:w-56">
      <Label htmlFor="pitr-exact" className="text-xs font-normal text-muted-foreground">
        Exact time
      </Label>
      <Input
        id="pitr-exact"
        type="datetime-local"
        step={1}
        min={show(start)}
        max={show(end)}
        value={draft ?? show(value)}
        aria-invalid={isOutside}
        aria-describedby={isOutside ? "pitr-exact-error" : undefined}
        className="h-8 font-mono text-xs md:text-xs"
        onFocus={() => setDraft(show(value))}
        onChange={(event) => {
          const next = event.target.value;
          setDraft(next);
          const time = fromWallInput(next, zone);
          if (time >= start && time <= end) onChange(time);
        }}
        onBlur={() => {
          setDraft(null);
          if (isOutside) onChange(Math.min(end, Math.max(start, typed)));
        }}
      />
      {isOutside ? (
        <p id="pitr-exact-error" role="alert" className="text-xs text-destructive tabular-nums">
          {typed > end
            ? "That's in the future."
            : `Earliest is ${formatDateTime(new Date(start * 1000).toISOString(), zone)}.`}
        </p>
      ) : null}
    </div>
  );
}

function PitrStats({
  status,
  rootSlug,
  covered,
  isNative,
}: {
  status: BackupStatusOutput;
  rootSlug: string;
  covered: number;
  isNative: boolean;
}) {
  const retention = status.policy.pitrRetentionHours * 3600;
  const isFull = covered >= retention - 120;
  return (
    <dl className="grid grid-cols-2 gap-px border-t bg-border lg:grid-cols-4">
      <Stat
        label="Recoverable window"
        detail={isFull ? "Moves forward with time" : `Grows to ${formatDuration(retention)}`}
      >
        <span className="tabular-nums">{formatDuration(isFull ? retention : covered)}</span>
      </Stat>
      {isNative ? (
        <Stat label="History" detail="No WAL to archive or replay">
          Every commit
        </Stat>
      ) : (
        <Stat label="WAL archive" detail={formatBytes(status.walTotalBytes)}>
          <span className="tabular-nums">{plural(status.walFileCount, "segment")}</span>
        </Stat>
      )}
      <Stat label="Snapshots" detail={`Fast starting points on ${rootSlug}`}>
        <span className="tabular-nums">{formatCount(status.anchorSnapshotCount)}</span>
      </Stat>
      <Stat label="Latest backup" detail={`${formatCount(status.backupCount)} in the vault`}>
        {status.latestBackupAt ? <TimeAgo iso={status.latestBackupAt} /> : "None yet"}
      </Stat>
    </dl>
  );
}

function PitrOff({ projectId, rootSlug }: { projectId: string; rootSlug: string }) {
  const policy = api.backups.getPolicy.useQuery({ projectId });
  const enable = api.backups.updatePolicy.useMutation({
    onSuccess: ({ pitrRetentionHours }) => {
      toast.success("Point-in-time recovery is on", {
        description: `Keeps the last ${formatDuration(pitrRetentionHours * 3600)} of changes.`,
      });
    },
  });
  return (
    <EmptyPanel
      title="Point-in-time recovery is off"
      action={
        <Button
          disabled={enable.isPending}
          onClick={() =>
            enable.mutate({
              projectId,
              pitrRetentionHours: DEFAULT_WINDOW_HOURS,
              backupRetentionDays: policy.backupRetentionDays,
              scheduleIntervalHours: policy.scheduleIntervalHours,
            })
          }
        >
          {enable.isPending ? "Turning on…" : "Enable PITR for 7 days"}
        </Button>
      }
      error={enable.error?.message}
    >
      Turn it on and Kvist keeps every change to {rootSlug}, so you can go back to any second. Until
      then you can only recover from the backups below.
    </EmptyPanel>
  );
}

function NoAnchor({ status, rootSlug }: { status: BackupStatusOutput; rootSlug: string }) {
  const { projectId } = status.policy;
  const backup = api.backups.create.useMutation({
    onSuccess: ({ backup: created }) => toastBackedUp(created),
  });
  return (
    <EmptyPanel
      title="Take a first backup to start the clock"
      action={
        <Button disabled={backup.isPending} onClick={() => backup.mutate({ projectId })}>
          {backup.isPending ? "Backing up…" : "Take first backup"}
        </Button>
      }
      error={backup.error?.message}
    >
      Recovery needs one starting point. From that moment on, you can take {rootSlug} back to any
      second.
    </EmptyPanel>
  );
}

function EmptyPanel({
  title,
  children,
  action,
  error,
}: {
  title: string;
  children: ReactNode;
  action: ReactNode;
  error?: string;
}) {
  return (
    <div className="flex flex-col items-start gap-4 px-4 py-8">
      <div>
        <h3 className="font-medium">{title}</h3>
        <p className="mt-1 max-w-prose text-sm text-muted-foreground">{children}</p>
      </div>
      {action}
      <FormError message={error} />
    </div>
  );
}
