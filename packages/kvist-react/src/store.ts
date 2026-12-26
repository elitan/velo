/**
 * KvistLiveClient — Multiplexed WebSocket + atomic CommitId store + commit-aware optimistic updates.
 *
 * Key guarantees:
 * 1. One WebSocket per tab carries every `useLiveQuery` subscription.
 * 2. All patches in a `{ type: "batch", commitId, patches }` frame apply to the store BEFORE
 *    notifying listeners, so React renders all hooks on the page at the exact same `CommitId`
 *    (zero UI tearing!).
 * 3. Optimistic mutations layer on top of server state and automatically expire as soon as
 *    `serverCommitId >= mutationCommitId` (or rollback cleanly on mutation failure).
 */

import type {
  ClientToServerMessage,
  KvistBranchInfo,
  KvistCommitInfo,
  LiveCommitBatchMessage,
  LiveDevStateMessage,
  ServerToClientMessage,
} from "@kvist/live";

export interface QuerySnapshot<T = unknown> {
  status: "loading" | "ok" | "error";
  data: T | undefined;
  error: { message: string; code?: string } | undefined;
  commitId: number | null;
  branch: string;
  pinnedCommit: number | null;
  fullTableScans: string[];
  isOptimistic: boolean;
}

export interface DevToolsSnapshot {
  connectionState: "connecting" | "open" | "closed";
  branch: string;
  pinnedCommit: number | null;
  headCommit: number;
  serverCommitId: number;
  commits: KvistCommitInfo[];
  branches: KvistBranchInfo[];
}

export interface OptimisticStoreHandle {
  update<T>(queryName: string, input: unknown, updater: (prev: T) => T): void;
}

interface OptimisticOverlay {
  id: string;
  /** Cleared automatically once `serverCommitId >= resolvedCommitId`. */
  resolvedCommitId: number | null;
  patches: Map<string, (prev: unknown) => unknown>;
}

interface ActiveSubEntry {
  subKey: string;
  queryName: string;
  input: unknown;
  refCount: number;
  serverStatus: "loading" | "ok" | "error";
  serverData: unknown;
  serverError?: { message: string; code?: string };
  commitId: number | null;
  fullTableScans: string[];
  cachedSnapshot?: QuerySnapshot<unknown>;
}

type ViewRequest = Extract<ClientToServerMessage, { type: "set_branch" | "set_time_travel" }>;

export interface WebSocketConstructorLike {
  new (url: string): {
    readonly readyState: number;
    send(data: string): void;
    close(): void;
    onopen: ((ev: unknown) => void) | null;
    onmessage: ((ev: { data: unknown }) => void) | null;
    onclose: ((ev: unknown) => void) | null;
    onerror: ((ev: unknown) => void) | null;
  };
}

function stableKey(value: unknown): string {
  if (typeof value === "bigint") return JSON.stringify(value.toString());
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (value instanceof Date) return JSON.stringify(value.toISOString());
  if (Array.isArray(value)) return `[${value.map(stableKey).join(",")}]`;
  const obj = value as Record<string, unknown>;
  const keys = Object.keys(obj).sort();
  return `{${keys.map((k) => `${JSON.stringify(k)}:${stableKey(obj[k])}`).join(",")}}`;
}

export function makeSubKey(queryName: string, input: unknown): string {
  return `${queryName}:${stableKey(input === undefined ? null : input)}`;
}

const EMPTY_SCANS: string[] = [];
const INITIAL_LOADING_SNAPSHOT: QuerySnapshot<unknown> = Object.freeze({
  status: "loading",
  data: undefined,
  error: undefined,
  commitId: null,
  branch: "main",
  pinnedCommit: null,
  fullTableScans: EMPTY_SCANS,
  isOptimistic: false,
});

export class KvistLiveClient {
  private readonly url: string;
  private readonly WS: WebSocketConstructorLike;
  private ws: InstanceType<WebSocketConstructorLike> | null = null;
  private closed = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private nextOptId = 1;
  private nextReqId = 1;

  private readonly subs = new Map<string, ActiveSubEntry>();
  private readonly subListeners = new Map<string, Set<() => void>>();
  private readonly devListeners = new Set<() => void>();
  private readonly overlays: OptimisticOverlay[] = [];
  private readonly pendingForks = new Map<
    string,
    { resolve: (res: { branch: string; commitId: number }) => void; reject: (err: Error) => void }
  >();

  private connectionState: "connecting" | "open" | "closed" = "connecting";
  private branch = "main";
  private pinnedCommit: number | null = null;
  /** What the server has not answered yet: at most a branch switch and a time travel after it. */
  private viewRequests: ViewRequest[] = [];
  private headCommit = 0;
  private serverCommitId = 0;
  private commits: KvistCommitInfo[] = [];
  private branches: KvistBranchInfo[] = [];
  private cachedDevSnapshot: DevToolsSnapshot | null = null;

