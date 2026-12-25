import { useState, type FormEvent, type ReactNode } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { ChevronRightIcon } from "lucide-react";
import { api, type BackupPolicy, type UpdateBackupPolicyInput } from "northstack";
import { Collapsible } from "radix-ui";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { formatDuration, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog, FormError } from "./confirm-dialog";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { Section } from "./section";
import { Segmented } from "./segmented";
import { TimeAgo } from "./time";
import { useIsNativeEngine } from "./use-native-engine";

const MAX_PITR_HOURS = 8760;

type Preset = { value: string; label: string };

const PITR_PRESETS: Preset[] = [
  { value: "0", label: "Off" },
  { value: "24", label: "24h" },
  { value: "168", label: "7d" },
  { value: "336", label: "14d" },
  { value: "720", label: "30d" },
];
const RETENTION_PRESETS: Preset[] = [
  { value: "30", label: "30 days" },
  { value: "90", label: "90 days" },
  { value: "365", label: "1 year" },
  { value: "1825", label: "5 years" },
  { value: "0", label: "Forever" },
];
const SCHEDULE_PRESETS: Preset[] = [
  { value: "0", label: "Manual" },
  { value: "6", label: "Every 6h" },
  { value: "12", label: "Every 12h" },
  { value: "24", label: "Daily" },
  { value: "168", label: "Weekly" },
];
const ANCHOR_PRESETS: Preset[] = [
  { value: "15", label: "Every 15m" },
  { value: "60", label: "Every 1h" },
  { value: "0", label: "Off" },
];

/** Keeps a value set through the API visible, even when no preset matches it. */
function withSaved(presets: Preset[], saved: number, label: string): Preset[] {
  const value = String(saved);
  return presets.some((p) => p.value === value) ? presets : [...presets, { value, label }];
}

export function BackupPolicyCard({
  projectId,
  rootSlug,
}: {
  projectId: string;
  rootSlug: string;
}) {
  return (
    <Section
      title="Backup policy"
      description="How far back you can go, and how long copies are kept."
    >
      <PanelBoundary fallback={<SkeletonRows rows={5} />}>
        <PolicyForm projectId={projectId} rootSlug={rootSlug} />
      </PanelBoundary>
    </Section>
  );
}

type Draft = Partial<
  Omit<BackupPolicy, "projectId" | "updatedAt" | "pitrRetentionHours">
>;

