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
import type {
  ClientToServerMessage,
  LiveQueryPatch,
  ServerToClientMessage,
} from "./types";

export interface SocketLike {
  send(data: string): void;
  close?(): void;
}

interface ActiveClientSub {
  subKey: string;
  queryName: string;
  input: unknown;
  unsubscribe: () => Promise<void>;
}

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
  private readonly socket: SocketLike;
  private readonly auth: TAuth;
  private readonly allowDevTools: boolean;
  private branch: string;
  private pinnedCommit: number | null = null;
  private readonly subs = new Map<string, ActiveClientSub>();
  private readonly subscriber: LiveSubscriber;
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
    this.socket = socket;
    this.auth = opts.auth;
    this.branch = sanitizeIdent(opts.branch ?? engine.defaultBranch, "branch");
    this.allowDevTools = opts.allowDevTools ?? false;
    this.subscriber = {
      id: this.id,
      sendBatch: (batch) => this.send(batch),
      isClosed: () => this.closed,
    };
  }

  private send(msg: ServerToClientMessage): void {
    if (this.closed) return;
    try {
      this.socket.send(JSON.stringify(msg));
    } catch {
      // socket closed
    }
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
            subscriber: this.subscriber,
            subKey: msg.subKey,
            queryName: msg.queryName,
            input: msg.input,
            auth: this.auth,
            branch: this.branch,
            pinnedCommit: this.pinnedCommit,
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
          this.send({
            type: "batch",
            branch: this.branch,
            commitId,
            timestampMs: Date.now(),
            pinnedCommit: this.pinnedCommit,
            patches: [patch],
          });
          break;
        }

        case "unsubscribe": {
          const existing = this.subs.get(msg.subKey);
          if (existing) {
            this.subs.delete(msg.subKey);
            await existing.unsubscribe();
          }
          break;
        }

        case "set_time_travel": {
          if (!this.allowDevTools) {
            this.send({ type: "error", message: "DevTools time-travel is disabled" });
            return;
          }
          const validatedCommit = sanitizeCommitId(msg.commitId);
          if (validatedCommit !== null) {
            await this.engine.assertCommit(this.branch, validatedCommit);
          }
          this.pinnedCommit = validatedCommit;
          await this.rebindAllSubscriptions();
          await this.pushDevState();
          break;
        }

        case "set_branch": {
          if (!this.allowDevTools) {
            this.send({ type: "error", message: "DevTools branch switching is disabled" });
            return;
          }
          const validatedBranch = sanitizeIdent(msg.branch, "branch");
          // Verify branch exists BEFORE mutating session branch state!
          await this.engine.openBranch(validatedBranch);
          this.branch = validatedBranch;
          this.pinnedCommit = null; // snap to head of the new branch
          await this.rebindAllSubscriptions();
          await this.pushDevState();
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
            this.branch,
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

  /** Re-evaluates all active hooks on this tab at the EXACT same `(branch, targetCommit)` in ONE atomic batch! */
  private async rebindAllSubscriptions(): Promise<void> {
    const entries = [...this.subs.values()];
    if (entries.length === 0) return;

    const targetCommit =
      this.pinnedCommit ?? (await this.engine.currentCommit(this.branch));

    const patches = new Array<LiveQueryPatch>(entries.length);
    let failure: { err: unknown } | undefined;
    await Promise.all(
      entries.map((entry, i) =>
        this.withLoadSlot(async () => {
          if (this.closed || failure) return;
          try {
            await entry.unsubscribe();
            const { patch, unsubscribe } = await this.engine.subscribe({
              subscriber: this.subscriber,
              subKey: entry.subKey,
              queryName: entry.queryName,
              input: entry.input,
              auth: this.auth,
              branch: this.branch,
              pinnedCommit: this.pinnedCommit,
              snapshotCommit: targetCommit,
            });
            entry.unsubscribe = unsubscribe;
            patches[i] = patch;
          } catch (err) {
            failure ??= { err };
          }
        }),
      ),
    );
    if (failure) throw failure.err;

    if (!this.closed) {
      this.send({
        type: "batch",
        branch: this.branch,
        commitId: targetCommit,
        timestampMs: Date.now(),
        pinnedCommit: this.pinnedCommit,
        patches,
      });
    }
  }

  private async pushDevState(limit = 50): Promise<void> {
    const [headCommit, commits, branches] = await Promise.all([
      this.engine.currentCommit(this.branch),
      this.engine.hasBranches ? this.engine.listCommits(this.branch, limit) : [],
      this.engine.listBranches(),
    ]);
    this.send({
      type: "dev_state",
      branch: this.branch,
      pinnedCommit: this.pinnedCommit,
      headCommit,
      commits,
      branches,
    });
  }

  close(): Promise<void> {
    this.closed = true;
    return this.runAlone(async () => {
      const all = [...this.subs.values()];
      this.subs.clear();
      await Promise.all(all.map((s) => s.unsubscribe()));
    });
  }
}
