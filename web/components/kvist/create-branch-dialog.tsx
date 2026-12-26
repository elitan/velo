import { useState, type FormEvent } from "react";
import { useQueryClient } from "@tanstack/react-query";
import {
  api,
  navigate,
  type BranchCloneStrategy,
  type BranchListItem,
  type DagCommitView,
  type Snapshot,
} from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { describePhases, formatDateTime, formatMs, previewSlug } from "@/lib/format";
import { refreshUntil } from "@/lib/steady-query";
import { offsetLabel, pastMoments, toWallInput, zoneName } from "@/lib/timezone";
import { cn } from "@/lib/utils";
import { FormError } from "./confirm-dialog";
import { TTL_PRESETS } from "./expiry-dialog";
import { Segmented } from "./segmented";
import { StatusDot } from "./status";
import { useNow } from "./time";
import { isBranchListed, useProjectBranches } from "./use-active-project";
import { useIsNativeEngine } from "./use-native-engine";
import { useTimeZone } from "./use-time-zone";

const STRATEGIES: Array<{
  value: BranchCloneStrategy;
  label: string;
  typical: string;
  detail: string;
}> = [
  {
    value: "warm_standby",
    label: "Warm standby",
    typical: "~22 ms",
    detail: "Promotes a replica that is already streaming. No staleness.",
  },
  {
    value: "checkpoint_cow",
    label: "Checkpoint COW",
    typical: "~70 ms",
    detail: "Checkpoints the parent, clones its files, then boots.",
  },
  {
    value: "crash_cow",
    label: "Crash COW",
    typical: "skips checkpoint",
    detail: "Clones live files as they are and replays WAL on boot.",
  },
];

const NO_TTL = "none";

type Source = "latest" | "past";
const SOURCES: ReadonlyArray<{ value: Source; label: string }> = [
  { value: "latest", label: "Now" },
  { value: "past", label: "A point in time" },
];

