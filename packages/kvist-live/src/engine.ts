/**
 * KvistLiveEngine — Convex-grade whole-function reactivity over standard PostgreSQL wire.
 *
 * Responsibilities:
 * 1. Maintains ONE persistent `pg.Client` listening on `kvist_reactive` (+ auto-reconnect & resync).
 * 2. Deduplicates identical `(queryName, input, authKey, branch, pinnedCommit)` subscriptions across clients.
 * 3. Runs every live query inside a single pinned KvistDB transaction with:
 *      - `SET LOCAL kvist.branch = <branch>`
 *      - `SET LOCAL kvist.as_of_commit = <commitId>` (atomic snapshot + deterministic `NOW()`)
 *      - `SET LOCAL kvist.track_reads = on`
 *      - `SELECT kvist_register_read_set($1)` (unions ALL reads across auth, RBAC, and data queries!)
 * 4. Hashes serialized results for no-op suppression and fans out ONE atomic `{ commitId, patches }`
 *    frame per client connection (zero UI tearing).
 */

import { createHash, randomBytes } from "node:crypto";
import { Client } from "pg";
import type { TransactionRunner } from "./adapters";
import type {
  KvistBranchInfo,
  KvistCommitInfo,
  KvistReactiveNotification,
  LiveCommitBatchMessage,
  LiveQueryDefinition,
  LiveQueryPatch,
  MutateResult,
  ReadSetSummary,
} from "./types";

export interface KvistLiveOptions<TTx, TAuth = unknown> {
  runner: TransactionRunner<TTx>;
  connectionString: string;
  defaultBranch?: string;
  /** Warn in console when a live query performs an unindexed full-table scan. */
  warnOnFullTableScan?: boolean;
  onFullTableScan?: (info: { queryName: string; tables: string[]; input: unknown }) => void;
  onError?: (err: Error) => void;
  /** Optional default auth extractor if not passed per-session. */
  defaultAuth?: TAuth;
}

export interface LiveSubscriber {
  readonly id: string;
  readonly sendBatch: (batch: LiveCommitBatchMessage) => void;
}

interface SubscriberBinding {
  subscriber: LiveSubscriber;
  subKey: string;
}

interface EvaluatedState {
  status: "ok" | "error";
  data?: unknown;
  error?: { message: string; code?: string };
  hash: string;
  commitId: number;
  timestampMs: number;
  fullTableScans: string[];
  tags: Set<string>;
}

interface SharedSubscription<TTx, TAuth> {
  /** Registered inside KvistDB (`<instanceId>:<dedupKey>`). */
  kvistSubId: string;
  dedupKey: string;
  def: LiveQueryDefinition<TTx, unknown, unknown, TAuth>;
  input: unknown;
  auth: TAuth;
  branch: string;
  pinnedCommit: number | null;
  bindings: Map<string, SubscriberBinding>; // `${subscriber.id}:${subKey}` -> binding
  lastState?: EvaluatedState;
  inFlight?: Promise<EvaluatedState>;
}

export interface EngineMetrics {
  executions: number;
  suppressedNoOps: number;
  batchesSent: number;
  activeSharedSubscriptions: number;
  resyncs: number;
}

function stableStringify(value: unknown): string {
  if (typeof value === "bigint") {
    return JSON.stringify(value.toString());
  }
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value);
  }
  if (value instanceof Date) {
    return JSON.stringify(value.toISOString());
  }
  if (Array.isArray(value)) {
    return `[${value.map(stableStringify).join(",")}]`;
  }
  const obj = value as Record<string, unknown>;
  const keys = Object.keys(obj).sort();
  return `{${keys.map((k) => `${JSON.stringify(k)}:${stableStringify(obj[k])}`).join(",")}}`;
}

function hashValue(value: unknown): string {
  return createHash("sha256").update(stableStringify(value)).digest("hex");
}

