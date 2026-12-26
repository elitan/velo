import { useCallback, useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { api, call, type RealtimeStatus } from "northstack";
import { coalesce, type Coalesced } from "@/lib/coalesce";
import {
  isDiffCurrent,
  refetchAfterCommits,
  refetchInTurn,
  type CommitsEvent,
} from "@/lib/commit-refetch";
import { settle, type Settled } from "@/lib/settle";
import { useLive } from "./use-live";

/** KvistDB records every write as a commit. Row diffs and live queries need that. */
export function useIsNativeEngine(): boolean {
  return api.system.overview.useQuery(null).storageDriver.startsWith("kvistdb");
}

const EVENT = "kvist.commits";
const GAP_MS = 250;
/** Longer than the server waits between events, so a branch that is being written to isn't quiet. */
const QUIET_MS = 400;
const MAX_WAIT_MS = 5_000;

/** Every branch of a project, or only the ones with these slugs. */
type Scope = { projectId: string; slugs?: string[] };

function useCoalesced(job: () => unknown): () => void {
  const latest = useRef(job);
  latest.current = job;
  const runs = useRef<Coalesced>(undefined);
  useEffect(() => {
    const current = coalesce(() => latest.current(), GAP_MS);
    runs.current = current;
    return () => current.stop();
  }, []);
  return useCallback(() => runs.current?.request(), []);
}

/** Calls `request` after commits in scope. */
function useCommitEvents({ projectId, slugs }: Scope, request: () => void): RealtimeStatus {
  return useLive<CommitsEvent>(EVENT, (commits) => {
    const isOurs = commits.some(
      (c) => c.projectId === projectId && (slugs === undefined || slugs.includes(c.branch)),
    );
    if (isOurs) request();
  });
}

/** Calls `request` when the event stream opens, since commits may have been missed until then. */
function useCatchUp(status: RealtimeStatus, request: () => void) {
  // Nothing was missed if it was already open when this mounted.
  const isCaughtUp = useRef(status === "open");
  useEffect(() => {
    if (status !== "open") isCaughtUp.current = false;
    else if (!isCaughtUp.current) {
      isCaughtUp.current = true;
      request();
    }
  }, [status, request]);
}

/** Waits for a quiet moment, or a few seconds when the requests never stop. */
function useSettled(job: () => unknown): () => void {
  const run = useCoalesced(job);
  const settled = useRef<Settled>(undefined);
  useEffect(() => {
    const current = settle(run, QUIET_MS, MAX_WAIT_MS);
    settled.current = current;
    return () => current.stop();
  }, [run]);
  return useCallback(() => settled.current?.request(), []);
}

/**
 * Runs after commits: at once for the first, then again while they keep coming.
 * Return a promise and the next run waits for it.
 */
export function useCommits(scope: Scope, onCommit: () => unknown) {
  const request = useCoalesced(onCommit);
  useCatchUp(useCommitEvents(scope, request), request);
}

/** Runs once commits in scope settle. */
export function useSettledCommits(scope: Scope, job: () => unknown) {
  const request = useSettled(job);
  useCatchUp(useCommitEvents(scope, request), request);
}

/** Refetches the commit list once commits in scope settle. */
export function useCommitListSync(scope: Scope) {
  const client = useQueryClient();
  useSettledCommits(scope, () => refetchInTurn(client, { queryKey: ["branches", "commitDag"] }));
}

type Side = { id: string; slug: string };

/** Refetches the diff of two branches once the commits on them settle. */
export function useDiffSync(projectId: string, source: Side, target: Side | undefined) {
  const client = useQueryClient();
  const request = useSettled(() => refetchInTurn(client, { queryKey: ["branches", "dataDiff"] }));
  const slugs = target ? [source.slug, target.slug] : [];
  const hasAsked = useRef(false);
  const status = useCommitEvents({ projectId, slugs }, () => {
    hasAsked.current = true;
    request();
  });

  // Commits may have been missed before the stream opened, or while the first diff
  // was loading. A diff can take seconds, so don't ask for another without a reason.
  const sourceBranchId = source.id;
  const targetBranchId = target?.id;
  useEffect(
    function catchUpIfMoved() {
      if (status !== "open" || !targetBranchId) return;
      let isWanted = true;
      hasAsked.current = false;
      const input = { sourceBranchId, targetBranchId };
      isDiffCurrent(client, input, (input) => call("branches.diffCommits", input))
        .catch(() => false)
        .then((isCurrent) => {
          // A commit since then already asked for a diff that has everything before it too.
          if (isWanted && !isCurrent && !hasAsked.current) request();
        });
      return () => {
        isWanted = false;
      };
    },
    [client, status, sourceBranchId, targetBranchId, request],
  );
}

/**
 * Keeps what the cache knows about tables, diffs and commits right after a commit
 * by anyone. Mounted once, in the shell, so it covers pages that aren't open.
 * Commits on other branches don't refetch anything.
 */
export function useCommitSync() {
  const client = useQueryClient();
  const waiting = useRef(new Map<string, CommitsEvent[number]>());

  const request = useCoalesced(() => {
    const commits = [...waiting.current.values()];
    waiting.current.clear();
    return refetchAfterCommits(client, commits);
  });

  useLive<CommitsEvent>(EVENT, (commits) => {
    for (const commit of commits) {
      waiting.current.set(`${commit.projectId}/${commit.branch}`, commit);
    }
    request();
  });
}
