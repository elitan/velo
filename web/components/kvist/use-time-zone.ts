import { useSyncExternalStore } from "react";
import { detectTimeZone, isTimeZone } from "@/lib/timezone";

/** Follows the browser, so the setting still fits after you travel. */
export const LOCAL = "local";

const KEY = "kvist:time-zone";
const listeners = new Set<() => void>();
let choice = readChoice();

function readChoice(): string {
  try {
    const saved = localStorage.getItem(KEY);
    return saved && isTimeZone(saved) ? saved : LOCAL;
  } catch {
    return LOCAL;
  }
}

function notify() {
  for (const listener of listeners) listener();
}

function onStorage(event: StorageEvent) {
  if (event.key !== KEY && event.key !== null) return;
  choice = readChoice();
  notify();
}

function subscribe(listener: () => void): () => void {
  if (listeners.size === 0) addEventListener("storage", onStorage);
  listeners.add(listener);
  return function unsubscribe() {
    listeners.delete(listener);
    if (listeners.size === 0) removeEventListener("storage", onStorage);
  };
}

/** `LOCAL` or an IANA name. */
export function setTimeZone(next: string) {
  choice = next;
  try {
    localStorage.setItem(KEY, next);
  } catch {
    // Private windows may refuse storage. The choice still holds until reload.
  }
  notify();
}

/** The zone recovery times are shown in, as an IANA name. */
export function currentTimeZone(): string {
  return choice === LOCAL ? detectTimeZone() : choice;
}

export function useTimeZone(): { choice: string; zone: string } {
  const value = useSyncExternalStore(subscribe, () => choice);
  return { choice: value, zone: value === LOCAL ? detectTimeZone() : value };
}
