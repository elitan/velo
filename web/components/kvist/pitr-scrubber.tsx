import { useState, type PointerEvent, type ReactNode } from "react";
import { formatDateTime } from "@/lib/format";
import { fromWall, toWall } from "@/lib/timezone";
import { cn } from "@/lib/utils";
import { Segmented } from "./segmented";

/** Where a recovery can start. `time` is in Unix seconds, like everything here. */
export type Anchor = { kind: "snapshot" | "backup"; time: number; name: string };

const HOUR = 3600;
const DAY = 24 * HOUR;

const ZOOMS = [
  { value: "all", label: "Whole window", secs: Infinity },
  { value: "1d", label: "24h", secs: DAY },
  { value: "1h", label: "1h", secs: HOUR },
  { value: "5m", label: "5m", secs: 300 },
] as const;
type Zoom = (typeof ZOOMS)[number]["value"];

// Half the width of the invisible native thumb. The drawing is inset by the same amount.
const INSET_PX = 8;

/**
 * Picks a second inside the recoverable window. A native range input does the
 * work, so mouse, touch, keyboard and screen readers all behave as expected.
 */
export function PitrScrubber({
  start,
  end,
  value,
  anchors,
  replayFrom,
  zone,
  quickPicks,
  onChange,
}: {
  start: number;
  end: number;
  value: number;
  anchors: Anchor[];
  /** Where recovery starts replaying changes. Leave out when nothing is replayed. */
  replayFrom?: number;
  /** IANA time zone for the axis. */
  zone: string;
  /** Sits above the track, opposite the zoom. */
  quickPicks: ReactNode;
  onChange: (time: number) => void;
}) {
  const [zoom, setZoom] = useState<Zoom>("all");
  // The left edge of a zoomed view. It holds still while you drag.
  const [zoomFrom, setZoomFrom] = useState(start);
  // Where the mouse points, as a share of the track.
  const [hover, setHover] = useState<number | null>(null);

  const zooms = ZOOMS.filter((z) => z.value === "all" || z.secs < end - start);
  const span = zooms.find((z) => z.value === zoom)?.secs ?? Infinity;
  const [from, to] = resolveView({ start, end, value, span, zoomFrom });
  const pct = (time: number) => (to > from ? ((time - from) / (to - from)) * 100 : 100);
  const replayPct = replayFrom === undefined ? null : Math.max(0, pct(replayFrom));

  function changeZoom(next: Zoom) {
    const secs = ZOOMS.find((z) => z.value === next)?.secs ?? Infinity;
    setZoom(next);
    setZoomFrom(Number.isFinite(secs) ? centered(value, secs) : start);
  }

  function trackHover(event: PointerEvent<HTMLInputElement>) {
    // While dragging, the cursor itself shows the time.
    if (event.pointerType !== "mouse" || event.buttons !== 0) {
      setHover(null);
      return;
    }
    const box = event.currentTarget.getBoundingClientRect();
    const share = (event.clientX - box.left - INSET_PX) / (box.width - 2 * INSET_PX);
    setHover(Math.min(1, Math.max(0, share)));
  }

  return (
    <div>
      <div className="mb-3 flex min-h-8 flex-wrap items-center justify-between gap-x-4 gap-y-2">
        {quickPicks}
        {zooms.length > 1 ? (
          <Segmented aria-label="Zoom" value={zoom} options={zooms} onChange={changeZoom} />
        ) : null}
      </div>

      <div className="relative">
        <input
          type="range"
          aria-label="Recovery time"
          aria-valuetext={formatDateTime(new Date(value * 1000).toISOString(), zone)}
          min={from}
          max={to}
          step={1}
          value={value}
          onPointerMove={trackHover}
          onPointerDown={() => setHover(null)}
          onPointerLeave={() => setHover(null)}
          onChange={(event) => {
            // Hold the view where it is drawn, so it doesn't shift under the pointer.
            setZoomFrom(from);
            onChange(event.target.valueAsNumber);
          }}
          className="peer absolute inset-0 z-10 m-0 size-full cursor-ew-resize touch-pan-y appearance-none opacity-0 [&::-moz-range-thumb]:size-4 [&::-moz-range-thumb]:border-0 [&::-webkit-slider-thumb]:size-4 [&::-webkit-slider-thumb]:appearance-none"
        />
        <div
          aria-hidden="true"
          className="h-16 rounded-md border bg-background px-2 peer-focus-visible:border-ring peer-focus-visible:ring-[3px] peer-focus-visible:ring-ring/50"
        >
          <div className="relative h-full">
            {/* What comes back: everything up to the cursor. */}
            <span
              className="absolute inset-y-0 -left-2 rounded-l-[5px] bg-foreground/[0.06]"
              style={{ width: `calc(${pct(value)}% + 0.5rem)` }}
            />
            {/* What doesn't: everything written after it. */}
            <span
              className={cn("absolute inset-y-0 -right-2 rounded-r-[5px]", HATCH)}
              style={{ left: `${pct(value)}%` }}
            />
            {replayPct === null ? null : (
              <span
                className="absolute inset-y-0 bg-live/20"
                style={{ left: `${replayPct}%`, width: `${pct(value) - replayPct}%` }}
              />
            )}
            {visibleMarks(anchors, from, to).map((mark) => (
              <span
                key={`${mark.kind}-${mark.time}`}
                className={cn("absolute bottom-0 -translate-x-1/2", MARKS[mark.kind])}
                style={{ left: `${pct(mark.time)}%` }}
              />
            ))}
            {hover === null ? null : (
              <span
                className="absolute inset-y-0 w-px -translate-x-1/2 bg-foreground/40"
                style={{ left: `${hover * 100}%` }}
              />
            )}
            <span
              className="absolute inset-y-0 w-0.5 -translate-x-1/2 bg-live"
              style={{ left: `${pct(value)}%` }}
            >
              <span className="absolute top-1/2 left-1/2 h-7 w-2 -translate-1/2 rounded-full border-2 border-card bg-live" />
            </span>
          </div>
        </div>
        {hover === null ? null : (
          <span
            aria-hidden="true"
            className="pointer-events-none absolute bottom-full z-20 mb-1.5 -translate-x-1/2 rounded-md border bg-popover px-2 py-1 text-xs whitespace-nowrap tabular-nums shadow-md"
            style={{ left: `clamp(4.5rem, ${hover * 100}%, 100% - 4.5rem)` }}
          >
            {formatDateTime(new Date((from + hover * (to - from)) * 1000).toISOString(), zone)}
          </span>
        )}
      </div>

      <div aria-hidden="true" className="relative mx-2 mt-2 h-4 text-xs text-muted-foreground">
        {axisTicks(from, to, zone).map(({ time, label }) => (
          <span
            key={time}
            className="absolute -translate-x-1/2 whitespace-nowrap tabular-nums"
            style={{ left: `${pct(time)}%` }}
          >
            {label}
          </span>
        ))}
        {to === end ? <span className="absolute right-0 text-foreground">Now</span> : null}
      </div>
    </div>
  );
}