  constructor(opts: { url: string; WebSocketImpl?: WebSocketConstructorLike; autoConnect?: boolean }) {
    this.url = opts.url;
    this.WS = opts.WebSocketImpl ?? (globalThis.WebSocket as unknown as WebSocketConstructorLike);
    if (opts.autoConnect !== false) {
      this.connect();
    }
  }

  /** Idempotent open/reopen — ensures React 18/19 `<StrictMode>` double-mount cleanly reconnects! */
  open(): void {
    if (!this.closed && this.ws) return;
    this.closed = false;
    this.connect();
  }

  private rejectPendingForks(reason: string): void {
    if (this.pendingForks.size === 0) return;
    const err = new Error(reason);
    for (const p of this.pendingForks.values()) {
      p.reject(err);
    }
    this.pendingForks.clear();
  }

  private connect(): void {
    if (this.closed) return;
    // `open()` can come before the timer. A second socket would never be closed.
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    this.connectionState = "connecting";
    this.notifyDev();

    const ws = new this.WS(this.url);
    this.ws = ws;

    ws.onopen = () => {
      // `close()` and `open()` can replace a socket before it reports anything.
      if (this.ws !== ws) {
        ws.close();
        return;
      }
      this.connectionState = "open";
      // The branch may have been reset to an older commit while we were away, so accept whatever
      // the server sends first.
      this.serverCommitId = 0;
      this.headCommit = 0;
      this.dropConfirmedOverlays(Number.POSITIVE_INFINITY);
      for (const entry of this.subs.values()) entry.commitId = null;
      // Restore non-default branch & time-travel pin BEFORE re-subscribing!
      if (this.branch !== "main") {
        this.sendRaw({ type: "set_branch", branch: this.branch });
      }
      const requests = this.viewRequests;
      if (this.pinnedCommit !== null) this.setTimeTravel(this.pinnedCommit);
      if (requests.length > 0) this.viewRequests = requests;
      for (const request of requests) this.sendRaw(request);
      // Re-subscribe all active queries on reconnect
      for (const entry of this.subs.values()) {
        this.sendRaw({
          type: "subscribe",
          subKey: entry.subKey,
          queryName: entry.queryName,
          input: entry.input,
        });
      }
      this.notifyDev();
    };

    ws.onmessage = (ev) => {
      if (this.ws !== ws) return;
      const raw = typeof ev.data === "string" ? ev.data : String(ev.data);
      try {
        const msg = JSON.parse(raw) as ServerToClientMessage;
        this.handleMessage(msg);
      } catch {
        // ignore malformed message
      }
    };

    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.rejectPendingForks("WebSocket connection closed");
      if (this.closed) return;
      this.connectionState = "closed";
      this.ws = null;
      this.notifyDev();
      this.scheduleReconnect();
    };

