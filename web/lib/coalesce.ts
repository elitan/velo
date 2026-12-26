/** The longest a slow run holds back the next one. */
const MAX_PAUSE_MS = 5_000;

export type Coalesced = { request: () => void; stop: () => void };

/**
 * Runs `job` at once, then again for as long as requests keep coming. Runs never
 * overlap, and all requests made during a run or the pause after it share one
 * more run, so the last request is never lost.
 *
 * The pause is `gapMs`, or as long as the run took. That keeps a page that is
 * slow to load from asking the server for the next answer all the time.
 */
export function coalesce(job: () => unknown, gapMs: number): Coalesced {
  let isBusy = false;
  let isWanted = false;
  let isStopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;

  async function run() {
    isBusy = true;
    isWanted = false;
    const started = performance.now();
    try {
      await job();
    } catch (error) {
      console.error("coalesced job failed:", error);
    }
    if (isStopped) return;
    const pause = Math.max(gapMs, Math.min(performance.now() - started, MAX_PAUSE_MS));
    timer = setTimeout(() => {
      isBusy = false;
      if (isWanted) void run();
    }, pause);
  }

  return {
    request() {
      if (isStopped) return;
      if (isBusy) isWanted = true;
      else void run();
    },
    stop() {
      isStopped = true;
      clearTimeout(timer);
    },
  };
}
