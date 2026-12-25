import type { BranchStatus } from "northstack";
import { cn } from "@/lib/utils";

type StatusMeta = { label: string; detail?: string; dot: string; pill: string; text: string };

const STATUS: Record<BranchStatus, StatusMeta> = {
  creating: {
    label: "Creating",
    dot: "bg-warn animate-pulse",
    pill: "border-warn/25 bg-warn/10 text-warn",
    text: "text-warn",
  },
  running: {
    label: "Running",
    dot: "bg-live",
    pill: "border-live/25 bg-live/10 text-live",
    text: "text-foreground",
  },
  frozen: {
    label: "Frozen",
    detail: "<2ms wake",
    dot: "bg-frozen",
    pill: "border-frozen/25 bg-frozen/10 text-frozen",
    text: "text-frozen",
  },
  stopped: {
    label: "Stopped",
    detail: "0 MB RAM",
    dot: "border border-idle bg-transparent",
    pill: "border-border bg-muted/50 text-muted-foreground",
    text: "text-muted-foreground",
  },
  error: {
    label: "Error",
    dot: "bg-destructive",
    pill: "border-destructive/30 bg-destructive/10 text-destructive",
    text: "font-medium text-destructive",
  },
};

export function statusLabel(status: BranchStatus): string {
  return STATUS[status].label;
}

export function StatusDot({ status, className }: { status: BranchStatus; className?: string }) {
  return (
    <span
      role="img"
      aria-label={STATUS[status].label}
      className={cn("inline-block size-2 shrink-0 rounded-full", STATUS[status].dot, className)}
    />
  );
}

/** The state as a word, for rows that already show a dot. */
export function StatusText({ status }: { status: BranchStatus }) {
  const { label, detail, text } = STATUS[status];
  return (
    <span title={detail} className={text}>
      {label}
    </span>
  );
}

export function StatusPill({ status, compact }: { status: BranchStatus; compact?: boolean }) {
  const meta = STATUS[status];
  return (
    <span
      className={cn(
        "inline-flex h-6 items-center gap-1.5 rounded-full border px-2 text-xs font-medium whitespace-nowrap",
        meta.pill,
      )}
    >
      <span aria-hidden="true" className={cn("size-1.5 rounded-full", meta.dot)} />
      {meta.label}
      {meta.detail && !compact ? (
        <span className="font-normal tabular-nums opacity-80">· {meta.detail}</span>
      ) : null}
    </span>
  );
}
