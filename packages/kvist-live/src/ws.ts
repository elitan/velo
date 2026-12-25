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
import type { KvistLiveEngine, LiveSubscriber } from "./engine";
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
  /** Allow client to scrub `as_of_commit`, switch branches, and fork branches (default: true). */
  allowDevTools?: boolean;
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

  constructor(
    engine: KvistLiveEngine<TTx, TAuth>,
    socket: SocketLike,
    opts: KvistLiveSessionOptions<TAuth>,
  ) {
    this.id = `sess_${randomBytes(6).toString("hex")}`;
    this.engine = engine;
    this.socket = socket;
    this.auth = opts.auth;
    this.branch = opts.branch ?? "main";
    this.allowDevTools = opts.allowDevTools ?? true;
    this.subscriber = {
      id: this.id,
      sendBatch: (batch) => this.send(batch),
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

  async handleRawMessage(raw: string | Uint8Array): Promise<void> {
    if (this.closed) return;
    const text = typeof raw === "string" ? raw : Buffer.from(raw).toString("utf8");
    let msg: ClientToServerMessage;
    try {
      msg = JSON.parse(text) as ClientToServerMessage;
    } catch {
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
          this.pinnedCommit = msg.commitId;
          await this.rebindAllSubscriptions();
          await this.pushDevState();
          break;
        }

        case "set_branch": {
          if (!this.allowDevTools) {
            this.send({ type: "error", message: "DevTools branch switching is disabled" });
            return;
          }
          this.branch = msg.branch;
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
          const cid = await this.engine.forkBranchAtCommit(msg.newBranch, msg.commitId);
          this.send({
            type: "forked",
            requestId: msg.requestId,
            branch: msg.newBranch,
            commitId: cid,
          });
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

  /** Re-evaluates all active hooks on this tab at the new `(branch, pinnedCommit)` in ONE atomic batch! */
  private async rebindAllSubscriptions(): Promise<void> {
    const entries = [...this.subs.values()];
    if (entries.length === 0) return;

    const targetCommit =
      this.pinnedCommit ?? (await this.engine.currentCommit(this.branch));

    const patches: LiveQueryPatch[] = [];
    for (const entry of entries) {
      await entry.unsubscribe();
      const { patch, unsubscribe } = await this.engine.subscribe({
        subscriber: this.subscriber,
        subKey: entry.subKey,
        queryName: entry.queryName,
        input: entry.input,
        auth: this.auth,
        branch: this.branch,
        pinnedCommit: this.pinnedCommit,
      });
      entry.unsubscribe = unsubscribe;
      patches.push(patch);
    }

    this.send({
      type: "batch",
      branch: this.branch,
      commitId: targetCommit,
      timestampMs: Date.now(),
      pinnedCommit: this.pinnedCommit,
      patches,
    });
  }

  private async pushDevState(limit = 50): Promise<void> {
    const [headCommit, commits, branches] = await Promise.all([
      this.engine.currentCommit(this.branch),
      this.engine.listCommits(this.branch, limit),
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

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    const all = [...this.subs.values()];
    this.subs.clear();
    await Promise.all(all.map((s) => s.unsubscribe()));
  }
}