export function sanitizeIdent(value: unknown, label: string): string {
  if (typeof value !== "string" || !/^[a-zA-Z0-9_.-]{1,128}$/.test(value)) {
    throw new Error(`Invalid ${label}: "${String(value)}"`);
  }
  return value;
}

/**
 * Strictly validates a commit ID before any SQL interpolation:
 * allows ONLY `null` (live HEAD) or a positive safe integer.
 */
export function sanitizeCommitId(value: unknown): number | null {
  if (value === null || value === undefined) return null;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value <= 0) {
    throw new Error(`Invalid commitId: expected null or positive integer, got ${JSON.stringify(value)}`);
  }
  return value;
}

function parsePgInt(val: unknown): number {
  if (typeof val === "number") return val;
  if (typeof val === "bigint") return Number(val);
  if (typeof val === "string") return Number.parseInt(val, 10);
  return 0;
}

function parsePgBool(val: unknown): boolean {
  if (typeof val === "boolean") return val;
  if (typeof val === "string") return val === "t" || val === "true" || val === "1";
  return Boolean(val);
}

export class KvistLiveEngine<TTx, TAuth = unknown> {
  private readonly runner: TransactionRunner<TTx>;
  private readonly connectionString: string;
  private readonly defaultBranch: string;
  private readonly warnOnFullTableScan: boolean;
  private readonly onFullTableScan?: KvistLiveOptions<TTx, TAuth>["onFullTableScan"];
  private readonly onError: (err: Error) => void;
  private readonly instanceId: string;

  private readonly queries = new Map<string, LiveQueryDefinition<TTx, unknown, unknown, TAuth>>();
  private readonly sharedSubs = new Map<string, SharedSubscription<TTx, TAuth>>(); // dedupKey -> sub
  private readonly byKvistSubId = new Map<string, SharedSubscription<TTx, TAuth>>(); // kvistSubId -> sub
  private readonly tagIndex = new Map<string, Set<string>>(); // tag -> Set<dedupKey>
  private readonly branchHighWater = new Map<string, number>(); // monotonic commit watermark per branch

  private listenClient: Client | null = null;
  private started = false;
  private closed = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private commitQueue: Promise<void> = Promise.resolve();

  public readonly metrics: EngineMetrics = {
    executions: 0,
    suppressedNoOps: 0,
    batchesSent: 0,
    activeSharedSubscriptions: 0,
    resyncs: 0,
  };

  constructor(opts: KvistLiveOptions<TTx, TAuth>) {
    this.runner = opts.runner;
    this.connectionString = opts.connectionString;
    this.defaultBranch = opts.defaultBranch ?? "main";
    this.warnOnFullTableScan = opts.warnOnFullTableScan ?? false;
    this.onFullTableScan = opts.onFullTableScan;
    this.onError = opts.onError ?? ((err) => console.error("[@kvist/live]", err));
    this.instanceId = `kl_${randomBytes(6).toString("hex")}`;
  }

  /** Register a named reactive backend query (auth + permissions + N SQL queries + TS logic). */
  defineQuery<TInput = void, TOutput = unknown>(
    name: string,
    run: (ctx: {
      trx: TTx;
      input: TInput;
      auth: TAuth;
      branch: string;
      commitId: number;
      dependsOn: (tag: string) => void;
    }) => Promise<TOutput>,
    opts?: { authKey?: (auth: TAuth) => string; shared?: boolean },
  ): LiveQueryDefinition<TTx, TInput, TOutput, TAuth> {
    const def: LiveQueryDefinition<TTx, TInput, TOutput, TAuth> = {
      name,
      run,
      authKey: opts?.authKey,
      shared: opts?.shared,
    };
    this.queries.set(name, def as LiveQueryDefinition<TTx, unknown, unknown, TAuth>);
    return def;
  }

  getQuery(name: string): LiveQueryDefinition<TTx, unknown, unknown, TAuth> | undefined {
    return this.queries.get(name);
  }