function PolicyForm({ projectId, rootSlug }: { projectId: string; rootSlug: string }) {
  const queryClient = useQueryClient();
  const policy = api.backups.getPolicy.useQuery({ projectId });
  const isNative = useIsNativeEngine();
  // Only what you changed, so a save from elsewhere still shows through.
  const [draft, setDraft] = useState<Draft>({});
  const [pitrText, setPitrText] = useState<string | null>(null);
  const [pickedCustom, setPickedCustom] = useState(false);
  const [confirming, setConfirming] = useState(false);

  const form = { ...policy, ...draft };
  const hours = pitrText ?? String(policy.pitrRetentionHours);
  const pitrHours = /^\d+$/.test(hours) ? Number(hours) : NaN;
  const isPitrValid = pitrHours <= MAX_PITR_HOURS;
  const isCustom = pickedCustom || !PITR_PRESETS.some((p) => p.value === hours);
  const isOff = pitrHours === 0;
  const missingBucket = form.s3Enabled && !form.s3Bucket?.trim();
  const shrinks = pitrHours < policy.pitrRetentionHours;
  const isDirty =
    hours !== String(policy.pitrRetentionHours) ||
    (Object.keys(draft) as Array<keyof Draft>).some(
      (key) => (form[key] ?? "") !== (policy[key] ?? ""),
    );

  function reset() {
    setDraft({});
    setPitrText(null);
    setPickedCustom(false);
  }

  const save = api.backups.updatePolicy.useMutation({
    onSuccess: (next) => {
      queryClient.setQueryData(["backups", "getPolicy", { projectId }], next);
      reset();
      setConfirming(false);
      toast.success("Backup policy saved");
    },
  });

  function submitPolicy() {
    const input: UpdateBackupPolicyInput = {
      projectId,
      pitrRetentionHours: pitrHours,
      backupRetentionDays: form.backupRetentionDays,
      scheduleIntervalHours: form.scheduleIntervalHours,
      snapshotIntervalMinutes: form.snapshotIntervalMinutes,
      s3Enabled: form.s3Enabled,
      s3Endpoint: form.s3Endpoint ?? undefined,
      s3Bucket: form.s3Bucket ?? undefined,
      s3Region: form.s3Region,
      s3Prefix: form.s3Prefix,
    };
    save.mutate(input);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    // Shortening the window throws history away, so that one asks first.
    if (shrinks) {
      save.reset();
      setConfirming(true);
    } else {
      submitPolicy();
    }
  }

  function change(patch: Draft) {
    setDraft((prev) => ({ ...prev, ...patch }));
  }

  return (
    <form onSubmit={submit}>
      <div className="divide-y">
        <PolicyRow
          id="policy-pitr"
          label="Point-in-time window"
          hint={`Recover ${rootSlug} to any second this far back.`}
        >
          <div className="flex flex-wrap items-center gap-3">
            <Segmented
              aria-labelledby="policy-pitr"
              aria-describedby="policy-pitr-hint"
              value={isCustom ? "custom" : hours}
              options={[...PITR_PRESETS, { value: "custom", label: "Custom" }]}
              onChange={(next) => {
                setPickedCustom(next === "custom");
                setPitrText(next === "custom" ? hours : next);
              }}
            />
            {isCustom ? (
              <div className="flex items-center gap-2">
                <Input
                  type="number"
                  inputMode="numeric"
                  min={0}
                  max={MAX_PITR_HOURS}
                  step={1}
                  value={hours}
                  onChange={(event) => {
                    setPickedCustom(true);
                    setPitrText(event.target.value);
                  }}
                  aria-label="Point-in-time window in hours"
                  aria-invalid={!isPitrValid}
                  className="h-8 w-24 font-mono tabular-nums"
                />
                <span className="text-xs text-muted-foreground tabular-nums">
                  {isPitrValid
                    ? `hours${pitrHours >= 24 ? `, ${formatDuration(pitrHours * 3600)}` : ""}`
                    : `hours, 0 to ${MAX_PITR_HOURS}`}
                </span>
              </div>
            ) : null}
          </div>
        </PolicyRow>
        <PolicyRow
          id="policy-anchors"
          label="Automatic snapshots"
          hint={
            isOff
              ? "Needs a point-in-time window."
              : isNative
                ? `Local snapshots of ${rootSlug}, ready to roll back to or branch from.`
                : "Local copies recovery can start from. More of them means less to replay."
          }
        >
          <Segmented
            aria-labelledby="policy-anchors"
            aria-describedby="policy-anchors-hint"
            disabled={isOff}
            value={String(form.snapshotIntervalMinutes)}
            options={withSaved(
              ANCHOR_PRESETS,
              policy.snapshotIntervalMinutes,
              `Every ${formatDuration(policy.snapshotIntervalMinutes * 60)}`,
            )}
            onChange={(next) => change({ snapshotIntervalMinutes: Number(next) })}
          />
        </PolicyRow>
        <PolicyRow
          id="policy-schedule"
          label="Full backups"
          hint={`Compressed copies of ${rootSlug}, added to the vault.`}
        >
          <Segmented
            aria-labelledby="policy-schedule"
            aria-describedby="policy-schedule-hint"
            value={String(form.scheduleIntervalHours)}
            options={withSaved(
              SCHEDULE_PRESETS,
              policy.scheduleIntervalHours,
              `Every ${formatDuration(policy.scheduleIntervalHours * 3600)}`,
            )}
            onChange={(next) => change({ scheduleIntervalHours: Number(next) })}
          />
        </PolicyRow>
        <PolicyRow
          id="policy-retention"
          label="Keep backups for"
          hint="Applies to new backups. Existing ones keep their date, and pinned ones never expire."
        >
          <Segmented
            aria-labelledby="policy-retention"
            aria-describedby="policy-retention-hint"
            value={String(form.backupRetentionDays)}
            options={withSaved(
              RETENTION_PRESETS,
              policy.backupRetentionDays,
              plural(policy.backupRetentionDays, "day"),
            )}
            onChange={(next) => change({ backupRetentionDays: Number(next) })}
          />
        </PolicyRow>
        <OffsiteFields
          projectId={projectId}
          form={form}
          onChange={change}
          missingBucket={missingBucket}
        />
      </div>

      <footer className="flex min-h-14 flex-wrap items-center justify-between gap-3 border-t px-4 py-3">
        <p role="status" className={cn("text-xs text-muted-foreground", isDirty && "text-warn")}>
          {isDirty ? (
            "Unsaved changes"
          ) : (
            <>
              Last changed <TimeAgo iso={policy.updatedAt} />
            </>
          )}
        </p>
        {isDirty ? (
          <div className="flex gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={save.isPending}
              onClick={reset}
            >
              Discard
            </Button>
            <Button
              type="submit"
              size="sm"
              disabled={!isPitrValid || missingBucket || save.isPending}
            >
              {save.isPending ? "Saving…" : "Save policy"}
            </Button>
          </div>
        ) : null}
        {confirming ? null : <FormError message={save.error?.message} />}
      </footer>

      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={
          isOff
            ? "Turn off point-in-time recovery?"
            : `Shorten the window to ${formatDuration(pitrHours * 3600)}?`
        }
        description={
          <p>
            {isOff
              ? "Kvist deletes the recorded history within about 15 minutes."
              : `Kvist deletes history older than ${formatDuration(pitrHours * 3600)} within about 15 minutes.`}{" "}
            Turning the window back up won't bring it back. Backups in the vault aren't affected.
          </p>
        }
        confirmLabel={isOff ? "Turn off" : "Shorten window"}
        pendingLabel="Saving…"
        destructive
        pending={save.isPending}
        error={save.error?.message}
        onConfirm={submitPolicy}
      />
    </form>
  );
}

