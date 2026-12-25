import { useRef, useEffect } from "react";
import { api, useRealtime } from "northstack";

/** KvistDB records every write as a commit. Row diffs, merges and live queries need that. */
export function useIsNativeEngine(): boolean {
  return api.system.overview.useQuery(null).storageDriver.startsWith("kvistdb");
}

type CommitEvent = { projectId: string; branch: string; commitId: number };

/**
 * Runs once per burst of commits, so a busy branch doesn't cause a refetch per
 * write. Follows the whole project, or one branch when given its slug.
 */
export function useCommits(
  { projectId, slug }: { projectId: string; slug?: string },
  onCommit: () => void,
) {
  const latest = useRef(onCommit);
  latest.current = onCommit;
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);
  useRealtime<CommitEvent>("kvist.commit", (event) => {
    if (event.projectId !== projectId || (slug !== undefined && event.branch !== slug)) return;
    clearTimeout(timer.current);
    timer.current = setTimeout(() => latest.current(), 250);
  });
}