  /** Connect the single dedicated PostgreSQL `LISTEN kvist_reactive` socket. */
  async start(): Promise<void> {
    if (this.started) return;
    this.started = true;
    this.closed = false;
    try {
      await this.connectListener();
    } catch (err) {
      this.started = false;
      throw err;
    }
  }

  private async connectListener(): Promise<void> {
    if (this.closed) return;
    const client = new Client({ connectionString: this.connectionString });
    this.listenClient = client;

    client.on("notification", (msg) => {
      if (!msg.payload) return;
      if (msg.channel === "kvist_reactive" || msg.channel.startsWith("kvist_reactive_")) {
        try {
          const parsed = JSON.parse(msg.payload) as KvistReactiveNotification;
          this.enqueueCommit(parsed);
        } catch (err) {
          this.onError(err instanceof Error ? err : new Error(String(err)));
        }
      }
    });

    client.on("error", (err) => {
      if (!this.closed) {
        this.onError(err);
        if (this.listenClient === client) {
          this.listenClient = null;
          void client.end().catch(() => {});
          this.scheduleReconnect();
        }
      }
    });

    client.on("end", () => {
      if (!this.closed && this.listenClient === client) {
        this.listenClient = null;
        this.scheduleReconnect();
      }
    });

    try {
      await client.connect();
      await client.query("LISTEN kvist_reactive");
    } catch (err) {
      if (this.listenClient === client) this.listenClient = null;
      void client.end().catch(() => {});
      throw err;
    }
  }

  private scheduleReconnect(): void {
    if (this.closed || this.reconnectTimer) return;
    this.listenClient = null;
    this.reconnectTimer = setTimeout(async () => {
      this.reconnectTimer = null;
      if (this.closed) return;
      try {
        await this.connectListener();
        // Catch up any commits missed during disconnect!
        await this.resyncAllBranches();
      } catch (err) {
        this.onError(err instanceof Error ? err : new Error(String(err)));
        this.scheduleReconnect();
      }
    }, 250);
  }

