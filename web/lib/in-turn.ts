/** Requests within this time of the first are one burst: only the last is worth answering. */
const BURST_MS = 250;
/** Rest between two requests, so a stream of changes doesn't become a stream of requests. */
const PAUSE_MS = 500;
/** How long a busy request may hold up the next one, until we know how long answers take. */
const PATIENCE_MS = 5_000;
/** A request that holds up nobody may take this much longer. */
const ALONE = 6;

type Turn<T> = {
  /** Until then a new request replaces this one. */
  burstEnds: number;
  abort: AbortController;
  timer?: ReturnType<typeof setTimeout>;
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
      patience *= 2;
      turn.abort.abort(new Error("The server did not answer."));
    }, ms);
  }

  function start(burstEnds: number): Promise<T> {
    const abort = new AbortController();
    const startedAt = Date.now();
    const turn: Turn<T> = { burstEnds, abort, answer: request(abort.signal) };
    current = turn;
    giveUpAfter(turn, patience * ALONE);
    function finish() {
      clearTimeout(turn.timer);
      if (current === turn && !turn.next) current = undefined;
    }
    turn.answer.then((answer) => {
      patience = Math.max(PATIENCE_MS, 2 * (Date.now() - startedAt));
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
      // Asked over the lost connection, so the answer may never come.
      suspect.abort.abort(new Error("The connection was lost."));
    }
  }

  return { ask, setConnected };
}
