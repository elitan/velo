import type { RealtimeStatus } from "northstack";

const FIRST_RETRY_MS = 1_000;
const MAX_RETRY_MS = 15_000;

export type StreamGate = {
  /** Whether this tab may hold the event stream now. */
  isOpen: () => boolean;
  subscribe: (listener: () => void) => () => void;
  setVisible: (isVisible: boolean) => void;
  /**
   * Tell it every change. Returns "back" when the stream is open after a time in which
   * events were missed, and "refused" when the server didn't accept it.
   */
  setStatus: (status: RealtimeStatus) => "back" | "refused" | undefined;
  stop: () => void;
};

/**
 * Decides when a tab holds the event stream. Over HTTP/1.1 a browser opens six
 * connections to a server for all tabs together, and a stream keeps one busy, so
 * six tabs with a stream would leave none for requests. Only visible tabs hold one.
 *
 * The browser gives up on a stream when it gets an error page, such as the 502 of
 * a proxy while the server restarts. This tries again, less and less often.
 */
export function streamGate(isVisible: boolean): StreamGate {
  const listeners = new Set<() => void>();
  let hasMissed = !isVisible;
  let status: RealtimeStatus = "idle";
  let retries = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;

  const isOpen = () => isVisible && timer === undefined;

  function notify() {
    for (const listener of [...listeners]) listener();
  }
  function forgetRetry() {
    clearTimeout(timer);
    timer = undefined;
    retries = 0;
  }
  function retryLater() {
    const wait = Math.min(FIRST_RETRY_MS * 2 ** retries, MAX_RETRY_MS);
    retries += 1;
    hasMissed = true;
    // Not all at the same moment, when a server comes back to many dashboards.
    timer = setTimeout(
      () => {
        timer = undefined;
        notify();
      },
      wait * (0.75 + Math.random() / 2),
    );
    notify();
  }

  return {
    isOpen,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    setVisible(next) {
      if (next === isVisible) return;
      isVisible = next;
      hasMissed = true;
      forgetRetry();
      notify();
    },
    setStatus(next) {
      const wasTrying = status !== "idle";
      status = next;
      if (next === "open") {
        retries = 0;
        const isBack = hasMissed;
        hasMissed = false;
        return isBack ? "back" : undefined;
      }
      // Idle while the gate is open: the browser gave up.
      if (next === "idle" && wasTrying && isOpen()) {
        retryLater();
        return "refused";
      }
    },
    stop() {
      forgetRetry();
      status = "idle";
      hasMissed = true;
    },
  };
}