  /** Cleanly disconnect LISTEN socket and unregister all KvistDB ReadSets owned by this instance. */
  async close(): Promise<void> {
    this.closed = true;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.listenClient) {
      const c = this.listenClient;
      this.listenClient = null;
      try {
        await c.end();
      } catch {
        // ignore close error
      }
    }
    try {
      await this.runner.execRaw("SELECT kvist_unregister_read_sets_by_prefix($1)", [
        `${this.instanceId}:`,
      ]);
    } catch {
      // ignore if DB already stopped
    }
    this.sharedSubs.clear();
    this.byKvistSubId.clear();
    this.tagIndex.clear();
    this.metrics.activeSharedSubscriptions = 0;
  }

  /**
   * Subscribe a client to a live query. Evaluates immediately (reusing cached deduplicated state
   * if an identical live query is already active) and returns an unsubscribe cleanup function.
   */
  async subscribe(params: {
    subscriber: LiveSubscriber;
    subKey: string;
    queryName: string;
    input: unknown;
    auth: TAuth;
    branch?: string;
    pinnedCommit?: number | null;
    /** Optional snapshot CommitId to evaluate live queries against atomically during rebind. */
    snapshotCommit?: number | null;
  }): Promise<{ commitId: number; patch: LiveQueryPatch; unsubscribe: () => Promise<void> }> {
    const def = this.queries.get(params.queryName);
    if (!def) {
      throw new Error(`Unknown live query: "${params.queryName}"`);
    }
    const branch = sanitizeIdent(params.branch ?? this.defaultBranch, "branch");
    const pinnedCommit = sanitizeCommitId(params.pinnedCommit ?? null);
    const snapshotCommit = sanitizeCommitId(params.snapshotCommit ?? null);
    // Safe by default: isolate per subscriber unless `authKey` or explicit `shared: true` is configured!
    const authScope = def.authKey
      ? `auth:${def.authKey(params.auth)}`
      : def.shared
        ? "__shared__"
        : `sub:${params.subscriber.id}`;
    const dedupKey = hashValue([params.queryName, params.input, authScope, branch, pinnedCommit]);

    let shared = this.sharedSubs.get(dedupKey);
    const bindingKey = `${params.subscriber.id}:${params.subKey}`;

    if (!shared) {
      const kvistSubId = `${this.instanceId}:${dedupKey.slice(0, 20)}`;
      shared = {
        kvistSubId,
        dedupKey,
        def,
        input: params.input,
        auth: params.auth,
        branch,
        pinnedCommit,
        bindings: new Map(),
      };
      this.sharedSubs.set(dedupKey, shared);
      this.byKvistSubId.set(kvistSubId, shared);
      this.metrics.activeSharedSubscriptions = this.sharedSubs.size;
    }

    shared.bindings.set(bindingKey, {
      subscriber: params.subscriber,
      subKey: params.subKey,
    });

    const cleanupBinding = async () => {
      const cur = this.sharedSubs.get(dedupKey);
      if (!cur) return;
      cur.bindings.delete(bindingKey);
      if (cur.bindings.size === 0) {
        this.sharedSubs.delete(dedupKey);
        this.byKvistSubId.delete(cur.kvistSubId);
        this.clearTagsFor(dedupKey);
        this.metrics.activeSharedSubscriptions = this.sharedSubs.size;
        if (cur.pinnedCommit === null) {
          try {
            await this.runner.execRaw("SELECT kvist_unregister_read_set($1)", [cur.kvistSubId]);
          } catch {
            // ignore on shutdown
          }
        }
      }
    };

    let state: EvaluatedState;
    try {
      if (shared.lastState && snapshotCommit === null) {
        state = shared.lastState;
      } else if (shared.inFlight && snapshotCommit === null) {
        state = await shared.inFlight;
      } else {
        const evalCommit = pinnedCommit ?? snapshotCommit;
        const p = this.evaluateShared(shared, evalCommit, pinnedCommit === null);
        shared.inFlight = p;
        try {
          state = await p;
        } finally {
          if (shared.inFlight === p) shared.inFlight = undefined;
        }
      }
    } catch (err) {
      await cleanupBinding();
      throw err;
    }

    const patch: LiveQueryPatch = {
      subKey: params.subKey,
      queryName: def.name,
      status: state.status,
      data: state.data,
      error: state.error,
      fullTableScans: state.fullTableScans.length > 0 ? state.fullTableScans : undefined,
    };

    return { commitId: state.commitId, patch, unsubscribe: cleanupBinding };
  }

  /**
   * Execute a write mutation inside a transaction and return the resulting KvistDB `CommitId`.
   * Pass this `commitId` back to React's `useLiveMutation` so optimistic updates clear at the
   * exact commit boundary with zero flicker!
   */
  async mutate<T>(
    fn: (trx: TTx) => Promise<T>,
    opts?: { branch?: string },
  ): Promise<MutateResult<T>> {
    const branch = sanitizeIdent(opts?.branch ?? this.defaultBranch, "branch");
    const result = await this.runner.runInTransaction(async ({ trx, execRaw }) => {
      if (branch !== "main") {
        await execRaw(`SET LOCAL kvist.branch = '${branch}'`);
      }
      return fn(trx);
    });
    const commitId = await this.currentCommit(branch);
    return { result, commitId, branch };
  }

  /** Manually invalidate all live queries that declared `ctx.dependsOn(tag)`. */
  async invalidateTag(tag: string): Promise<void> {
    const keys = this.tagIndex.get(tag);
    if (!keys || keys.size === 0) return;
    const subs: SharedSubscription<TTx, TAuth>[] = [];
    for (const k of keys) {
      const s = this.sharedSubs.get(k);
      if (s && s.pinnedCommit === null) subs.push(s);
    }
    if (subs.length === 0) return;

    const byBranch = new Map<string, SharedSubscription<TTx, TAuth>[]>();
    for (const s of subs) {
      const arr = byBranch.get(s.branch) ?? [];
      arr.push(s);
      byBranch.set(s.branch, arr);
    }
    for (const [branch, branchSubs] of byBranch) {
      const head = await this.currentCommit(branch);
      await this.reevaluateAndFanOut(branch, head, Date.now(), branchSubs);
    }
  }

  // ---- Time-Travel & Branching Introspection Helpers ----

  async currentCommit(branch = this.defaultBranch): Promise<number> {
    const safe = sanitizeIdent(branch, "branch");
    return this.runner.runInTransaction(async ({ execRaw }) => {
      await execRaw(`SET LOCAL kvist.branch = '${safe}'`);
      const rows = await execRaw("SELECT kvist_current_commit() AS cid");
      return parsePgInt(rows[0]?.cid ?? rows[0]?.kvist_current_commit);
    });
  }

  async listCommits(branch = this.defaultBranch, limit = 50): Promise<KvistCommitInfo[]> {
    const safe = sanitizeIdent(branch, "branch");
    const safeLimit = Math.max(1, Math.min(500, Math.floor(limit)));
    const rows = await this.runner.execRaw(`SHOW COMMITS ON "${safe}" LIMIT ${safeLimit}`);
    return rows.map((r) => ({
      commitId: parsePgInt(r.commit_id),
      parentId: r.parent_id == null ? null : parsePgInt(r.parent_id),
      timestampMs: parsePgInt(r.timestamp_ms),
      message: String(r.message ?? ""),
      isDdl: parsePgBool(r.is_ddl),
    }));
  }

  async listBranches(): Promise<KvistBranchInfo[]> {
    const rows = await this.runner.execRaw("SHOW BRANCHES");
    return rows.map((r) => ({
      name: String(r.name ?? ""),
      headCommit: parsePgInt(r.head_commit),
    }));
  }

  async forkBranchAtCommit(newBranch: string, commitId: number): Promise<number> {
    const safe = sanitizeIdent(newBranch, "branch");
    const safeCid = Math.floor(commitId);
    if (!Number.isFinite(safeCid) || safeCid <= 0) {
      throw new Error(`Invalid commitId: ${commitId}`);
    }
    const rows = await this.runner.execRaw("SELECT kvist_fork_branch_at_commit($1, $2) AS cid", [
      safe,
      safeCid,
    ]);
    return parsePgInt(rows[0]?.cid ?? rows[0]?.kvist_fork_branch_at_commit);
  }

  // ---- Internal Reactive Commit Pipeline ----

  private enqueueCommit(ev: KvistReactiveNotification): void {
    this.commitQueue = this.commitQueue
      .then(() => this.handleReactiveNotification(ev))
      .catch((err) => this.onError(err instanceof Error ? err : new Error(String(err))));
  }

  private async handleReactiveNotification(ev: KvistReactiveNotification): Promise<void> {
    if (this.closed) return;
    if (ev.resync && (ev.allBranches || ev.branch === "*")) {
      await this.resyncAllBranches();
      return;
    }

    const rawCommitId = ev.commitId ?? ev.commit;
    const timestampMs = ev.timestampMs ?? Date.now();
    const branch = ev.branch || this.defaultBranch;
    const prevHw = this.branchHighWater.get(branch) ?? 0;
    const commitId = Math.max(rawCommitId, prevHw);
    this.branchHighWater.set(branch, commitId);

    let affected: SharedSubscription<TTx, TAuth>[];
    if (ev.resync) {
      this.metrics.resyncs += 1;
      affected = [...this.sharedSubs.values()].filter(
        (s) => s.branch === branch && s.pinnedCommit === null,
      );
    } else {
      const ids = ev.invalidated ?? [];
      affected = [];
      for (const id of ids) {
        const s = this.byKvistSubId.get(id);
        if (s && s.pinnedCommit === null) {
          // Monotonic commit watermark: never rewind a live subscription to an older CommitId!
          if (s.lastState && commitId <= s.lastState.commitId) continue;
          affected.push(s);
        }
      }
    }

    if (affected.length === 0) return;
    await this.reevaluateAndFanOut(branch, commitId, timestampMs, affected);
  }

  private async resyncAllBranches(): Promise<void> {
    const branches = new Set<string>();
    for (const s of this.sharedSubs.values()) {
      if (s.pinnedCommit === null) branches.add(s.branch);
    }
    for (const br of branches) {
      const head = await this.currentCommit(br);
      this.branchHighWater.set(br, Math.max(this.branchHighWater.get(br) ?? 0, head));
      const subs = [...this.sharedSubs.values()].filter(
        (s) => s.branch === br && s.pinnedCommit === null,
      );
      if (subs.length > 0) {
        this.metrics.resyncs += 1;
        await this.reevaluateAndFanOut(br, head, Date.now(), subs);
      }
    }
  }

  private async reevaluateAndFanOut(
    branch: string,
    commitId: number,
    timestampMs: number,
    affected: SharedSubscription<TTx, TAuth>[],
  ): Promise<void> {
    // Evaluate all affected deduplicated queries pinned to the EXACT same `commitId`!
    const perSubscriber = new Map<
      string,
      { subscriber: LiveSubscriber; patches: LiveQueryPatch[] }
    >();

    await Promise.allSettled(
      affected.map(async (shared) => {
        const prevHash = shared.lastState?.hash;
        try {
          const nextState = await this.evaluateShared(shared, commitId, true);
          if (prevHash !== undefined && nextState.hash === prevHash) {
            this.metrics.suppressedNoOps += 1;
            return;
          }
          for (const binding of shared.bindings.values()) {
            let entry = perSubscriber.get(binding.subscriber.id);
            if (!entry) {
              entry = { subscriber: binding.subscriber, patches: [] };
              perSubscriber.set(binding.subscriber.id, entry);
            }
            entry.patches.push({
              subKey: binding.subKey,
              queryName: shared.def.name,
              status: nextState.status,
              data: nextState.data,
              error: nextState.error,
              fullTableScans:
                nextState.fullTableScans.length > 0 ? nextState.fullTableScans : undefined,
            });
          }
        } catch (err) {
          this.onError(err instanceof Error ? err : new Error(String(err)));
        }
      }),
    );

    // Emit ONE atomic commit frame per subscriber (zero UI tearing across hooks!)
    for (const { subscriber, patches } of perSubscriber.values()) {
      if (patches.length === 0) continue;
      this.metrics.batchesSent += 1;
      subscriber.sendBatch({
        type: "batch",
        branch,
        commitId,
        timestampMs,
        pinnedCommit: null,
        patches,
      });
    }
  }

  private async evaluateShared(
    shared: SharedSubscription<TTx, TAuth>,
    pinCommit: number | null,
    registerReadSet: boolean,
    retryDepth = 0,
  ): Promise<EvaluatedState> {
    const safePin = sanitizeCommitId(pinCommit);
    this.metrics.executions += 1;
    const tags = new Set<string>();
    const dependsOn = (tag: string) => tags.add(tag);

    let effectiveCommitId = safePin ?? 0;
    let status: "ok" | "error" = "ok";
    let data: unknown;
    let error: { message: string; code?: string } | undefined;
    let fullTableScans: string[] = [];
    let staleSummary: { stale: boolean; headCommit: number } = { stale: false, headCommit: 0 };

    await this.runner.runInTransaction(async ({ trx, execRaw }) => {
      await execRaw(`SET LOCAL kvist.branch = '${shared.branch}'`);
      if (safePin !== null) {
        await execRaw(`SET LOCAL kvist.as_of_commit = ${safePin}`);
      } else {
        // Pin all reads in this handler to one consistent CommitId snapshot!
        const cidRows = await execRaw("SELECT kvist_current_commit() AS cid");
        effectiveCommitId = parsePgInt(cidRows[0]?.cid ?? cidRows[0]?.kvist_current_commit);
        if (effectiveCommitId > 0) {
          await execRaw(`SET LOCAL kvist.as_of_commit = ${effectiveCommitId}`);
        }
      }
      if (registerReadSet) {
        await execRaw("SET LOCAL kvist.track_reads = on");
      }

      // Run handler inside a SAVEPOINT so even SQL errors (e.g. missing column / DDL) roll back
      // cleanly without aborting the tx, letting `kvist_register_read_set` still register!
      await execRaw("SAVEPOINT kvist_live");
      try {
        data = await shared.def.run({
          trx,
          input: shared.input,
          auth: shared.auth,
          branch: shared.branch,
          commitId: effectiveCommitId,
          dependsOn,
        });
        await execRaw("RELEASE SAVEPOINT kvist_live");
      } catch (err) {
        status = "error";
        const e = err as { message?: string; code?: string };
        error = {
          message: e?.message ?? String(err),
          code: typeof e?.code === "string" ? e.code : undefined,
        };
        await execRaw("ROLLBACK TO SAVEPOINT kvist_live");
      }

      // Register the ReadSet (propagating unexpected registration errors instead of silently going stale!)
      if (registerReadSet) {
        const regRows = await execRaw("SELECT kvist_register_read_set($1) AS summary", [
          shared.kvistSubId,
        ]);
        const rawJson = String(
          regRows[0]?.summary ?? regRows[0]?.kvist_register_read_set ?? "{}",
        );
        const summary = JSON.parse(rawJson) as ReadSetSummary;
        if (summary.commitId) effectiveCommitId = summary.commitId;
        fullTableScans = summary.fullTableScans ?? [];
        if (summary.stale && summary.headCommit && summary.headCommit > effectiveCommitId) {
          staleSummary = { stale: true, headCommit: summary.headCommit };
        }
      }
    });

    // If last subscriber unsubscribed while this evaluation was in flight, clean up KvistDB ReadSet!
    if (registerReadSet && !this.sharedSubs.has(shared.dedupKey)) {
      void this.runner
        .execRaw("SELECT kvist_unregister_read_set($1)", [shared.kvistSubId])
        .catch(() => {});
    } else if (
      registerReadSet &&
      staleSummary.stale &&
      shared.pinnedCommit === null &&
      retryDepth < 2
    ) {
      // A concurrent commit touched our ReadSet while we were evaluating -> re-evaluate once at new head!
      return this.evaluateShared(shared, staleSummary.headCommit, true, retryDepth + 1);
    }

    if (fullTableScans.length > 0) {
      if (this.onFullTableScan) {
        this.onFullTableScan({
          queryName: shared.def.name,
          tables: fullTableScans,
          input: shared.input,
        });
      } else if (this.warnOnFullTableScan) {
        console.warn(
          `[@kvist/live] Live query "${shared.def.name}" performed an unindexed full-table scan on [${fullTableScans.join(", ")}]. Consider adding an index for optimal fan-out scaling.`,
        );
      }
    }

    // Update non-DB dependency tags
    this.clearTagsFor(shared.dedupKey);
    for (const t of tags) {
      let set = this.tagIndex.get(t);
      if (!set) {
        set = new Set();
        this.tagIndex.set(t, set);
      }
      set.add(shared.dedupKey);
    }

    const hash = hashValue(status === "ok" ? { ok: data } : { err: error });
    const nextState: EvaluatedState = {
      status,
      data,
      error,
      hash,
      commitId: effectiveCommitId,
      timestampMs: Date.now(),
      fullTableScans,
      tags,
    };
    shared.lastState = nextState;
    return nextState;
  }

  private clearTagsFor(dedupKey: string): void {
    for (const [tag, set] of this.tagIndex) {
      set.delete(dedupKey);
      if (set.size === 0) this.tagIndex.delete(tag);
    }
  }
}

export function createKvistLive<TTx, TAuth = unknown>(
  opts: KvistLiveOptions<TTx, TAuth>,
): KvistLiveEngine<TTx, TAuth> {
  return new KvistLiveEngine(opts);
}
