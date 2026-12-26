/**
 * KvistLiveEngine — Convex-grade whole-function reactivity over standard PostgreSQL wire.
 *
 * Responsibilities:
 * 1. Keeps one runner and one `pg.Client` listening on `kvist_reactive` per open branch
 *    (+ auto-reconnect & resync). A connection never leaves its branch.
 * 2. Deduplicates identical `(queryName, input, authKey, branch, pinnedCommit)` subscriptions across clients.
 * 3. Runs every live query inside a single pinned KvistDB transaction with:
 *      - `SET LOCAL kvist.as_of_commit = <commitId>` (atomic snapshot + deterministic `NOW()`)
 *      - `SET LOCAL kvist.track_reads = on`
 *      - `SELECT kvist_register_read_set($1)` (unions ALL reads across auth, RBAC, and data queries!)
 * 4. Hashes serialized results for no-op suppression and fans out ONE atomic `{ commitId, patches }`
 *    frame per client connection (zero UI tearing).
 */

import { createHash, randomBytes } from "node:crypto";
import { Client } from "pg";
import type { TransactionRunner } from "./adapters";
import { sharePatch, type SharedResult } from "./frames";
import type { KvistBranches } from "./branches";
import { LoadGate, loadLimit } from "./loads";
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
  /** Runs queries on the default branch. Stays yours: the engine never closes it. */
  runner: TransactionRunner<TTx>;
  /** Connection string for the same branch as `runner`. */
  connectionString: string;
  /** Name of the branch `connectionString` opens (default: `main`). */
  defaultBranch?: string;
  /**
   * Needed to use more than the default branch, and for the commit list in DevTools.
   * Use `kvistdbBranches()` for a local `kvistdb`.
   */
  branches?: KvistBranches;
  /**
   * Connect to another branch. Called once per branch with its connection string. The engine
   * calls `close()` on the result when it is done with the branch.
   */
  connect?: (connectionString: string) => TransactionRunner<TTx>;
  /** Warn in console when a live query performs an unindexed full-table scan. */
  warnOnFullTableScan?: boolean;
  onFullTableScan?: (info: { queryName: string; tables: string[]; input: unknown }) => void;
  onError?: (err: Error) => void;
  /**
   * How many live queries may run at the same time on one branch so that a page loads faster.
   * Default: just under half of the connection pool, at most 8. Never more than the pool size minus
   * two. The adapter must know that size, otherwise each page loads one query after the other.
   * With `1`, pages use the pool as if there were no parallel loads. Handlers that need more
   * connections than `trx`, or never finish, can fill the pool sooner with a higher number.
   */
  maxParallelLoads?: number;
  /** Optional default auth extractor if not passed per-session. */
  defaultAuth?: TAuth;
}

export interface LiveSubscriber {
  readonly id: string;
  readonly sendBatch: (batch: LiveCommitBatchMessage) => void;
  /** True if nobody receives batches any more, so a query that has not started can be skipped. */
  readonly isClosed?: () => boolean;
}

interface SubscriberBinding {
  subscriber: LiveSubscriber;
  subKey: string;
  /** The newest result this page got, or nothing if it still loads. */
  sent?: { state: EvaluatedState; commitId: number };
}

interface EvaluatedState extends SharedResult {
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
  /** The pages that wait for `inFlight`. */
  inFlightPages: Set<unknown>;
}

function isWanted(shared: { bindings: Map<string, SubscriberBinding> }): boolean {
  for (const { subscriber } of shared.bindings.values()) {
    if (!subscriber.isClosed?.()) return true;
  }
  return false;
}

/** Queries that a commit up to `headCommit` changed while they ran at an older one. */
interface StaleRuns<TSub> {
  headCommit: number;
  subs: TSub[];
  /** All queries that ran without a failure, also those that are not stale. */
  ran: TSub[];
  /** `BranchState.resyncs` when they started. */
  resyncs: number;
}

/**
 * Does a page show an older result than the newest one, or none yet? Some results differ at every
 * run, so another result of the same commit does not count: pages could update each other forever.
 */
