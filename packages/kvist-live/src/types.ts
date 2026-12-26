/**
 * Core protocol & runtime types for `@kvist/live`.
 */

export interface ReadSetSummary {
  id: string;
  branch: string;
  commitId: number;
  keys: number;
  ranges: number;
  fullTableScans: string[];
  stale?: boolean;
  headCommit?: number;
}

export interface KvistReactiveNotification {
  branch: string;
  commit: number;
  commitId?: number;
  timestampMs?: number;
  invalidated?: string[];
  tables?: string[];
  ddl?: boolean;
  resync?: boolean;
  skipped?: number;
}

export interface KvistCommitInfo {
  commitId: number;
  parentId: number | null;
  timestampMs: number;
  message: string;
  isDdl: boolean;
}

export interface KvistBranchInfo {
  name: string;
  headCommit: number;
}

export interface LiveQueryPatch<T = unknown> {
  subKey: string;
  queryName: string;
  status: "ok" | "error";
  data?: T;
  error?: { message: string; code?: string };
  fullTableScans?: string[];
  /** Commit of this result if several batches became one. Default: `commitId` of the batch. */
  commitId?: number;
}

/**
 * Atomic commit frame pushed from server -> React client over one multiplexed socket.
 * Every patch in `patches` was evaluated against the exact same `commitId` snapshot,
 * guaranteeing zero UI tearing across multiple hooks on the same page.
 */
export interface LiveCommitBatchMessage {
  type: "batch";
  branch: string;
  commitId: number;
  timestampMs: number;
  pinnedCommit: number | null;
  /** The branch was reset to an older commit: accept this batch even though `commitId` went down. */
  rewound?: boolean;
  patches: LiveQueryPatch[];
}

export interface LiveDevStateMessage {
  type: "dev_state";
  /** Set if this answers a `set_time_travel` or `set_branch`. */
  requestId?: string;
  branch: string;
  pinnedCommit: number | null;
  headCommit: number;
  commits: KvistCommitInfo[];
  branches: KvistBranchInfo[];
}

export interface LiveForkedMessage {
  type: "forked";
  requestId?: string;
  branch: string;
  commitId: number;
}

export interface LiveErrorMessage {
  type: "error";
  requestId?: string;
  message: string;
}

export type ServerToClientMessage =
  | LiveCommitBatchMessage
  | LiveDevStateMessage
  | LiveForkedMessage
  | LiveErrorMessage;

export type ClientToServerMessage =
  | {
      type: "subscribe";
      subKey: string;
      queryName: string;
      input: unknown;
    }
  | {
      type: "unsubscribe";
      subKey: string;
    }
  | {
      type: "set_time_travel";
      requestId?: string;
      commitId: number | null;
    }
  | {
      type: "set_branch";
      requestId?: string;
      branch: string;
    }
  | {
      type: "get_dev_state";
      limit?: number;
    }
  | {
      type: "fork_branch";
      requestId?: string;
      newBranch: string;
      commitId: number;
    };

export interface LiveQueryContext<TTx, TInput, TAuth = unknown> {
  trx: TTx;
  input: TInput;
  auth: TAuth;
  branch: string;
  commitId: number;
  /** Optional escape hatch for non-DB dependencies (e.g. external webhook tags). */
  dependsOn: (tag: string) => void;
}

export interface LiveQueryDefinition<TTx, TInput = void, TOutput = unknown, TAuth = unknown> {
  readonly name: string;
  readonly run: (ctx: LiveQueryContext<TTx, TInput, TAuth>) => Promise<TOutput>;
  readonly authKey?: (auth: TAuth) => string;
  /** Opt in to cross-user deduplication when no `authKey` is specified (default: false — isolated per subscriber!). */
  readonly shared?: boolean;
}

export interface MutateResult<T> {
  result: T;
  commitId: number;
  branch: string;
}