export function CreateBranchDialog({
  projectId,
  parentId,
  snapshot,
  commit,
  fromPast = false,
  open,
  onOpenChange,
}: {
  projectId: string;
  parentId?: string;
  snapshot?: Snapshot;
  commit?: DagCommitView;
  fromPast?: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const client = useQueryClient();
  const isNative = useIsNativeEngine();
  const branches = useProjectBranches(projectId);
  const root = branches.find((b) => b.branch.isRoot);

  const [name, setName] = useState("");
  const [parent, setParent] = useState(parentId ?? root?.branch.id ?? "");
  const [strategy, setStrategy] = useState<BranchCloneStrategy>("warm_standby");
  const [ttl, setTtl] = useState(NO_TTL);
  const [autoScaleToZero, setAutoScaleToZero] = useState(true);
  const [durable, setDurable] = useState(false);
  const { zone } = useTimeZone();
  const [source, setSource] = useState<Source>(fromPast ? "past" : "latest");
  const [at, setAt] = useState(() => toWallInput(Math.floor(Date.now() / 1000) - 300, zone));
  const [wantsFirst, setWantsFirst] = useState(false);
  const [badTime, setBadTime] = useState(false);

  const create = api.branches.create.useMutation({
    onSuccess: async ({ branch, timings }) => {
      await refreshUntil(client, () => isBranchListed(client, branch.branch.id));
      onOpenChange(false);
      navigate(`/branches/${branch.branch.id}`);
      toast.success(
        `Created ${branch.branch.slug} in ${formatMs(timings.total_ms)}`,
        { description: describePhases(timings) },
      );
    },
  });

  const slug = previewSlug(name);
  const selectedParent = branches.find((b) => b.branch.id === parent);
  const isPast = isNative && !snapshot && !commit && source === "past";
  const snapshotOwner = branches.find((b) => b.branch.id === snapshot?.branchId);

  function submit(event: FormEvent) {
    event.preventDefault();
    const moments = pastMoments(at, zone, Date.now() / 1000);
    const atSecs = wantsFirst ? moments[0] : moments.at(-1);
    if (isPast && atSecs === undefined) {
      setBadTime(true);
      return;
    }
    const options = {
      projectId,
      name: name.trim(),
      ttlHours: ttl === NO_TTL ? undefined : Number(ttl),
      autoScaleToZero,
      durable: isNative ? undefined : durable || undefined,
    };
    create.mutate(
      snapshot
        ? { ...options, fromSnapshotId: snapshot.id }
        : {
            ...options,
            parentBranchId: parent || undefined,
            strategy: isNative ? undefined : strategy,
            atCommit: commit?.id,
            atTimestamp:
              isPast && atSecs !== undefined ? new Date(atSecs * 1000).toISOString() : undefined,
          },
    );
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[calc(100dvh-2rem)] overflow-y-auto">
        <form onSubmit={submit} className="flex min-w-0 flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">
              {snapshot
                ? "Branch from snapshot"
                : commit
                  ? `Branch from commit #${commit.id}`
                  : "Create branch"}
            </DialogTitle>
            <DialogDescription>
              {snapshot
                ? `A new branch with ${snapshotOwner?.branch.slug ?? "the branch"} as it was at ${formatDateTime(snapshot.createdAt)}.`
                : commit
                  ? `A new branch with ${selectedParent?.branch.slug ?? "the branch"} as it was at ${formatDateTime(new Date(commit.timestampMs).toISOString(), zone)}.`
                  : "A writable copy of the parent. Storage is shared until you change something."}
            </DialogDescription>
          </DialogHeader>

          <div className="flex flex-col gap-2">
            <Label htmlFor="branch-name">Name</Label>
            <Input
              id="branch-name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              placeholder="feat-checkout"
              maxLength={63}
              autoComplete="off"
              spellCheck={false}
              autoFocus
              required
            />
            {slug !== "" && slug !== name ? (
              <p className="text-xs text-muted-foreground">
                Connects as <span className="font-mono text-foreground">{slug}</span>
              </p>
            ) : null}
          </div>

          {snapshot ? (
            <div className="flex items-center justify-between gap-4 rounded-md border bg-muted/40 px-3 py-2 text-sm">
              <span className="truncate font-mono text-xs">{snapshot.name}</span>
              <span className="font-mono text-xs whitespace-nowrap text-muted-foreground tabular-nums">
                {isNative ? "instant CoW" : "clean clone ~28 ms"}
              </span>
            </div>
          ) : commit ? (
            <div className="flex items-center justify-between gap-4 rounded-md border bg-muted/40 px-3 py-2 font-mono text-xs">
              <span className="truncate">{commit.message || "Commit"}</span>
              <span className="whitespace-nowrap text-muted-foreground tabular-nums">
                #{commit.id}
              </span>
            </div>
          ) : (
            <>
              <div className="flex flex-col gap-2">
                <Label htmlFor="branch-parent">Parent</Label>
                <Select value={parent} onValueChange={setParent}>
                  <SelectTrigger id="branch-parent" className="w-full">
                    <SelectValue placeholder="Choose a parent branch" />
                  </SelectTrigger>
                  <SelectContent position="popper">
                    {branches.map(({ branch }) => (
                      <SelectItem key={branch.id} value={branch.id}>
                        <StatusDot status={branch.status} />
                        {branch.name}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              {isNative ? (
                <SourcePicker
                  value={source}
                  onChange={setSource}
                  at={at}
                  onAtChange={(next) => {
                    setBadTime(false);
                    setWantsFirst(false);
                    setAt(next);
                  }}
                  wantsFirst={wantsFirst}
                  onWantsFirstChange={setWantsFirst}
                  zone={zone}
                />
              ) : (
                <StrategyPicker value={strategy} onChange={setStrategy} parent={selectedParent} />
              )}
            </>
          )}

          <div className="grid gap-5 sm:grid-cols-2">
            <div className="flex flex-col gap-2">
              <Label htmlFor="branch-ttl">Delete after</Label>
              <Select value={ttl} onValueChange={setTtl}>
                <SelectTrigger id="branch-ttl" className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent position="popper">
                  <SelectItem value={NO_TTL}>Never</SelectItem>
                  {TTL_PRESETS.map(({ label, hours }) => (
                    <SelectItem key={label} value={String(hours)}>
                      {label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <div className="flex items-start justify-between gap-3">
              <div>
                <Label htmlFor="branch-scale">Scale to zero</Label>
                <p id="branch-scale-hint" className="mt-1 text-xs text-muted-foreground">
                  {isNative
                    ? "Close the idle wire listener and wake on the next connection."
                    : "Freeze, then stop, when idle."}
                </p>
              </div>
              <Switch
                id="branch-scale"
                aria-describedby="branch-scale-hint"
                checked={autoScaleToZero}
                onCheckedChange={setAutoScaleToZero}
              />
            </div>
          </div>

          {isNative ? null : (
            <div className="flex items-start justify-between gap-3 rounded-md border px-3 py-2.5">
              <div>
                <Label htmlFor="branch-durable">Crash-safe durability (fsync)</Label>
                <p id="branch-durable-hint" className="mt-1 text-xs text-muted-foreground">
                  Keep fsync enabled for long-lived staging branches.
                </p>
              </div>
              <Switch
                id="branch-durable"
                aria-describedby="branch-durable-hint"
                checked={durable}
                onCheckedChange={setDurable}
              />
            </div>
          )}

          <FormError
            message={
              isPast && badTime ? "Pick a time that isn't in the future." : create.error?.message
            }
          />
          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => onOpenChange(false)}>
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={create.isPending || name.trim() === ""}>
              {create.isPending ? "Creating…" : "Create branch"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function SourcePicker({
  value,
  onChange,
  at,
  onAtChange,
  wantsFirst,
  onWantsFirstChange,
  zone,
}: {
  value: Source;
  onChange: (value: Source) => void;
  /** As the `datetime-local` input has it, in `zone`. */
  at: string;
  onAtChange: (value: string) => void;
  /** Which one to use when clocks went back and the time happened twice. */
  wantsFirst: boolean;
  onWantsFirstChange: (value: boolean) => void;
  zone: string;
}) {
  const moments = pastMoments(at, zone, useNow() / 1000);
  const [first, second] = moments;
  const chosen = wantsFirst ? first : moments.at(-1);
  const other = wantsFirst ? second : first;
  return (
    <div className="flex flex-col gap-2">
      <span id="branch-source" className="text-sm leading-none font-medium">
        Data from
      </span>
      <Segmented
        aria-labelledby="branch-source"
        value={value}
        options={SOURCES}
        onChange={onChange}
      />
      {value === "past" ? (
        <>
          <Input
            type="datetime-local"
            step={1}
            aria-label="Point in time"
            aria-describedby="branch-at-hint"
            value={at}
            onChange={(event) => onAtChange(event.target.value)}
            className="font-mono"
            required
          />
          <p id="branch-at-hint" className="text-xs text-muted-foreground">
            In {zoneName(zone)} time
            {chosen === undefined || zone === "UTC" ? "" : ` (${offsetLabel(chosen, zone)})`}. Reaches
            back as far as the recovery window of this project.
          </p>
          {second !== undefined && other !== undefined ? (
            <p className="text-xs text-warn">
              Clocks went back, so this time happened twice.{" "}
              <button
                type="button"
                className="rounded-sm underline underline-offset-4 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
                onClick={() => onWantsFirstChange(!wantsFirst)}
              >
                Use the {wantsFirst ? "second" : "first"} one ({offsetLabel(other, zone)})
              </button>
            </p>
          ) : null}
        </>
      ) : null}
    </div>
  );
}

function StrategyPicker({
  value,
  onChange,
  parent,
}: {
  value: BranchCloneStrategy;
  onChange: (value: BranchCloneStrategy) => void;
  parent: BranchListItem | undefined;
}) {
  const noStandby = value === "warm_standby" && parent && !parent.warmStandbyReady;
  return (
    <fieldset className="flex min-w-0 flex-col gap-2">
      <legend className="mb-2 text-sm leading-none font-medium">Clone strategy</legend>
      <RadioGroup
        value={value}
        onValueChange={(next) => onChange(next as BranchCloneStrategy)}
        className="gap-0 divide-y overflow-hidden rounded-md border"
      >
        {STRATEGIES.map((option) => (
          <Label
            key={option.value}
            htmlFor={`strategy-${option.value}`}
            className={cn(
              "grid cursor-pointer grid-cols-[auto_1fr_auto] items-start gap-x-3 gap-y-1 px-3 py-2.5 font-normal transition-colors hover:bg-accent/50",
              option.value === value && "bg-accent/70",
            )}
          >
            <RadioGroupItem id={`strategy-${option.value}`} value={option.value} />
            <span className="text-sm leading-4 font-medium">{option.label}</span>
            <span className="font-mono text-xs leading-4 text-muted-foreground tabular-nums">
              {option.typical}
            </span>
            <span className="col-span-2 col-start-2 text-xs leading-snug text-muted-foreground">
              {option.detail}
            </span>
          </Label>
        ))}
      </RadioGroup>
      {noStandby ? (
        <p className="text-xs text-warn">
          No standby is streaming from {parent.branch.slug} right now, so this falls back to a file
          clone.
        </p>
      ) : null}
    </fieldset>
  );
}
