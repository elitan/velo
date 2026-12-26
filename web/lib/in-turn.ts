/** Requests within this time of the first are one burst: only the last is worth answering. */
const BURST_MS = 250;
/** Rest between two requests, so a stream of changes doesn't become a stream of requests. */
const PAUSE_MS = 500;
/** As long as the server works on a request. After this the connection is gone. */
const TIMEOUT_MS = 30_000;

type Turn<T> = {
  /** Until then a new request replaces this one. */
  burstEnds: number;
  abort: AbortController;
  answer: Promise<T>;
  /** The one after this, shared by all who asked while this one was busy. */
  next?: Promise<T>;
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
): () => Promise<T> {
  let current: Turn<T> | undefined;

  function start(burstEnds: number): Promise<T> {
    const abort = new AbortController();
    const timer = setTimeout(() => abort.abort(new Error("The server did not answer.")), TIMEOUT_MS);
    const turn: Turn<T> = { burstEnds, abort, answer: request(abort.signal) };
    current = turn;
    function finish() {
      clearTimeout(timer);
      if (current === turn && !turn.next) current = undefined;
    }
    turn.answer.then((answer) => {
      if (turn.next) onEarlyAnswer(answer);
      finish();
    }, finish);
    return turn.answer;
  }

  return function ask() {
    const turn = current;
    if (!turn) return start(Date.now() + BURST_MS);
    if (turn.next) return turn.next;
    if (Date.now() < turn.burstEnds) {
      turn.abort.abort();
      return start(turn.burstEnds);
    }
    const pause = () => new Promise((resolve) => setTimeout(resolve, PAUSE_MS));
    turn.next = turn.answer.then(pause, pause).then(() => start(0));
    return turn.next;
  };
}
