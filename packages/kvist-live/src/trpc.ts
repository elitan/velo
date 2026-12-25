/**
 * tRPC v11 adapter for `@kvist/live`.
 *
 * Bridges any `KvistLiveEngine` reactive query directly into a tRPC v11 native SSE
 * `subscription(async function* ({ input, ctx, signal }) { ... })` generator, preserving
 * full end-to-end TypeScript inference from Kysely/Drizzle -> tRPC -> React!
 */

import { randomBytes } from "node:crypto";
import type { KvistLiveEngine } from "./engine";
import type { LiveCommitBatchMessage, LiveQueryDefinition } from "./types";

export interface TrpcLiveEvent<TOutput> {
  commitId: number;
  branch: string;
  data: TOutput;
}

/**
 * Convert a `LiveQueryDefinition` into an `AsyncGenerator` compatible with tRPC v11
 * `.subscription(async function* ({ input, ctx, signal }) { yield* liveSubscription(...); })`.
 */
export async function* toTrpcSubscription<TTx, TInput, TOutput, TAuth>(
  engine: KvistLiveEngine<TTx, TAuth>,
  def: LiveQueryDefinition<TTx, TInput, TOutput, TAuth>,
  opts: {
    input: TInput;
    auth: TAuth;
    branch?: string;
    pinnedCommit?: number | null;
    signal?: AbortSignal;
  },
): AsyncGenerator<TrpcLiveEvent<TOutput>> {
  const queue: Array<TrpcLiveEvent<TOutput> | Error> = [];
  let notify: (() => void) | null = null;
  let done = false;

  const push = (item: TrpcLiveEvent<TOutput> | Error) => {
    queue.push(item);
    if (notify) {
      const fn = notify;
      notify = null;
      fn();
    }
  };

  const subscriberId = `trpc_${randomBytes(6).toString("hex")}`;
  const subKey = "trpc_sub";

  const { commitId, patch, unsubscribe } = await engine.subscribe({
    subscriber: {
      id: subscriberId,
      sendBatch(batch: LiveCommitBatchMessage) {
        const p = batch.patches.find((x) => x.subKey === subKey);
        if (!p) return;
        if (p.status === "error") {
          push(new Error(p.error?.message ?? "Live query failed"));
        } else {
          push({
            commitId: batch.commitId,
            branch: batch.branch,
            data: p.data as TOutput,
          });
        }
      },
    },
    subKey,
    queryName: def.name,
    input: opts.input,
    auth: opts.auth,
    branch: opts.branch,
    pinnedCommit: opts.pinnedCommit,
  });

  const onAbort = () => {
    done = true;
    if (notify) {
      const fn = notify;
      notify = null;
      fn();
    }
  };
  opts.signal?.addEventListener("abort", onAbort, { once: true });

  try {
    if (patch.status === "error") {
      throw new Error(patch.error?.message ?? "Live query failed");
    }
    yield {
      commitId,
      branch: opts.branch ?? engine.defaultBranch,
      data: patch.data as TOutput,
    };

    while (!done && !opts.signal?.aborted) {
      if (queue.length === 0) {
        await new Promise<void>((resolve) => {
          notify = resolve;
        });
        continue;
      }
      const next = queue.shift()!;
      if (next instanceof Error) {
        throw next;
      }
      yield next;
    }
  } finally {
    opts.signal?.removeEventListener("abort", onAbort);
    await unsubscribe();
  }
}