const MARKS: Record<Anchor["kind"], string> = {
  backup: "h-6 w-0.5 rounded-t-full bg-foreground",
  snapshot: "h-3 w-px bg-foreground/50",
};

const HATCH =
  "bg-[repeating-linear-gradient(135deg,color-mix(in_oklab,var(--foreground)_14%,transparent)_0_1px,transparent_1px_6px)]";

/** Names everything drawn on the track. */
export function PitrLegend({ replays }: { replays: boolean }) {
  return (
    <ul className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground">
      <LegendItem swatch="h-2.5 w-px bg-foreground/50">Snapshot</LegendItem>
      <LegendItem swatch={cn(MARKS.backup, "h-3.5")}>Backup</LegendItem>
      {replays ? <LegendItem swatch="size-3 rounded-[3px] bg-live/30">Replayed</LegendItem> : null}
      <LegendItem swatch={cn("size-3 rounded-[3px] border", HATCH)}>Left out</LegendItem>
    </ul>
  );
}

function LegendItem({ swatch, children }: { swatch: string; children: string }) {
  return (
    <li className="flex items-center gap-1.5">
      <span aria-hidden="true" className={swatch} />
      {children}
    </li>
  );
}

function centered(value: number, span: number): number {
  return Math.round(value - span / 2);
}

/** The visible range. Follows the value when a preset or typed time jumps out of it. */
function resolveView({
  start,
  end,
  value,
  span,
  zoomFrom,
}: {
  start: number;
  end: number;
  value: number;
  span: number;
  zoomFrom: number;
}): [number, number] {
  if (span >= end - start) return [start, end];
  const isInside = value >= zoomFrom && value <= zoomFrom + span;
  const wanted = isInside ? zoomFrom : centered(value, span);
  const from = Math.max(start, Math.min(end - span, wanted));
  return [from, from + span];
}

/** At most one mark of each kind per slot, so a month of snapshots stays readable. */
function visibleMarks(anchors: Anchor[], from: number, to: number): Anchor[] {
  const SLOTS = 160;
  const slots = new Map<string, Anchor>();
  for (const anchor of anchors) {
    if (anchor.time < from || anchor.time > to || to <= from) continue;
    const slot = Math.floor(((anchor.time - from) / (to - from)) * SLOTS);
    slots.set(`${anchor.kind}-${slot}`, anchor);
  }
  return [...slots.values()];
}

const TICK_STEPS = [
  1,
  5,
  15,
  30,
  60,
  5 * 60,
  15 * 60,
  30 * 60,
  HOUR,
  3 * HOUR,
  6 * HOUR,
  12 * HOUR,
  DAY,
  2 * DAY,
  7 * DAY,
  14 * DAY,
  30 * DAY,
  90 * DAY,
];
const MAX_TICKS = 5;

/** Round times on the clock in `zone`, a handful per view. */
function axisTicks(
  from: number,
  to: number,
  zone: string,
): Array<{ time: number; label: string }> {
  const range = to - from;
  if (range <= 0) return [];
  const step = TICK_STEPS.find((s) => range / s <= MAX_TICKS) ?? 90 * DAY;
  const ticks = new Map<number, string>();
  // Stepping on the wall clock keeps midnight at midnight when clocks change.
  for (let wall = Math.ceil(toWall(from, zone) / step) * step; ; wall += step) {
    const time = fromWall(wall, zone);
    if (time > to) break;
    // Labels too close to an edge would be cut off or run into "Now".
    const at = (time - from) / range;
    if (at > 0.05 && at < 0.84) ticks.set(time, tickLabel(wall, step));
  }
  return [...ticks].map(([time, label]) => ({ time, label }));
}

/** `wall` already holds the local clock time, so it is formatted as if it were UTC. */
function tickLabel(wall: number, step: number): string {
  const date = new Date(wall * 1000);
  if (step >= DAY || wall % DAY === 0) {
    return date.toLocaleDateString(undefined, { timeZone: "UTC", month: "short", day: "numeric" });
  }
  return date.toLocaleTimeString(undefined, {
    timeZone: "UTC",
    hour: "2-digit",
    minute: "2-digit",
    second: step < 60 ? "2-digit" : undefined,
  });
}
