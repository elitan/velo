import { useSyncExternalStore } from "react";
import { formatDateTime, formatDuration } from "@/lib/format";

// One shared clock for every relative time on the page.
const TICK_MS = 5_000;
let now = Date.now();
let timer: ReturnType<typeof setInterval> | undefined;
const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  if (timer === undefined) {
    now = Date.now();
    timer = setInterval(function tick() {
      now = Date.now();
      for (const fn of listeners) fn();
    }, TICK_MS);
  }
  return function unsubscribe() {
    listeners.delete(listener);
    if (listeners.size === 0) {
      clearInterval(timer);
      timer = undefined;
    }
  };
}

function getNow(): number {
  return now;
}

/** Current time in ms, refreshed every few seconds. */
export function useNow(): number {
  return useSyncExternalStore(subscribe, getNow);
}

export function TimeAgo({ iso, className }: { iso: string; className?: string }) {
  const secs = (useNow() - new Date(iso).getTime()) / 1000;
  return (
    <time dateTime={iso} title={formatDateTime(iso)} className={className}>
      {secs < 10 ? "just now" : `${formatDuration(secs)} ago`}
    </time>
  );
}
