import type { LiveCommitBatchMessage, LiveQueryPatch, ServerToClientMessage } from "./types";

export interface SocketLike {
  /** Bun returns `0` if it threw the message away. A wrapper should return what Bun returned. */
  send(data: string): unknown;
  close?(): void;
  /** Bun: how many bytes still wait for the browser. */
  getBufferedAmount?(): number;
}

/** Messages kept for a browser that does not read. After that, only the newest data is kept. */
const MAX_WAITING = 100;
const FIRST_RETRY_MS = 50;
const MAX_RETRY_MS = 5000;

/**
 * Sends messages in order and keeps what the socket throws away.
 *
 * Bun drops messages while more than 16 MB wait for a browser. From the first dropped message on,
 * everything waits here until the browser has read the rest. Commit batches that wait next to each
 * other become one batch, which leaves the browser in the same state as all of them would.
 */
export class Outbox {
  private waiting: ServerToClientMessage[] = [];
  private timer: ReturnType<typeof setTimeout> | undefined;
  private retryMs = FIRST_RETRY_MS;
  private closed = false;

  constructor(private readonly socket: SocketLike) {}

  send(msg: ServerToClientMessage): void {
    if (this.closed) return;
    if (this.waiting.length === 0) {
      if (this.trySend(msg)) return;
      this.waiting.push(msg);
      this.retryLater();
      return;
    }
    const last = this.waiting.at(-1)!;
    const full = this.waiting.length >= MAX_WAITING;
    if (msg.type === "batch" && last.type === "batch" && (full || sameView(last, msg))) {
      this.waiting[this.waiting.length - 1] = mergeBatches(last, msg);
    } else if (msg.type === "batch" || !full) {
      this.waiting.push(msg);
    }
  }

  close(): void {
    this.closed = true;
    this.waiting = [];
    clearTimeout(this.timer);
  }

  private trySend(msg: ServerToClientMessage): boolean {
    try {
      return this.socket.send(JSON.stringify(msg)) !== 0;
    } catch {
      return true; // socket closed
    }
  }

  private retryLater(): void {
    this.timer = setTimeout(() => this.retry(), this.retryMs);
    this.timer.unref?.();
  }

  private retry(): void {
    if ((this.socket.getBufferedAmount?.() ?? 0) === 0) {
      const before = this.waiting.length;
      while (this.waiting.length > 0 && this.trySend(this.waiting[0]!)) this.waiting.shift();
      // A socket that takes nothing although it is empty is probably closed.
      const stuck = this.waiting.length === before;
      this.retryMs = stuck ? Math.min(this.retryMs * 2, MAX_RETRY_MS) : FIRST_RETRY_MS;
    }
    if (this.waiting.length > 0) this.retryLater();
  }
}

/** Batches of another branch or time-travel pin have commit ids that cannot be compared. */
function sameView(a: LiveCommitBatchMessage, b: LiveCommitBatchMessage): boolean {
  return a.branch === b.branch && a.pinnedCommit === b.pinnedCommit;
}

/** One batch with the same result for the browser as `first` and then `second`. */
export function mergeBatches(
  first: LiveCommitBatchMessage,
  second: LiveCommitBatchMessage,
): LiveCommitBatchMessage {
  // After a branch switch or time travel, `second` has every query of the page.
  if (!sameView(first, second)) return { ...second, rewound: true };

  const patches = new Map<string, LiveQueryPatch>();
  const add = (batch: LiveCommitBatchMessage, force: boolean) => {
    for (const patch of batch.patches) {
      const commitId = patch.commitId ?? batch.commitId;
      const known = patches.get(patch.subKey);
      // The browser skips a result that is older than what it has, so skip it here too.
      if (known && !force && commitId < known.commitId!) continue;
      patches.set(patch.subKey, { ...patch, commitId });
    }
  };
  add(first, true);
  add(second, second.rewound === true);
  return {
    ...second,
    commitId: second.rewound ? second.commitId : Math.max(first.commitId, second.commitId),
    rewound: first.rewound || second.rewound,
    patches: [...patches.values()],
  };
}