function isOutdated(shared: {
  bindings: Map<string, SubscriberBinding>;
  lastState?: EvaluatedState;
}): boolean {
  for (const { sent } of shared.bindings.values()) {
    if (!sent) return true;
    const { lastState } = shared;
    if (lastState && sent.commitId < lastState.commitId && sent.state.hash !== lastState.hash) {
      return true;
    }
  }
  return false;
}

/** One open branch: how to query it and the socket that reports its commits. */
interface BranchState<TTx> {
  readonly name: string;
  connectionString: string;
  runner: TransactionRunner<TTx>;
  /** Limits the live queries that run on `runner`. */
  loads: LoadGate;
  listener: Client | null;
  connecting: Promise<void> | null;
  reconnectTimer: ReturnType<typeof setTimeout> | null;
  /** Newest commit seen on the branch. */
  highWater: number;
  /** Goes up when all queries are to run again, for example because the branch was reset. */
  resyncs: number;
  /** Commits are handled one at a time, in order. */
  queue: Promise<void>;
  closed: boolean;
  /** Live queries exist from before the branch was closed; they must run again on this one. */
  revive: boolean;
}

/** Deleted while connected, wrong password, unknown branch. */
const BRANCH_GONE = new Set(["57P01", "28P01", "3D000"]);

function toError(err: unknown): Error {
  return err instanceof Error ? err : new Error(String(err));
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

export class KvistLiveEngine<TTx, TAuth = unknown> {
  readonly defaultBranch: string;
  private readonly opts: KvistLiveOptions<TTx, TAuth>;
  private readonly warnOnFullTableScan: boolean;
  private readonly onFullTableScan?: KvistLiveOptions<TTx, TAuth>["onFullTableScan"];
  private readonly onError: (err: Error) => void;
  private readonly instanceId: string;

  private readonly queries = new Map<string, LiveQueryDefinition<TTx, unknown, unknown, TAuth>>();
  private readonly sharedSubs = new Map<string, SharedSubscription<TTx, TAuth>>(); // dedupKey -> sub
  private readonly byKvistSubId = new Map<string, SharedSubscription<TTx, TAuth>>(); // kvistSubId -> sub
  private readonly tagIndex = new Map<string, Set<string>>(); // tag -> Set<dedupKey>
  private readonly openBranches = new Map<string, Promise<BranchState<TTx>>>();

  /** How many queries of one page `KvistLiveSession` hands over at a time. */
  readonly parallelLoads: number;
  private started = false;
  private closed = false;
  private nextKvistSubSeq = 0;

  public readonly metrics: EngineMetrics = {
    executions: 0,
    suppressedNoOps: 0,
    batchesSent: 0,
    activeSharedSubscriptions: 0,
    resyncs: 0,
  };

  constructor(opts: KvistLiveOptions<TTx, TAuth>) {
    if (opts.branches && !opts.connect) {
      throw new Error("`branches` needs `connect`, so the engine can open each branch");
    }
    this.opts = opts;
    this.defaultBranch = sanitizeIdent(opts.defaultBranch ?? "main", "branch");
    this.warnOnFullTableScan = opts.warnOnFullTableScan ?? false;
    this.onFullTableScan = opts.onFullTableScan;
    this.onError = opts.onError ?? ((err) => console.error("[@kvist/live]", err));
    this.parallelLoads = loadLimit(opts.runner.maxConnections, opts.maxParallelLoads);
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

  /** Start listening for commits. */
  async start(): Promise<void> {
    if (this.started) return;
    this.started = true;
    this.closed = false;
    try {
      await this.listen(await this.branch(this.defaultBranch));
    } catch (err) {
      this.started = false;
      throw err;
    }
  }

  // ---- Branch connections ----

  /** True if the engine can open, list and create branches other than the default one. */
  get hasBranches(): boolean {
    return this.opts.branches !== undefined;
  }

  private get branchAdmin(): KvistBranches {
    if (!this.opts.branches) {
      throw new Error(
        `Only branch "${this.defaultBranch}" is available: pass \`branches\` and \`connect\` to createKvistLive`,
      );
    }
    return this.opts.branches;
  }

  private branch(name: string): Promise<BranchState<TTx>> {
    let state = this.openBranches.get(name);
    if (!state) {
      const opening = this.connectBranch(name);
      this.openBranches.set(name, opening);
      opening.catch(() => {
        if (this.openBranches.get(name) === opening) this.openBranches.delete(name);
      });
      state = opening;
    }
    return state;
  }

  private async connectBranch(name: string): Promise<BranchState<TTx>> {
    if (this.closed) throw new Error("The live query engine is closed");
    const isDefault = name === this.defaultBranch;
    const connectionString = isDefault
      ? this.opts.connectionString
      : await this.branchAdmin.url(name);
    const runner = isDefault ? this.opts.runner : this.opts.connect!(connectionString);
    return {
      name,
      connectionString,
      runner,
      loads: this.newLoadGate(runner),
      listener: null,
      connecting: null,
      reconnectTimer: null,
      highWater: 0,
      resyncs: 0,
      queue: Promise.resolve(),
      closed: false,
      revive: this.liveSubs(name).length > 0,
    };
  }

  /**
   * Check that a branch still exists and connect to it. A branch that was deleted and created
   * again has a new connection string, so this replaces connections to the old one.
   */
  async openBranch(name: string): Promise<void> {
    const state = await this.branch(sanitizeIdent(name, "branch"));
    if (await this.refreshConnection(state)) {
      const old = state.listener;
      state.listener = null;
      await old?.end().catch(() => {});
      state.revive = true;
    }
    await this.ensureLive(state);
  }

  /** Listen for commits, and re-run live queries that were left without a listener. */
  private async ensureLive(state: BranchState<TTx>): Promise<void> {
    if (!this.started) return;
    try {
      await this.listen(state);
    } catch (err) {
      if (state.revive) this.scheduleReconnect(state);
      throw err;
    }
    if (!state.revive) return;
    state.revive = false;
    await this.enqueueResync(state, true);
  }

  /** Returns true if the branch had a new connection string. */
  private async refreshConnection(state: BranchState<TTx>): Promise<boolean> {
    if (state.name === this.defaultBranch) return false;
    const url = await this.branchAdmin.url(state.name);
    if (url === state.connectionString || state.closed) return false;
    const old = state.runner;
    state.connectionString = url;
    state.runner = this.opts.connect!(url);
    state.loads = this.newLoadGate(state.runner);
    void old.close?.().catch(() => {});
    this.forgetResults(state.name);
    return true;
  }

  private newLoadGate(runner: TransactionRunner<TTx>): LoadGate {
    const { maxConnections } = runner;
    return new LoadGate(loadLimit(maxConnections, this.opts.maxParallelLoads), maxConnections);
  }

  /** A later branch with the same name must not be served results from this one. */
  private forgetResults(branch: string): void {
    for (const sub of this.sharedSubs.values()) {
      if (sub.branch !== branch) continue;
      sub.lastState = undefined;
      for (const binding of sub.bindings.values()) binding.sent = undefined;
    }
  }

  private async closeBranch(name: string): Promise<void> {
    const opening = this.openBranches.get(name);
    if (!opening) return;
    this.openBranches.delete(name);
    this.forgetResults(name);
    const state = await opening.catch(() => null);
    if (!state) return;
    state.closed = true;
    if (state.reconnectTimer) clearTimeout(state.reconnectTimer);
    const listener = state.listener;
    state.listener = null;
    await listener?.end().catch(() => {});
    // Fails if the database already stopped.
    await state.runner
      .execRaw("SELECT kvist_unregister_read_sets_by_prefix($1)", [`${this.instanceId}:`])
      .catch(() => {});
    if (name !== this.defaultBranch) await state.runner.close?.().catch(() => {});
  }

  /** Open the branch's `LISTEN kvist_reactive` socket unless it is already open. */
  private listen(state: BranchState<TTx>): Promise<void> {
    if (state.listener) return Promise.resolve();
    state.connecting ??= this.connectListener(state).finally(() => {
      state.connecting = null;
    });
    return state.connecting;
  }

  private async connectListener(state: BranchState<TTx>): Promise<void> {
    const client = new Client({ connectionString: state.connectionString });

    client.on("notification", (msg) => {
      if (!msg.payload || msg.channel !== "kvist_reactive") return;
      try {
        const event = JSON.parse(msg.payload) as KvistReactiveNotification;
        if (event.resync) void this.enqueueResync(state);
        else void this.enqueue(state, () => this.handleReactiveNotification(state, event));
      } catch (err) {
        this.onError(toError(err));
      }
    });

    const lost = () => {
      if (state.closed || state.listener !== client) return;
      state.listener = null;
      this.scheduleReconnect(state);
    };
    client.on("error", (err) => {
      if (state.closed || state.listener !== client) return;
      // A deleted branch is reported by the reconnect below.
      if ((err as { code?: string }).code !== "57P01") this.onError(err);
      lost();
      void client.end().catch(() => {});
    });
    client.on("end", lost);

    try {
      await client.connect();
      await client.query("LISTEN kvist_reactive");
      if (state.closed) throw new Error(`Branch "${state.name}" was closed`);
      state.listener = client;
    } catch (err) {
      void client.end().catch(() => {});
      throw err;
    }
  }

  private scheduleReconnect(state: BranchState<TTx>): void {
    if (state.closed || state.reconnectTimer) return;
    state.reconnectTimer = setTimeout(async () => {
      state.reconnectTimer = null;
      if (state.closed) return;
      try {
        if (state.name !== this.defaultBranch) {
          const branches = await this.branchAdmin.list();
          if (!branches.some((b) => b.name === state.name)) {
            await this.closeBranch(state.name);
            this.onError(new Error(`Branch "${state.name}" was deleted`));
            return;
          }
          if (await this.refreshConnection(state)) state.revive = true;
        }
        await this.listen(state);
        // Catch up on commits missed while disconnected.
        const replaced = state.revive;
        state.revive = false;
        await this.enqueueResync(state, replaced);
      } catch (err) {
        this.onError(toError(err));
        this.scheduleReconnect(state);
      }
    }, 250);
  }

  /** Close every branch connection the engine opened and drop its subscriptions. */
  async close(): Promise<void> {
    this.closed = true;
    this.started = false;
    await Promise.all([...this.openBranches.keys()].map((name) => this.closeBranch(name)));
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
    const branchState = await this.branch(branch);
    // Listen before the first read so no commit is missed in between.
    if (pinnedCommit === null) await this.ensureLive(branchState);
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
      // Unique ID per subscription instance so a late async unregister from an earlier
      // unsubscribed instance with the same dedupKey can never remove the new ReadSet.
      const kvistSubId = `${this.instanceId}:${++this.nextKvistSubSeq}:${dedupKey.slice(0, 16)}`;
      shared = {
        kvistSubId,
        dedupKey,
        def,
        input: params.input,
        auth: params.auth,
        branch,
        pinnedCommit,
        bindings: new Map(),
        inFlightPages: new Set(),
      };
      this.sharedSubs.set(dedupKey, shared);
      this.byKvistSubId.set(kvistSubId, shared);
      this.metrics.activeSharedSubscriptions = this.sharedSubs.size;
    }

    const binding: SubscriberBinding = { subscriber: params.subscriber, subKey: params.subKey };
    shared.bindings.set(bindingKey, binding);

    const cleanupBinding = async () => {
      const cur = this.sharedSubs.get(dedupKey);
      if (!cur || cur !== shared) return;
      cur.bindings.delete(bindingKey);
      if (cur.bindings.size === 0) {
        this.sharedSubs.delete(dedupKey);
        this.byKvistSubId.delete(cur.kvistSubId);
        this.clearTagsFor(dedupKey);
        this.metrics.activeSharedSubscriptions = this.sharedSubs.size;
        // The branch may have been closed and opened again since.
        const state = await this.openBranches.get(branch)?.catch(() => null);
        if (cur.pinnedCommit === null && state) {
          try {
            await state.runner.execRaw("SELECT kvist_unregister_read_set($1)", [cur.kvistSubId]);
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
        branchState.loads.join(params.subscriber.id, shared.inFlightPages);
        state = await shared.inFlight;
      } else {
        const evalCommit = pinnedCommit ?? snapshotCommit;
        // Disable per-subscription stale retry when evaluating at an explicit `snapshotCommit`
        // (e.g. `rebindAllSubscriptions`) so every query in the batch reflects the exact same commit.
        // If a concurrent commit invalidated the ReadSet before registration, schedule a follow-up
        // batch for the page so the subscription never stays permanently stale.
        const allowStaleRetry = snapshotCommit === null;
        const pages = new Set<unknown>([params.subscriber.id]);
        shared.inFlightPages = pages;
        const p = this.evaluateSharedInner(
          shared,
          evalCommit,
          pinnedCommit === null,
          0,
          allowStaleRetry,
          pages,
        ).then((r) => {
          if (
            !allowStaleRetry &&
            r.staleHead !== null &&
            pinnedCommit === null &&
            !this.closed
          ) {
            void this.branch(shared.branch)
              .then((brState) =>
                this.enqueue(brState, async () => {
                  if (this.closed) return;
                  const head = await this.currentCommit(brState.name);
                  if (head > 0) {
                    const { resyncs } = brState;
                    await this.catchUp(brState, { headCommit: head, subs: [shared], resyncs });
                  }
                }),
              )
              .catch(() => {});
          }
          return r.state;
        });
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

    // An update can overtake the first load. At the same commit, the update has the newer data:
    // it ran because of `invalidateTag`.
    if (binding.sent?.commitId === state.commitId) state = binding.sent.state;
    else if (!binding.sent || binding.sent.commitId < state.commitId) {
      binding.sent = { state, commitId: state.commitId };
    }
    const patch = this.makePatch(shared, params.subKey, state);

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
    const state = await this.branch(branch);
    if (state.revive) await this.ensureLive(state);
    const { runner } = state;
    let result: T;
    let exactCommitId: number | null = null;
    try {
      if (runner.runMutation) {
        const mut = await runner.runMutation(({ trx }) => fn(trx));
        result = mut.result;
        exactCommitId = mut.commitId;
      } else {
        result = await runner.runInTransaction(({ trx }) => fn(trx));
      }
    } catch (err) {
      // The branch may have been deleted and created again elsewhere. Reconnect so the next call
      // works; this one is not repeated because `fn` may have side effects.
      if (BRANCH_GONE.has((err as { code?: string } | null)?.code ?? "")) {
        await this.openBranch(branch).catch(() => {});
      }
      throw err;
    }
    const commitId = exactCommitId ?? (await this.currentCommit(branch));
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
      const state = await this.branch(branch);
      const head = await this.currentCommit(branch);
      await this.runAndCatchUp(state, head, Date.now(), branchSubs);
    }
  }

  // ---- Time-Travel & Branching Introspection Helpers ----

  async currentCommit(branch = this.defaultBranch): Promise<number> {
    const { runner } = await this.branch(sanitizeIdent(branch, "branch"));
    const rows = await runner.execRaw("SELECT kvist_current_commit() AS cid");
    return parsePgInt(rows[0]?.cid ?? rows[0]?.kvist_current_commit);
  }

  /** Throws unless `commitId` is in the branch's own history. */
  async assertCommit(branch: string, commitId: number): Promise<void> {
    const cid = sanitizeCommitId(commitId);
    const { runner } = await this.branch(sanitizeIdent(branch, "branch"));
    await runner.runInTransaction(({ execRaw }) =>
      execRaw(`SET LOCAL kvist.as_of_commit = ${cid ?? "latest"}`),
    );
  }

  async listCommits(branch = this.defaultBranch, limit = 50): Promise<KvistCommitInfo[]> {
    const safeLimit = Math.max(1, Math.min(500, Math.floor(limit)));
    return this.branchAdmin.commits(sanitizeIdent(branch, "branch"), safeLimit);
  }

  async listBranches(): Promise<KvistBranchInfo[]> {
    if (this.hasBranches) return this.branchAdmin.list();
    return [{ name: this.defaultBranch, headCommit: await this.currentCommit() }];
  }

  /** Create a branch from a commit in the history of `from`. */
  async forkBranchAtCommit(
    newBranch: string,
    commitId: number,
    from = this.defaultBranch,
  ): Promise<{ branch: string; commitId: number }> {
    // kvistdb stores branch names in lower case.
    const branch = sanitizeIdent(newBranch, "branch").toLowerCase();
    const atCommit = sanitizeCommitId(commitId);
    if (atCommit === null) throw new Error("forkBranchAtCommit needs a commitId");
    await this.branchAdmin.create(branch, { from: sanitizeIdent(from, "branch"), atCommit });
    return { branch, commitId: atCommit };
  }

  /** Delete a branch and close the engine's connections to it. */
  async deleteBranch(name: string): Promise<void> {
    const branch = sanitizeIdent(name, "branch");
    await this.branchAdmin.delete(branch);
    await this.closeBranch(branch);
  }

  // ---- Internal Reactive Commit Pipeline ----

  private enqueue(state: BranchState<TTx>, job: () => Promise<void>): Promise<void> {
    state.queue = state.queue
      .then(() => (state.closed ? undefined : job()))
      .catch((err) => this.onError(toError(err)));
    return state.queue;
  }

  private enqueueResync(state: BranchState<TTx>, replaced = false): Promise<void> {
    state.resyncs += 1;
    return this.enqueue(state, () => this.resync(state, replaced));
  }

  private liveSubs(branch: string): SharedSubscription<TTx, TAuth>[] {
    return [...this.sharedSubs.values()].filter(
      (s) => s.branch === branch && s.pinnedCommit === null,
    );
  }

  private async handleReactiveNotification(
    state: BranchState<TTx>,
    ev: KvistReactiveNotification,
  ): Promise<void> {
    const commitId = Math.max(ev.commitId ?? ev.commit, state.highWater);
    state.highWater = commitId;

    const affected: SharedSubscription<TTx, TAuth>[] = [];
    for (const id of ev.invalidated ?? []) {
      const s = this.byKvistSubId.get(id);
      if (s && s.pinnedCommit === null) {
        // Monotonic commit watermark: never rewind a live subscription to an older CommitId!
        // `lastState` can be newer than what a page has: another page may have loaded it.
        const upToDate = [...s.bindings.values()].every((b) => b.sent && commitId <= b.sent.commitId);
        if (upToDate) continue;
        affected.push(s);
      }
    }
    if (affected.length === 0) return;
    await this.runAndCatchUp(state, commitId, ev.timestampMs ?? Date.now(), affected);
  }

  /**
   * Re-run every live query on the branch at its current head. `replaced` means the branch is a
   * new one with the same name.
   */
  private async resync(state: BranchState<TTx>, replaced = false): Promise<void> {
    // Again, for what started since `enqueueResync`.
    state.resyncs += 1;
    const head = await this.currentCommit(state.name);
    const subs = this.liveSubs(state.name);
    // Resetting a branch can move it back to an older commit.
    const sent = subs.flatMap((s) => [...s.bindings.values()].map((b) => b.sent?.commitId ?? 0));
    const seen = Math.max(state.highWater, ...subs.map((s) => s.lastState?.commitId ?? 0), ...sent);
    state.highWater = head;
    if (subs.length === 0) return;
    this.metrics.resyncs += 1;
    await this.runAndCatchUp(state, head, Date.now(), subs, replaced || head < seen);
  }

  private async reevaluateAndFanOut(
    state: BranchState<TTx>,
    commitId: number,
    timestampMs: number,
    affected: SharedSubscription<TTx, TAuth>[],
    rewound = false,
    /** Send results only to these subscribers. */
    only?: Set<string>,
  ): Promise<StaleRuns<SharedSubscription<TTx, TAuth>>> {
    // Evaluate all affected deduplicated queries pinned to the EXACT same `commitId`!
    // Never retry an individual query at a newer head inside this batch (which would mix
    // commits inside one atomic frame); instead return any newer stale head for a follow-up.
    const perSubscriber = new Map<
      string,
      { subscriber: LiveSubscriber; patches: LiveQueryPatch[] }
    >();
    const stale: StaleRuns<SharedSubscription<TTx, TAuth>> = {
      headCommit: commitId,
      subs: [],
      ran: [],
      resyncs: state.resyncs,
    };

    await Promise.allSettled(
      affected.map(async (shared) => {
        try {
          const { state: nextState, staleHead } = await this.evaluateSharedInner(
            shared,
            commitId,
            true,
            0,
            false,
          );
          stale.ran.push(shared);
          if (staleHead !== null && staleHead > commitId) {
            if (staleHead > stale.headCommit) stale.headCommit = staleHead;
            stale.subs.push(shared);
          }
          // Ensure every subscriber whose ReadSet was invalidated receives at least a commit
          // watermark frame (`patches: []`) so optimistic overlays for no-op mutations clear.
          let changed = false;
          for (const binding of shared.bindings.values()) {
            if (only && !only.has(binding.subscriber.id)) continue;
            let entry = perSubscriber.get(binding.subscriber.id);
            if (!entry) {
              entry = { subscriber: binding.subscriber, patches: [] };
              perSubscriber.set(binding.subscriber.id, entry);
            }
            const { sent } = binding;
            // `invalidateTag` can be slower than a newer commit.
            if (!rewound && sent && commitId < sent.commitId) continue;
            binding.sent = { state: nextState, commitId };
            if (!rewound && sent?.state.hash === nextState.hash) continue;
            changed = true;
            entry.patches.push(this.makePatch(shared, binding.subKey, nextState));
          }
          if (!changed) this.metrics.suppressedNoOps += 1;
        } catch (err) {
          this.onError(err instanceof Error ? err : new Error(String(err)));
        }
      }),
    );

    // Emit ONE atomic commit frame per subscriber (zero UI tearing across hooks!).
    // Even when all patches were no-op suppressed, emit the commit watermark (`patches: []`)
    // so clients advance `serverCommitId` and release confirmed optimistic overlays.
    for (const { subscriber, patches } of perSubscriber.values()) {
      if (patches.length > 0) {
        this.metrics.batchesSent += 1;
      }
      subscriber.sendBatch({
        type: "batch",
        branch: state.name,
        commitId,
        timestampMs,
        pinnedCommit: null,
        rewound: rewound || undefined,
        patches,
      });
    }

    return stale;
  }

  private async runAndCatchUp(
    ...args: [BranchState<TTx>, number, number, SharedSubscription<TTx, TAuth>[], boolean?]
  ): Promise<void> {
    const stale = await this.reevaluateAndFanOut(...args);
    // At once and at the newest commit, so that the commits up to there need no run of their own.
    if (stale.subs.length > 0) await this.catchUp(args[0], stale);
  }

  /**
   * Re-run queries that commits changed while they ran, together with all other live queries of the
   * same pages: a page must not get the watermark of a commit before all its queries are that far.
   * Other pages hear about their queries from the commits that change them, or in another round.
   */
  private async catchUp(
    state: BranchState<TTx>,
    { headCommit, subs, resyncs }: Omit<StaleRuns<SharedSubscription<TTx, TAuth>>, "ran">,
  ): Promise<void> {
    // A resync runs all queries, and the branch may not have `headCommit` any more.
    if (state.resyncs !== resyncs) return;
    const pages = new Set<string>();
    for (const sub of subs) {
      for (const { subscriber } of sub.bindings.values()) pages.add(subscriber.id);
    }
    if (pages.size === 0 || this.closed) return;
    const ofPages = this.liveSubs(state.name).filter((sub) => {
      for (const { subscriber } of sub.bindings.values()) if (pages.has(subscriber.id)) return true;
      return false;
    });
    const stale = await this.reevaluateAndFanOut(
      state,
      headCommit,
      Date.now(),
      ofPages,
      false,
      pages,
    );
    // Another page can have an old result of a query that it shares: it opened the query during the
    // run, or the commit that changed the result was matched with what the query reads by now.
    // Not after a failure, which would only happen again: a reconnect runs all queries.
    const missed = stale.ran.filter(isOutdated);
    if (stale.subs.length + missed.length === 0) return;
    // With writes that never stop, there is always a next time. Let other pages have their turn.
    void this.enqueue(state, async () => {
      // The commits handled in the meantime may have done it already.
      const behind = stale.subs.filter((sub) => {
        for (const { sent } of sub.bindings.values()) {
          if (!sent || sent.commitId < stale.headCommit) return true;
        }
        return false;
      });
      const newest = Math.max(stale.headCommit, state.highWater);
      await this.catchUp(state, {
        headCommit: newest,
        subs: [...behind, ...missed.filter(isOutdated)],
        resyncs: stale.resyncs,
      });
    });
  }

  private makePatch(
    shared: SharedSubscription<TTx, TAuth>,
    subKey: string,
    state: EvaluatedState,
  ): LiveQueryPatch {
    const patch: LiveQueryPatch = {
      subKey,
      queryName: shared.def.name,
      status: state.status,
      data: state.data,
      error: state.error,
      fullTableScans: state.fullTableScans.length > 0 ? state.fullTableScans : undefined,
    };
    // With one client there is nothing to share, so do not keep the text in memory.
    if (shared.bindings.size > 1) sharePatch(patch, state);
    return patch;
  }

  private async evaluateShared(
    shared: SharedSubscription<TTx, TAuth>,
    pinCommit: number | null,
    registerReadSet: boolean,
    retryDepth = 0,
  ): Promise<EvaluatedState> {
    const { state } = await this.evaluateSharedInner(
      shared,
      pinCommit,
      registerReadSet,
      retryDepth,
      true,
    );
    return state;
  }

  private async evaluateSharedInner(
    shared: SharedSubscription<TTx, TAuth>,
    pinCommit: number | null,
    registerReadSet: boolean,
    retryDepth: number,
    allowStaleRetry: boolean,
    /** Who waits for this, for the `LoadGate`. Without pages it is a re-run after a commit. */
    pages: Set<unknown> = new Set([shared]),
  ): Promise<{ state: EvaluatedState; staleHead: number | null }> {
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

    const { runner, loads } = await this.branch(shared.branch);
    const inTransaction: typeof runner.runInTransaction = (fn) =>
      loads.run(pages, () => {
        // Only a first load may be skipped: a commit re-run has to replace the old result.
        if (!pages.has(shared) && retryDepth === 0 && !isWanted(shared)) {
          // Somebody who subscribes from now on must not wait for this one.
          shared.inFlight = undefined;
          throw new Error("All subscribers are gone");
        }
        return runner.runInTransaction(fn);
      });
    await inTransaction(async ({ trx, execRaw }) => {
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

    // Compare subscription object identity (not just dedupKey) so an obsolete evaluation
    // completing after unsubscribe+resubscribe still unregisters its old `kvistSubId` and
    // never overwrites the replacement subscription's dependency tags!
    const isCurrentShared = this.sharedSubs.get(shared.dedupKey) === shared;
    if (registerReadSet && !isCurrentShared) {
      void runner
        .execRaw("SELECT kvist_unregister_read_set($1)", [shared.kvistSubId])
        .catch(() => {});
    } else if (
      allowStaleRetry &&
      registerReadSet &&
      staleSummary.stale &&
      shared.pinnedCommit === null &&
      retryDepth < 2
    ) {
      // A concurrent commit touched our ReadSet while we were evaluating -> re-evaluate once at new head!
      return this.evaluateSharedInner(
        shared,
        staleSummary.headCommit,
        true,
        retryDepth + 1,
        true,
        pages,
      );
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

    // Update non-DB dependency tags only if this shared instance is still the active one.
    if (isCurrentShared) {
      this.clearTagsFor(shared.dedupKey);
      for (const t of tags) {
        let set = this.tagIndex.get(t);
        if (!set) {
          set = new Set();
          this.tagIndex.set(t, set);
        }
        set.add(shared.dedupKey);
      }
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
    return {
      state: nextState,
      staleHead: staleSummary.stale ? staleSummary.headCommit : null,
    };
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
