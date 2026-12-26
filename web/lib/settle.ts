export type Settled = { request: () => void; stop: () => void };

/**
 * Runs `job` once requests have stopped for `quietMs`, or `maxWaitMs` after the
 * first one if they never do. For work that is too expensive to follow every change.
 */
export function settle(job: () => void, quietMs: number, maxWaitMs: number): Settled {
  let quiet: ReturnType<typeof setTimeout> | undefined;
  let deadline: ReturnType<typeof setTimeout> | undefined;

  function stop() {
    clearTimeout(quiet);
    clearTimeout(deadline);
    quiet = deadline = undefined;
  }
  function run() {
    stop();
    job();
  }
  return {
    request() {
      clearTimeout(quiet);
      quiet = setTimeout(run, quietMs);
      deadline ??= setTimeout(run, maxWaitMs);
    },
    stop,
  };
}
