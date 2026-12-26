import { encodeMessage } from "./frames";
import type { LiveCommitBatchMessage, LiveQueryPatch, ServerToClientMessage } from "./types";

export interface SocketLike {
  send(data: string): unknown;
  close?(): void;
  /** Bun: how many bytes still wait for the browser. Needed to see that a message was dropped. */
  getBufferedAmount?(): number;
}

/** Messages kept for a browser that does not read. After that, only the newest data is kept. */
const MAX_WAITING = 100;
const RETRY_MS = 50;

/**
 * Sends messages in order and keeps what the socket throws away.
 *
 * Bun drops messages while more than 16 MB wait for a browser. From the first dropped message on,
 * everything waits here until the browser has read the rest. Commit batches that follow each other
 * become one batch, which leaves the browser in the same state as all of them would.
 */
export class Outbox {
  private waiting: ServerToClientMessage[] = [];
  private timer: ReturnType<typeof setTimeout> | undefined;
  private closed = false;

  constructor(private readonly socket: SocketLike) {}

  send(msg: ServerToClientMessage): void {
    if (this.closed) return;
    const text = encode(msg);
    if (text === undefined) return;
    if (this.waiting.length > 0) {
      this.wait(msg);
    } else if (!this.trySend(text)) {
      this.waiting.push(msg);
      this.retryLater();
    }
  }

  /** The page does not watch this query any more. */
  forget(subKey: string): void {
    this.waiting = this.waiting.map((msg) =>
      msg.type === "batch"
        ? { ...msg, patches: msg.patches.filter((p) => p.subKey !== subKey) }
        : msg,
    );
  }

  close(): void {
    this.closed = true;
    this.waiting = [];
    clearTimeout(this.timer);
  }

  private wait(msg: ServerToClientMessage): void {
    const full = this.waiting.length >= MAX_WAITING;
    if (msg.type === "batch") {
      // Errors and new forks do not change what the page shows, so a batch may pass them.
      let at = this.waiting.length - 1;
      while (this.waiting[at]?.type === "error" || this.waiting[at]?.type === "forked") at -= 1;
      const last = this.waiting[at];
      if (last?.type === "batch" && (full || sameView(last, msg))) {
        this.waiting[at] = mergeBatches(last, msg);
        return;
      }
    } else if (full) {
      return;
    }
    this.waiting.push(msg);
  }

  /** False only if the socket surely dropped the message. */
  private trySend(text: string): boolean {
    const before = this.socket.getBufferedAmount?.() ?? 0;
    try {
      if (this.socket.send(text) !== 0) return true;
    } catch {
      return true; // socket closed
    }
    // Other libraries return 0 for a message they took, but Bun only drops one if others wait.
    return before === 0 || this.socket.getBufferedAmount!() > before;
  }

  private retryLater(): void {
    this.timer = setTimeout(() => this.retry(), RETRY_MS);
    this.timer.unref?.();
  }

  private retry(): void {
    if (this.socket.getBufferedAmount!() === 0) {
      while (this.waiting.length > 0) {
        const text = encode(this.waiting[0]!);
        if (text !== undefined && !this.trySend(text)) break;
        this.waiting.shift();
      }
    }
    if (this.waiting.length > 0) this.retryLater();
  }
}

/** Nothing if a result cannot be JSON, such as a BigInt. It must not end up in a merged batch. */
function encode(msg: ServerToClientMessage): string | undefined {
  try {
    return encodeMessage(msg);
  } catch {
    return undefined;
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