function PolicyRow({
  id,
  label,
  hint,
  children,
}: {
  id: string;
  label: string;
  hint: string;
  children: ReactNode;
}) {
  return (
    <div className="grid items-center gap-x-8 gap-y-3 px-4 py-3.5 lg:grid-cols-[16rem_minmax(0,1fr)] xl:grid-cols-[20rem_minmax(0,1fr)]">
      <div>
        <p id={id} className="text-sm font-medium">
          {label}
        </p>
        <p id={`${id}-hint`} className="mt-0.5 text-xs text-muted-foreground">
          {hint}
        </p>
      </div>
      {children}
    </div>
  );
}

function OffsiteFields({
  projectId,
  form,
  onChange,
  missingBucket,
}: {
  projectId: string;
  form: BackupPolicy;
  onChange: (patch: Draft) => void;
  missingBucket: boolean;
}) {
  const [open, setOpen] = useState(false);
  const status = api.backups.status.useQuery({ projectId });
  const testS3 = api.backups.testS3.useMutation({
    onSuccess: (res) => {
      if (res.ok) {
        toast.success(res.message);
      } else {
        toast.error(res.message);
      }
    },
  });
  return (
    <Collapsible.Root open={open} onOpenChange={setOpen}>
      <Collapsible.Trigger className="flex w-full items-center gap-2 px-4 py-3.5 text-left text-sm font-medium transition-colors outline-none hover:bg-accent/40 focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:ring-inset">
        <ChevronRightIcon
          aria-hidden="true"
          className={cn("size-4 text-muted-foreground transition-transform", open && "rotate-90")}
        />
        Off-site target (S3 / R2)
        <span className="ml-auto text-xs font-normal text-muted-foreground">
          {form.s3Enabled ? form.s3Bucket || "No bucket yet" : "Not set"}
        </span>
      </Collapsible.Trigger>
      <Collapsible.Content className="flex flex-col gap-5 px-4 pt-1 pb-5">
        <p className="max-w-prose text-xs text-muted-foreground">
          Uploads compressed full backups and WAL segments off-site using AWS SigV4. Credentials
          are read from{" "}
          <code className="font-mono text-foreground">KVIST_S3_ACCESS_KEY_ID</code> and{" "}
          <code className="font-mono text-foreground">KVIST_S3_SECRET_ACCESS_KEY</code>:{" "}
          <span className={status.s3CredentialsConfigured ? "text-live" : "text-warn"}>
            {status.s3CredentialsConfigured ? "detected" : "not set in environment"}
          </span>
          .
        </p>
        <div className="flex flex-wrap items-center gap-3">
          <Switch
            id="s3-enabled"
            checked={form.s3Enabled}
            onCheckedChange={(s3Enabled) => onChange({ s3Enabled })}
          />
          <Label htmlFor="s3-enabled">Replicate backups &amp; WAL to S3 / R2</Label>
          <Button
            type="button"
            variant="outline"
            size="xs"
            className="ml-auto"
            disabled={!form.s3Enabled || testS3.isPending}
            onClick={() => testS3.mutate({ projectId })}
          >
            {testS3.isPending ? "Testing…" : "Test S3 connection"}
          </Button>
        </div>
        <div className="grid max-w-3xl gap-4 sm:grid-cols-2">
          <TextField
            id="s3-endpoint"
            label="Endpoint"
            placeholder="https://<account>.r2.cloudflarestorage.com"
            value={form.s3Endpoint ?? ""}
            disabled={!form.s3Enabled}
            onChange={(s3Endpoint) => onChange({ s3Endpoint })}
          />
          <TextField
            id="s3-bucket"
            label="Bucket"
            placeholder="kvist-backups"
            value={form.s3Bucket ?? ""}
            disabled={!form.s3Enabled}
            error={missingBucket ? "A bucket is required." : undefined}
            onChange={(s3Bucket) => onChange({ s3Bucket })}
          />
          <TextField
            id="s3-region"
            label="Region"
            placeholder="auto"
            value={form.s3Region}
            disabled={!form.s3Enabled}
            onChange={(s3Region) => onChange({ s3Region })}
          />
          <TextField
            id="s3-prefix"
            label="Path prefix"
            placeholder="kvist-backups"
            value={form.s3Prefix}
            disabled={!form.s3Enabled}
            onChange={(s3Prefix) => onChange({ s3Prefix })}
          />
        </div>
      </Collapsible.Content>
    </Collapsible.Root>
  );
}

function TextField({
  id,
  label,
  value,
  placeholder,
  disabled,
  error,
  onChange,
}: {
  id: string;
  label: string;
  value: string;
  placeholder: string;
  disabled: boolean;
  error?: string;
  onChange: (value: string) => void;
}) {
  return (
    <div className="flex min-w-0 flex-col gap-2">
      <Label htmlFor={id}>{label}</Label>
      <Input
        id={id}
        value={value}
        placeholder={placeholder}
        disabled={disabled}
        autoComplete="off"
        spellCheck={false}
        aria-invalid={error !== undefined}
        aria-describedby={error ? `${id}-error` : undefined}
        onChange={(event) => onChange(event.target.value)}
        className="h-8 font-mono text-xs md:text-xs"
      />
      {error ? (
        <p id={`${id}-error`} className="text-xs text-destructive">
          {error}
        </p>
      ) : null}
    </div>
  );
}
