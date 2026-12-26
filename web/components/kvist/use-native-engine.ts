import { useCallback, useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { api, useRealtime } from "northstack";
import { coalesce, type Coalesced } from "@/lib/coalesce";
import { refetchAfterCommits, type CommitsEvent } from "@/lib/commit-refetch";
import { settle, type Settled } from "@/lib/settle";

/** KvistDB records every write as a commit. Row diffs, merges and live queries need that. */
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

/** Calls `request` after commits in scope, and when the event stream opens, since it may have missed some. */
function useCommitEvents({ projectId, slugs }: Scope, request: () => void) {
  const status = useRealtime<CommitsEvent>(EVENT, (commits) => {
    const isOurs = commits.some(
      (c) => c.projectId === projectId && (slugs === undefined || slugs.includes(c.branch)),
    );
    if (isOurs) request();
  });

  // Nothing was missed if it was already open when this mounted.
  const isCaughtUp = useRef(status === "open");
  useEffect(
    function catchUpOnOpen() {
      if (status !== "open") isCaughtUp.current = false;
      else if (!isCaughtUp.current) {
        isCaughtUp.current = true;
        request();
      }
    },
    [status, request],
  );
}

/**
 * Runs after commits: at once for the first, then again while they keep coming.
 * Return a promise and the next run waits for it.
 */
export function useCommits(scope: Scope, onCommit: () => unknown) {
  useCommitEvents(scope, useCoalesced(onCommit));
}

/**
 * Like `useCommits`, for answers that cost the database a lot, such as diffs.
 * Waits for a quiet moment, or a few seconds when the writes never stop.
 */
export function useSettledCommits(scope: Scope, onCommit: () => unknown) {
  const run = useCoalesced(onCommit);
  const settled = useRef<Settled>(undefined);
  useEffect(() => {
    const current = settle(run, QUIET_MS, MAX_WAIT_MS);
    settled.current = current;
    return () => current.stop();
  }, [run]);
  useCommitEvents(
    scope,
    useCallback(() => settled.current?.request(), []),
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

  useRealtime<CommitsEvent>(EVENT, (commits) => {
    for (const commit of commits) {
      waiting.current.set(`${commit.projectId}/${commit.branch}`, commit);
    }
    request();
  });
}