    ws.onerror = () => {
      // onclose triggers reconnect
    };
  }

  /** Keeps the request until it is answered, so that a lost connection does not lose it. */
  private requestView(request: ViewRequest): void {
    const withId = { ...request, requestId: `view_${this.nextReqId++}` };
    // A new branch starts live, and only the last commit on it matters.
    const before = this.viewRequests.filter((r) => r.type === "set_branch");
    this.viewRequests = request.type === "set_branch" ? [withId] : [...before, withId];
    this.sendRaw(withId);
  }

  /** The server answers in order, so everything before `requestId` is done too. */
  private viewAnswered(requestId: string): void {
    const at = this.viewRequests.findIndex((r) => r.requestId === requestId);
    if (at !== -1) this.viewRequests.splice(0, at + 1);
  }

  private scheduleReconnect(): void {
    if (this.closed || this.reconnectTimer) return;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      if (!this.closed) this.connect();
    }, 300);
  }

  private sendRaw(msg: ClientToServerMessage): void {
    if (this.ws && this.ws.readyState === 1) {
      this.ws.send(JSON.stringify(msg));
    }
  }

  private handleMessage(msg: ServerToClientMessage): void {
    switch (msg.type) {
      case "batch":
        this.applyBatch(msg);
        break;
      case "dev_state":
        this.applyDevState(msg);
        break;
      case "forked": {
        if (msg.requestId) {
          const p = this.pendingForks.get(msg.requestId);
          if (p) {
            this.pendingForks.delete(msg.requestId);
            p.resolve({ branch: msg.branch, commitId: msg.commitId });
          }
        }
        break;
      }
      case "error": {
        if (msg.requestId) {
          const p = this.pendingForks.get(msg.requestId);
          if (p) {
            this.pendingForks.delete(msg.requestId);
            p.reject(new Error(msg.message));
          }
          this.viewAnswered(msg.requestId);
        }
        break;
      }
    }
  }

  /**
   * Apply EVERY patch in the commit batch atomically BEFORE firing listener notifications
   * so React renders all hooks on the page at the exact same `commitId`!
   */
  private applyBatch(batch: LiveCommitBatchMessage): void {
    const branchChanged = batch.branch !== this.branch;
    const modeChanged = (batch.pinnedCommit !== null) !== (this.pinnedCommit !== null);
    const isLiveBatch = batch.pinnedCommit === null;

    if (branchChanged) this.enterBranch(batch.branch);

    this.pinnedCommit = batch.pinnedCommit;
    if (isLiveBatch) {
      this.serverCommitId = batch.rewound
        ? batch.commitId
        : Math.max(this.serverCommitId, batch.commitId);
      this.headCommit = batch.rewound ? batch.commitId : Math.max(this.headCommit, batch.commitId);
    }

    const touchedKeys = new Set<string>();
    for (const p of batch.patches) {
      const entry = this.subs.get(p.subKey);
      if (!entry) continue;
      const commitId = p.commitId ?? batch.commitId;
      // Monotonic guard for live batches on the same branch: never apply an older commit over a newer one!
      if (
        isLiveBatch &&
        !branchChanged &&
        !modeChanged &&
        !batch.rewound &&
        entry.commitId !== null &&
        commitId < entry.commitId
      ) {
        continue;
      }
      entry.serverStatus = p.status;
      entry.serverData = p.data;
      entry.serverError = p.error;
      entry.commitId = commitId;
      entry.fullTableScans = p.fullTableScans ?? [];
      entry.cachedSnapshot = undefined;
      touchedKeys.add(p.subKey);
    }

    // Expire live optimistic overlays ONLY on live batches whose commitId reached the mutation commit!
    if (isLiveBatch) {
      const upTo = batch.rewound ? Number.POSITIVE_INFINITY : batch.commitId;
      for (const key of this.dropConfirmedOverlays(upTo)) touchedKeys.add(key);
    }

    // Notify all affected hooks together
    for (const key of touchedKeys) {
      this.notifySub(key);
    }
    this.notifyDev();
  }

  /** Forget the commit ids and optimistic updates of the previous branch. */
  private enterBranch(branch: string): void {
    this.branch = branch;
    this.serverCommitId = 0;
    this.headCommit = 0;
    this.overlays.length = 0;
    for (const entry of this.subs.values()) {
      entry.commitId = null;
      entry.cachedSnapshot = undefined;
    }
  }

  /** Remove optimistic updates whose commit is at or below `upTo`; returns the affected queries. */
  private dropConfirmedOverlays(upTo: number): Set<string> {
    const touched = new Set<string>();
    for (let i = this.overlays.length - 1; i >= 0; i--) {
      const ov = this.overlays[i]!;
      if (ov.resolvedCommitId === null || ov.resolvedCommitId > upTo) continue;
      for (const key of ov.patches.keys()) {
        const entry = this.subs.get(key);
        if (entry) entry.cachedSnapshot = undefined;
        touched.add(key);
      }
      this.overlays.splice(i, 1);
    }
    return touched;
  }

  private applyDevState(msg: LiveDevStateMessage): void {
    if (msg.requestId) this.viewAnswered(msg.requestId);
    const branchChanged = msg.branch !== this.branch;
    if (branchChanged) this.enterBranch(msg.branch);
    this.pinnedCommit = msg.pinnedCommit;
    this.headCommit = msg.headCommit;
    this.commits = msg.commits;
    this.branches = msg.branches;
    if (branchChanged) for (const key of this.subs.keys()) this.notifySub(key);
    this.notifyDev();
  }

  // ---- Subscription API (backs React's `useSyncExternalStore`) ----

  subscribeQuery(queryName: string, input: unknown, listener: () => void): () => void {
    const subKey = makeSubKey(queryName, input);
    let entry = this.subs.get(subKey);
    if (!entry) {
      entry = {
        subKey,
        queryName,
        input,
        refCount: 0,
        serverStatus: "loading",
        serverData: undefined,
        commitId: null,
        fullTableScans: [],
      };
      this.subs.set(subKey, entry);
      this.sendRaw({ type: "subscribe", subKey, queryName, input });
    }
    entry.refCount += 1;

    let set = this.subListeners.get(subKey);
    if (!set) {
      set = new Set();
      this.subListeners.set(subKey, set);
    }
    set.add(listener);

    return () => {
      set?.delete(listener);
      const cur = this.subs.get(subKey);
      if (!cur) return;
      cur.refCount -= 1;
      if (cur.refCount <= 0) {
        this.subs.delete(subKey);
        this.subListeners.delete(subKey);
        this.sendRaw({ type: "unsubscribe", subKey });
      }
    };
  }

  getQuerySnapshot<T>(queryName: string, input: unknown): QuerySnapshot<T> {
    const subKey = makeSubKey(queryName, input);
    const entry = this.subs.get(subKey);
    if (!entry) {
      return INITIAL_LOADING_SNAPSHOT as QuerySnapshot<T>;
    }
    if (entry.cachedSnapshot) {
      return entry.cachedSnapshot as QuerySnapshot<T>;
    }

    let data = entry.serverData;
    let isOptimistic = false;
    if (entry.serverStatus === "ok") {
      for (const ov of this.overlays) {
        const updater = ov.patches.get(subKey);
        if (updater) {
          data = updater(data);
          isOptimistic = true;
        }
      }
    }

    const snap: QuerySnapshot<T> = {
      status: entry.serverStatus,
      data: data as T | undefined,
      error: entry.serverError,
      commitId: entry.commitId,
      branch: this.branch,
      pinnedCommit: this.pinnedCommit,
      fullTableScans: entry.fullTableScans,
      isOptimistic,
    };
    entry.cachedSnapshot = snap as QuerySnapshot<unknown>;
    return snap;
  }

  // ---- Commit-Aware Optimistic Mutations ----

  /**
   * Apply a local optimistic overlay immediately, returning `{ resolveAtCommit(commitId), rollback() }`.
   * The overlay stays active until the server pushes `commitId >= mutationCommitId` (or rolled back).
   */
  beginOptimistic(apply: (store: OptimisticStoreHandle) => void): {
    resolveAtCommit: (commitId: number) => void;
    rollback: () => void;
  } {
    const patches = new Map<string, (prev: unknown) => unknown>();
    apply({
      update<T>(queryName: string, input: unknown, updater: (prev: T) => T) {
        patches.set(makeSubKey(queryName, input), updater as (prev: unknown) => unknown);
      },
    });

    const overlay: OptimisticOverlay = {
      id: `opt_${this.nextOptId++}`,
      resolvedCommitId: null,
      patches,
    };
    this.overlays.push(overlay);
    this.invalidateOverlayKeys(overlay);

    return {
      resolveAtCommit: (commitId: number) => {
        if (this.serverCommitId >= commitId) {
          this.removeOverlay(overlay);
        } else {
          overlay.resolvedCommitId = commitId;
        }
      },
      rollback: () => {
        this.removeOverlay(overlay);
      },
    };
  }

  private removeOverlay(overlay: OptimisticOverlay): void {
    const idx = this.overlays.indexOf(overlay);
    if (idx !== -1) {
      this.overlays.splice(idx, 1);
      this.invalidateOverlayKeys(overlay);
    }
  }

  private invalidateOverlayKeys(overlay: OptimisticOverlay): void {
    for (const key of overlay.patches.keys()) {
      const entry = this.subs.get(key);
      if (entry) {
        entry.cachedSnapshot = undefined;
        this.notifySub(key);
      }
    }
  }

  // ---- DevTools: Live Time-Travel & CoW Branch Preview ----

  subscribeDevState(listener: () => void): () => void {
    this.devListeners.add(listener);
    return () => {
      this.devListeners.delete(listener);
    };
  }

  getDevState(): DevToolsSnapshot {
    if (!this.cachedDevSnapshot) {
      this.cachedDevSnapshot = {
        connectionState: this.connectionState,
        branch: this.branch,
        pinnedCommit: this.pinnedCommit,
        headCommit: this.headCommit,
        serverCommitId: this.serverCommitId,
        commits: this.commits,
        branches: this.branches,
      };
    }
    return this.cachedDevSnapshot;
  }

  refreshDevState(limit = 50): void {
    this.sendRaw({ type: "get_dev_state", limit });
  }

  /** Scrub all live queries on this tab to `commitId` (or `null` to return to live head). */
  setTimeTravel(commitId: number | null): void {
    this.requestView({ type: "set_time_travel", commitId });
  }

  /** Switch all live queries on this tab to another KvistDB CoW branch! */
  setBranch(branch: string): void {
    this.requestView({ type: "set_branch", branch });
  }

  /** Fork a brand-new CoW branch at `commitId` (e.g. from the time-travel scrubber). */
  forkBranch(newBranch: string, commitId: number): Promise<{ branch: string; commitId: number }> {
    const requestId = `fork_${this.nextReqId++}`;
    return new Promise((resolve, reject) => {
      this.pendingForks.set(requestId, { resolve, reject });
      this.sendRaw({ type: "fork_branch", requestId, newBranch, commitId });
    });
  }

  close(): void {
    this.closed = true;
    this.rejectPendingForks("KvistLiveClient closed");
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.ws?.close();
    this.ws = null;
  }

  private notifySub(subKey: string): void {
    const listeners = this.subListeners.get(subKey);
    if (!listeners) return;
    for (const fn of listeners) fn();
  }

  private notifyDev(): void {
    this.cachedDevSnapshot = null;
    for (const fn of this.devListeners) fn();
  }
}
