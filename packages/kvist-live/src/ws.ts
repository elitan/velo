/**
 * Multiplexed WebSocket session handler for `@kvist/live`.
 *
 * One WebSocket per browser tab carries:
 * - All active `useLiveQuery` subscriptions
 * - Atomic `{ type: "batch", commitId, patches }` commit frames (zero UI tearing)
 * - Live Time-Travel scrubbing (`set_time_travel`)
 * - Live CoW Branch switching (`set_branch`)
 * - DevTools Commit DAG & 1-click `fork_branch`
 */

import { randomBytes } from "node:crypto";
import {
  sanitizeCommitId,
  sanitizeIdent,
  type KvistLiveEngine,
  type LiveSubscriber,
} from "./engine";
import { mergeBatches, Outbox, type SocketLike } from "./outbox";
import type {
  ClientToServerMessage,
  LiveCommitBatchMessage,
  LiveQueryPatch,
  ServerToClientMessage,
} from "./types";

interface ActiveClientSub {
  subKey: string;
  queryName: string;
  input: unknown;
  unsubscribe: () => Promise<void>;
}

/**
 * What the page looks at. Every switch makes a new one with its own `subscriber`. That shows which
 * updates are for an earlier view: the engine can still send one after the switch.
 */
interface View {
  branch: string;
  pinnedCommit: number | null;
  subscriber: LiveSubscriber;
  /** Newest live commit sent to the page. */
  sentCommit: number;
  /** Updates that came while the queries of this view still load. */
  heldUpdate?: LiveCommitBatchMessage;
}

export type { SocketLike };

export interface KvistLiveSessionOptions<TAuth> {
  auth: TAuth;
  branch?: string;
  /** Allow client to scrub `as_of_commit`, switch branches, and fork branches (default: false — opt-in for dev/authorized users!). */
  allowDevTools?: boolean;
}

function parseMessage(raw: string | Uint8Array): ClientToServerMessage | null {
  const text = typeof raw === "string" ? raw : Buffer.from(raw).toString("utf8");
  try {
    const msg: unknown = JSON.parse(text);
    const isObject = msg !== null && typeof msg === "object" && !Array.isArray(msg);
    return isObject ? (msg as ClientToServerMessage) : null;
  } catch {
    return null;
  }
}

export class KvistLiveSession<TTx, TAuth = unknown> {
  public readonly id: string;
  private readonly engine: KvistLiveEngine<TTx, TAuth>;
  private readonly outbox: Outbox;
  private readonly auth: TAuth;
  private readonly allowDevTools: boolean;
  private view: View;
  /** The view that replaces `view` as soon as all its queries have loaded. */
  private nextView: View | undefined;
  private nextViewId = 1;
  private readonly subs = new Map<string, ActiveClientSub>();
  private closed = false;
  private runningLoads = 0;
  private readonly waitingLoads: Array<() => Promise<void>> = [];
  /** The newest message that waits for all before it, and that all after it wait for. */
  private barrier: Promise<void> = Promise.resolve();
  /** The newest message per `subKey` since `barrier`. */
  private readonly lanes = new Map<string, Promise<void>>();

  constructor(
    engine: KvistLiveEngine<TTx, TAuth>,
    socket: SocketLike,
    opts: KvistLiveSessionOptions<TAuth>,
  ) {
    this.id = `sess_${randomBytes(6).toString("hex")}`;
    this.engine = engine;
    this.outbox = new Outbox(socket);
    this.auth = opts.auth;
    this.allowDevTools = opts.allowDevTools ?? false;
    this.view = this.newView(sanitizeIdent(opts.branch ?? engine.defaultBranch, "branch"), null);
  }

  private newView(branch: string, pinnedCommit: number | null): View {
    const view: View = {
      branch,
      pinnedCommit,
      subscriber: {
        id: `${this.id}:${this.nextViewId++}`,
        sendBatch: (batch) => this.sendUpdate(view, batch),
        isClosed: () => this.closed,
      },
      sentCommit: 0,
    };
    return view;
  }

  /** A commit changed results of `view`. */
  private sendUpdate(view: View, batch: LiveCommitBatchMessage): void {
    if (view === this.nextView) {
      // The page would show this query in the new view, and the others still in the old one.
      view.heldUpdate = view.heldUpdate ? mergeBatches(view.heldUpdate, batch) : batch;
    } else if (view === this.view) {
      this.sendBatch(batch);
    }
    // Otherwise the page left this view, and an update would bring it back.
  }

