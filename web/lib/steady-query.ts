import type { QueryClient, QueryFunctionContext, QueryKey } from "@tanstack/react-query";
import { inTurn } from "./in-turn";

/**
 * Options for a query with a large answer that every change makes stale. Plain
 * queries start over on each change, so it would stand still while changes keep
 * coming. This one makes its requests in turn, see `inTurn`.
 */
export function steadyQuery<T>(queryKey: QueryKey, request: (signal: AbortSignal) => Promise<T>) {
  let client: QueryClient | undefined;
  const { ask, setConnected } = inTurn(request, (answer) => client?.setQueryData(queryKey, answer));

  async function queryFn(context: Pick<QueryFunctionContext, "client">): Promise<T> {
    client = context.client;
    const query = client.getQueryCache().find({ queryKey, exact: true });
    const isFirst = query?.state.data === undefined;
    const answer = await ask();
    // A change during the first load doesn't ask again, and this answer counts as
    // fresh when it lands. It may be from before the change, so load it once more.
    if (isFirst && query?.state.isInvalidated) {
      setTimeout(() => void context.client.invalidateQueries({ queryKey, exact: true }));
    }
    return answer;
  }

  return { queryKey, queryFn, setConnected };
}

/**
 * Refetches every query and waits until `isThere`, or until all have an answer.
 * Only waiting for all could take forever: a change during a request starts it over.
 */
export async function refreshUntil(client: QueryClient, isThere: () => boolean): Promise<void> {
  let stop = () => {};
  const there = new Promise<void>((resolve) => {
    stop = client.getQueryCache().subscribe(() => {
      if (isThere()) resolve();
    });
  });
  try {
    await Promise.race([client.invalidateQueries(), there]);
  } finally {
    stop();
  }
}
