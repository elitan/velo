/** Requests within this time of the first are one burst: only the last is worth answering. */
const BURST_MS = 250;
/** Rest between two requests, so a stream of changes doesn't become a stream of requests. */
const PAUSE_MS = 500;
/** How long a busy request may hold up the next one, until we know how long answers take. */
const PATIENCE_MS = 5_000;
/** A request that holds up nobody may take this much longer. */
const ALONE = 6;
/** And this much longer once the connection was lost and is back. */
const AFTER_RECONNECT = 3;
/** No request gets more than this. A laptop that slept during one seems very slow. */
const LIMIT_MS = 180_000;

type Turn<T> = {
  /** Until then a new request replaces this one. */
  burstEnds: number;
  abort: AbortController;
  timer?: ReturnType<typeof setTimeout>;
  /** The connection was lost meanwhile, so the next timeout asks again and is no failure. */
  mayRestart: boolean;
  answer: Promise<T>;
  /** The one after this, shared by all who asked while this one was busy. */
  next?: Promise<T>;
};

export type InTurn<T> = {
  ask: () => Promise<T>;
  /** Tell it when the connection to the server is lost, and when it is back. */
  setConnected: (isConnected: boolean) => void;
};

/**
 * Wraps a large request that is made again after every change. Starting over each
 * time would never get an answer while changes keep coming, so a request that has
 * been busy for a while may finish: its answer goes to `onEarlyAnswer`, and all who
 * asked in the meantime share the next one.
 */
export function inTurn<T>(
  request: (signal: AbortSignal) => Promise<T>,
  onEarlyAnswer: (answer: T) => void,
): InTurn<T> {
  let current: Turn<T> | undefined;
  // Grows with slow answers, so a slow connection gets a long list in the end.
  let patience = PATIENCE_MS;
  let isConnected = false;
  let suspect: Turn<T> | undefined;

  function giveUpAfter(turn: Turn<T>, ms: number) {
    clearTimeout(turn.timer);
    turn.timer = setTimeout(() => {
      patience = Math.min(2 * patience, LIMIT_MS);
      turn.abort.abort(new Error("The server did not answer."));
    }, ms);
  }

  function start(burstEnds: number): Promise<T> {
    const turn = { burstEnds } as Turn<T>;
    current = turn;
    async function load(): Promise<T> {
      const startedAt = Date.now();
      turn.abort = new AbortController();
      turn.mayRestart = false;
      giveUpAfter(turn, Math.min(patience * ALONE, LIMIT_MS));
      try {
        const answer = await request(turn.abort.signal);
        patience = Math.min(Math.max(PATIENCE_MS, 2 * (Date.now() - startedAt)), LIMIT_MS);
        return answer;
      } catch (error) {
        if (turn.mayRestart && !turn.next && turn === current) return load();
        throw error;
      }
    }
    turn.answer = load();
    function finish() {
      clearTimeout(turn.timer);
      if (current === turn && !turn.next) current = undefined;
    }
    turn.answer.then((answer) => {
      if (turn.next) onEarlyAnswer(answer);
      finish();
    }, finish);
    return turn.answer;
  }

  function ask() {
    const turn = current;
    if (!turn) return start(Date.now() + BURST_MS);
    if (turn.next) return turn.next;
    if (Date.now() < turn.burstEnds) {
      turn.abort.abort();
      return start(turn.burstEnds);
    }
    const pause = () => new Promise((resolve) => setTimeout(resolve, PAUSE_MS));
    turn.next = turn.answer.then(pause, pause).then(() => start(0));
    giveUpAfter(turn, patience);
    return turn.next;
  }

  function setConnected(next: boolean) {
    if (next === isConnected) return;
    isConnected = next;
    if (!isConnected) {
      suspect = current;
    } else if (suspect && suspect === current) {
      // Asked over the lost connection, so the answer may never come. If another
      // request is waiting, start that. If not, this may be a slow first load that
      // is doing fine, so let it go on for a while.
      if (suspect.next) return suspect.abort.abort(new Error("The connection was lost."));
      suspect.mayRestart = true;
      giveUpAfter(suspect, Math.min(patience * AFTER_RECONNECT, LIMIT_MS));
    }
  }

  return { ask, setConnected };
}