  private sendResults(commitId: number, patches: LiveQueryPatch[], rewound?: true): void {
    this.sendBatch({
      type: "batch",
      branch: this.view.branch,
      commitId,
      timestampMs: Date.now(),
      pinnedCommit: this.view.pinnedCommit,
      rewound,
      patches,
    });
  }

  private sendBatch(batch: LiveCommitBatchMessage): void {
    const { view } = this;
    view.sentCommit = batch.rewound ? batch.commitId : Math.max(view.sentCommit, batch.commitId);
    this.send(batch);
  }

  private send(msg: ServerToClientMessage): void {
    this.outbox.send(msg);
  }

  /**
   * Live queries load in parallel, but messages for the same `subKey` run in the order they came.
   * Everything else (branch switch, time travel, DevTools) runs alone.
   */
  handleRawMessage(raw: string | Uint8Array): Promise<void> {
    const msg = parseMessage(raw);
    if (msg?.type !== "subscribe" && msg?.type !== "unsubscribe") {
      return this.runAlone(() => this.processMessage(msg));
    }
    const { subKey } = msg;
    const job = () => this.processMessage(msg);
    const lane = (this.lanes.get(subKey) ?? this.barrier)
      .then(() => (msg.type === "subscribe" ? this.withLoadSlot(job) : job()))
      .catch(() => {})
      .then(() => {
        if (this.lanes.get(subKey) === lane) this.lanes.delete(subKey);
      });
    this.lanes.set(subKey, lane);
    return lane;
  }

  private runAlone(job: () => Promise<void>): Promise<void> {
    const before = [this.barrier, ...this.lanes.values()];
    this.lanes.clear();
    this.barrier = Promise.all(before)
      .then(job)
      .catch(() => {});
    return this.barrier;
  }

  /** The engine sets the pace. This only keeps a closed page from leaving much work behind. */
  private withLoadSlot(job: () => Promise<void>): Promise<void> {
    return new Promise((resolve) => {
      this.waitingLoads.push(() => job().then(resolve, () => resolve()));
      this.startLoads();
    });
  }

  private startLoads(): void {
    while (this.waitingLoads.length > 0 && this.runningLoads < this.engine.parallelLoads) {
      this.runningLoads += 1;
      void this.waitingLoads.shift()!().finally(() => {
        this.runningLoads -= 1;
        this.startLoads();
      });
    }
  }

  private async processMessage(msg: ClientToServerMessage | null): Promise<void> {
    if (this.closed) return;
    if (!msg) {
      this.send({ type: "error", message: "Invalid JSON message" });
      return;
    }

    try {
      switch (msg.type) {
        case "subscribe": {
          // Replace existing sub with same subKey if any
          const existing = this.subs.get(msg.subKey);
          if (existing) {
            await existing.unsubscribe();
            this.subs.delete(msg.subKey);
          }
          const { commitId, patch, unsubscribe } = await this.engine.subscribe({
            subscriber: this.view.subscriber,
            subKey: msg.subKey,
            queryName: msg.queryName,
            input: msg.input,
            auth: this.auth,
            branch: this.view.branch,
            pinnedCommit: this.view.pinnedCommit,
          });
          if (this.closed) {
            await unsubscribe();
            return;
          }
          this.subs.set(msg.subKey, {
            subKey: msg.subKey,
            queryName: msg.queryName,
            input: msg.input,
            unsubscribe,
          });
          this.sendResults(commitId, [patch]);
          break;
        }

        case "unsubscribe": {
          const existing = this.subs.get(msg.subKey);
          if (existing) {
            this.subs.delete(msg.subKey);
            await existing.unsubscribe();
            this.outbox.forget(msg.subKey);
          }
          break;
        }

        case "set_time_travel": {
          if (!this.allowDevTools) {
            this.send({
              type: "error",
              requestId: msg.requestId,
              message: "DevTools time-travel is disabled",
            });
            return;
          }
          const validatedCommit = sanitizeCommitId(msg.commitId);
          if (validatedCommit !== null) {
            await this.engine.assertCommit(this.view.branch, validatedCommit);
          }
          await this.switchView(this.view.branch, validatedCommit);
          await this.pushDevState(undefined, msg.requestId);
          break;
        }

        case "set_branch": {
          if (!this.allowDevTools) {
            this.send({
              type: "error",
              requestId: msg.requestId,
              message: "DevTools branch switching is disabled",
            });
            return;
          }
          const validatedBranch = sanitizeIdent(msg.branch, "branch");
          // Verify branch exists BEFORE mutating session branch state!
          await this.engine.openBranch(validatedBranch);
          await this.switchView(validatedBranch, null); // snap to head of the new branch
          await this.pushDevState(undefined, msg.requestId);
          break;
        }

        case "get_dev_state": {
          if (!this.allowDevTools) {
            this.send({ type: "error", message: "DevTools is disabled" });
            return;
          }
          await this.pushDevState(msg.limit);
          break;
        }

        case "fork_branch": {
          if (!this.allowDevTools) {
            this.send({
              type: "error",
              requestId: msg.requestId,
              message: "DevTools fork is disabled",
            });
            return;
          }
          const validatedBranch = sanitizeIdent(msg.newBranch, "branch");
          const validatedCommit = sanitizeCommitId(msg.commitId);
          if (validatedCommit === null) {
            throw new Error("fork_branch requires a positive integer commitId");
          }
          const forked = await this.engine.forkBranchAtCommit(
            validatedBranch,
            validatedCommit,
            this.view.branch,
          );
          this.send({ type: "forked", requestId: msg.requestId, ...forked });
          await this.pushDevState();
          break;
        }
      }
    } catch (err) {
      this.send({
        type: "error",
        requestId: "requestId" in msg ? msg.requestId : undefined,
        message: err instanceof Error ? err.message : String(err),
      });
    }
  }

