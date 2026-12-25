/**
 * React hooks for `@kvist/react`:
 * - `<KvistLiveProvider />`
 * - `useLiveQuery(queryName, input)`
 * - `useLiveMutation(mutateFn, { optimisticUpdate })`
 * - `useKvistDevState()`
 */

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import {
  KvistLiveClient,
  makeSubKey,
  type DevToolsSnapshot,
  type OptimisticStoreHandle,
  type QuerySnapshot,
} from "./store";

const KvistClientContext = createContext<KvistLiveClient | null>(null);

export interface KvistLiveProviderProps {
  url?: string;
  client?: KvistLiveClient;
  children: ReactNode;
}

export function KvistLiveProvider({ url, client: externalClient, children }: KvistLiveProviderProps) {
  const client = useMemo(() => {
    if (externalClient) return externalClient;
    if (!url) {
      throw new Error("<KvistLiveProvider> requires either `url` or `client`");
    }
    return new KvistLiveClient({ url, autoConnect: false });
  }, [externalClient, url]);

  useEffect(() => {
    if (externalClient) return;
    client.open();
    return () => client.close();
  }, [client, externalClient]);

  return <KvistClientContext.Provider value={client}>{children}</KvistClientContext.Provider>;
}

export function useKvistClient(): KvistLiveClient {
  const client = useContext(KvistClientContext);
  if (!client) {
    throw new Error("useLiveQuery / useLiveMutation must be used inside <KvistLiveProvider>");
  }
  return client;
}

/**
 * Subscribe to a KvistDB reactive backend query.
 *
 * - Zero manual cache keys or `invalidateQueries(...)` boilerplate.
 * - Multiple `useLiveQuery` hooks on the same page advance atomically to the same `CommitId`.
 * - Automatically rewinds when scrubbing `<KvistDevTools />` time-travel or switching branches!
 */
export function useLiveQuery<TOutput = unknown, TInput = unknown>(
  queryName: string,
  input?: TInput,
): QuerySnapshot<TOutput> {
  const client = useKvistClient();
  const subKey = useMemo(() => makeSubKey(queryName, input), [queryName, input]);

  const subscribe = useCallback(
    (onStoreChange: () => void) => client.subscribeQuery(queryName, input, onStoreChange),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [client, subKey],
  );

  const getSnapshot = useCallback(
    () => client.getQuerySnapshot<TOutput>(queryName, input),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [client, subKey],
  );

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

export interface LiveMutationOptions<TInput> {
  optimisticUpdate?: (store: OptimisticStoreHandle, input: TInput) => void;
}

/**
 * Execute a mutation with commit-ID-aware optimistic updates.
 * The optimistic overlay clears automatically once the server pushes `commitId >= result.commitId`!
 */
export function useLiveMutation<TInput, TResult extends { commitId?: number }>(
  mutateFn: (input: TInput) => Promise<TResult>,
  opts?: LiveMutationOptions<TInput>,
) {
  const client = useKvistClient();
  const [isPending, setIsPending] = useState(false);
  const [error, setError] = useState<Error | null>(null);

  const mutate = useCallback(
    async (input: TInput): Promise<TResult> => {
      setIsPending(true);
      setError(null);
      const opt = opts?.optimisticUpdate
        ? client.beginOptimistic((store) => opts.optimisticUpdate!(store, input))
        : null;
      try {
        const res = await mutateFn(input);
        if (opt) {
          if (typeof res?.commitId === "number") {
            opt.resolveAtCommit(res.commitId);
          } else {
            opt.rollback();
          }
        }
        return res;
      } catch (err) {
        opt?.rollback();
        const e = err instanceof Error ? err : new Error(String(err));
        setError(e);
        throw e;
      } finally {
        setIsPending(false);
      }
    },
    [client, mutateFn, opts],
  );

  return { mutate, isPending, error };
}

export function useKvistDevState(): DevToolsSnapshot & {
  refresh: (limit?: number) => void;
  setTimeTravel: (commitId: number | null) => void;
  setBranch: (branch: string) => void;
  forkBranch: (newBranch: string, commitId: number) => Promise<{ branch: string; commitId: number }>;
} {
  const client = useKvistClient();
  const state = useSyncExternalStore(
    useCallback((cb) => client.subscribeDevState(cb), [client]),
    useCallback(() => client.getDevState(), [client]),
    useCallback(() => client.getDevState(), [client]),
  );

  return {
    ...state,
    refresh: useCallback((limit?: number) => client.refreshDevState(limit), [client]),
    setTimeTravel: useCallback((cid: number | null) => client.setTimeTravel(cid), [client]),
    setBranch: useCallback((br: string) => client.setBranch(br), [client]),
    forkBranch: useCallback(
      (br: string, cid: number) => client.forkBranch(br, cid),
      [client],
    ),
  };
}
