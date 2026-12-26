import { useCallback, useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import {
  api,
  useRealtime,
  type ExplorerMetadataInput,
  type ListBranchesOutput,
} from "northstack";
import { coalesce, type Coalesced } from "@/lib/coalesce";
import { refetchInTurn } from "@/lib/refetch";

/** KvistDB records every write as a commit. Row diffs, merges and live queries need that. */
export function useIsNativeEngine(): boolean {
  return api.system.overview.useQuery(null).storageDriver.startsWith("kvistdb");
}

/** The branches that advanced since the last event. The server sends a few of these a second at most. */
type CommitsEvent = Array<{ projectId: string; branch: string; commitId: number }>;

const EVENT = "kvist.commits";
const GAP_MS = 250;
/** Longer than the server waits between events, so a branch that is being written to isn't quiet. */
const QUIET_MS = 400;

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

/**
 * Runs after commits. Given a slug it follows that branch: at once for the first
 * commit, then again while they keep coming. Without one it follows the whole
 * project and waits for a quiet moment, because diffs and graphs cost the database
 * too much to redo during a stream of writes.
 *
 * Return a promise and the next run waits for it. Also runs when a dropped event
 * stream is back, since it may have missed some.
 */
export function useCommits(
  { projectId, slug }: { projectId: string; slug?: string },
  onCommit: () => unknown,
) {
  const request = useCoalesced(onCommit);
  const quiet = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(quiet.current), []);
  const status = useRealtime<CommitsEvent>(EVENT, (commits) => {
    const isOurs = commits.some(
      (c) => c.projectId === projectId && (slug === undefined || c.branch === slug),
    );
    if (!isOurs) return;
    if (slug !== undefined) return request();
    clearTimeout(quiet.current);
    quiet.current = setTimeout(request, QUIET_MS);
  });

  const wasOpen = useRef(false);
  useEffect(
    function catchUpAfterReconnect() {
      if (status !== "open") return;
      if (wasOpen.current) request();
      wasOpen.current = true;
    },
    [status, request],
  );
}

/**
 * Keeps table lists and rows fresh after a commit by anyone. Mounted once, in
 * the shell, so pages that aren't open are marked stale too. Commits on other
 * branches cost nothing.
 */
export function useExplorerSync() {
  const client = useQueryClient();
  const advanced = useRef(new Set<string>());

  const request = useCoalesced(() => {
    const changed = advanced.current;
    advanced.current = new Set();

    // Commits carry a slug, queries a branch id. Slugs never change.
    const list = client.getQueryData<ListBranchesOutput>(["branches", "list", {}]);
    const keys = new Map(
      list?.branches.map(({ branch }) => [branch.id, keyOf(branch.projectId, branch.slug)]),
    );
    return refetchInTurn(client, {
      queryKey: ["explorer"],
      predicate: ({ queryKey }) => {
        const key = keys.get((queryKey[2] as ExplorerMetadataInput).branchId);
        // A branch that isn't in the list yet may be the one that changed.
        return key === undefined || changed.has(key);
      },
    });
  });

  useRealtime<CommitsEvent>(EVENT, (commits) => {
    for (const { projectId, branch } of commits) advanced.current.add(keyOf(projectId, branch));
    request();
  });
}

function keyOf(projectId: string, slug: string): string {
  return `${projectId}/${slug}`;
}