  /**
   * Loads all queries of the page at the same `(branch, commit)` and sends them in one batch.
   * The page keeps its old view, with updates, until then. It also keeps it if a query cannot load.
   */
  private async switchView(branch: string, pinnedCommit: number | null): Promise<void> {
    const old = this.view;
    const next = this.newView(branch, pinnedCommit);
    this.nextView = next;
    const entries = [...this.subs.values()];
    const loaded = new Array<{ patch: LiveQueryPatch; unsubscribe: () => Promise<void> }>();
    let commitId = pinnedCommit ?? 0;
    let failure: { err: unknown } | undefined;
    // The branch was reset if its head is older than what the page has. A commit that is sent from
    // now on says nothing about that.
    const { sentCommit } = old;
    try {
      if (pinnedCommit === null && entries.length > 0) {
        commitId = await this.engine.currentCommit(branch);
      }
      await this.forEachSlot(entries, async (entry, i) => {
        if (this.closed || failure) return;
        try {
          loaded[i] = await this.engine.subscribe({
            subscriber: next.subscriber,
            subKey: entry.subKey,
            queryName: entry.queryName,
            input: entry.input,
            auth: this.auth,
            branch,
            pinnedCommit,
            snapshotCommit: commitId,
          });
        } catch (err) {
          failure ??= { err };
        }
      });
    } catch (err) {
      failure = { err };
    }
    this.nextView = undefined;

    if (failure || this.closed) {
      await this.forEachSlot(Object.values(loaded), (query) => query.unsubscribe());
      if (failure) throw failure.err;
      return;
    }

    this.view = next;
    const leave = entries.map((entry) => entry.unsubscribe);
    entries.forEach((entry, i) => (entry.unsubscribe = loaded[i]!.unsubscribe));
    if (entries.length > 0) {
      const sameHistory =
        old.branch === branch && old.pinnedCommit === null && pinnedCommit === null;
      const rewound = (sameHistory && commitId < sentCommit) || undefined;
      this.sendResults(commitId, loaded.map((query) => query.patch), rewound);
    }
    if (next.heldUpdate) this.sendBatch(next.heldUpdate);
    next.heldUpdate = undefined;
    await this.forEachSlot(leave, (unsubscribe) => unsubscribe());
  }

  private async forEachSlot<T>(
    items: T[],
    job: (item: T, i: number) => Promise<void>,
  ): Promise<void> {
    await Promise.all(items.map((item, i) => this.withLoadSlot(() => job(item, i))));
  }

  private async pushDevState(limit = 50, requestId?: string): Promise<void> {
    const { branch, pinnedCommit } = this.view;
    const [headCommit, commits, branches] = await Promise.all([
      this.engine.currentCommit(branch),
      this.engine.hasBranches ? this.engine.listCommits(branch, limit) : [],
      this.engine.listBranches(),
    ]);
    this.send({
      type: "dev_state",
      requestId,
      branch,
      pinnedCommit,
      headCommit,
      commits,
      branches,
    });
  }

  close(): Promise<void> {
    this.closed = true;
    this.outbox.close();
    return this.runAlone(async () => {
      const all = [...this.subs.values()];
      this.subs.clear();
      await Promise.all(all.map((s) => s.unsubscribe()));
    });
  }
}
