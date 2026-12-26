import { useEffect, useRef } from "react";
import { useQueryClient, useSuspenseQuery, type QueryClient } from "@tanstack/react-query";
import { api, RpcClientError, type BranchListItem } from "northstack";
import { statusLabel } from "./status";

type Procedure<I, O> = { name: string; call: (input: I) => Promise<O> };

export function liveKey(procedure: { name: string }, input: unknown) {
  return [...procedure.name.split("."), input];
}

export function isAwake(view: BranchListItem): boolean {
  return view.branch.status === "running";
}

/**
 * The server wakes a sleeping branch to answer these queries. The page can be a
 * moment behind the idle reaper, so ask for the state right before each call.
 */
async function assertAwake(client: QueryClient, id: string) {
  const view = await api.branches.get.call({ id });
  if (isAwake(view)) return;
  client.setQueryData(["branches", "get", { id }], view);
  const { slug, status } = view.branch;
  throw new RpcClientError("branches.get", 409, {
    code: "CONFLICT",
    message: `${slug} is ${statusLabel(status).toLowerCase()}. Wake it to load this.`,
  });
}

/**
 * Reads from running branches without ever waking one. While a branch sleeps,
 * the last answer stays on screen and nothing refetches. Render it inside a
 * `LiveGate`, which asks before the first load.
 */
export function useLiveQuery<I, O>(
  procedure: Procedure<I, O>,
  input: I,
  branches: BranchListItem[],
  {
    pollMs,
    manual = false,
  }: {
    pollMs?: number;
    /** Only refetch when asked, for answers that are expensive to compute. */
    manual?: boolean;
  } = {},
) {
  const client = useQueryClient();
  const awake = branches.every(isAwake);
  const query = useSuspenseQuery<O, Error>({
    queryKey: liveKey(procedure, input),
    queryFn: async () => {
      await Promise.all(branches.map(({ branch }) => assertAwake(client, branch.id)));
      return procedure.call(input);
    },
    // Static queries ignore the refetch that follows every mutation.
    staleTime: awake && !manual ? 10_000 : "static",
    refetchInterval: awake && pollMs !== undefined ? pollMs : false,
  });

  const wasAwake = useRef(awake);
  const { refetch } = query;
  useEffect(
    function catchUpAfterWake() {
      if (awake && !wasAwake.current && !manual) void refetch();
      wasAwake.current = awake;
    },
    [awake, manual, refetch],
  );
  return query;
}
