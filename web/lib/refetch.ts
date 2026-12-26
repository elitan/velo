import type { QueryClient, QueryFilters } from "@tanstack/react-query";

/**
 * Refetches the matching queries without cancelling a request that is already on
 * its way. Cancelling would mean that nothing ever arrives when changes come in
 * faster than the network can answer. Resolves when the new answers are in.
 */
export async function refetchInTurn(client: QueryClient, filters: QueryFilters): Promise<void> {
  // A request sent before the change may carry the old data, so let it finish first.
  const inFlight = client.getQueryCache().findAll({ ...filters, fetchStatus: "fetching" });
  await Promise.allSettled(inFlight.map((query) => query.promise));
  await client.invalidateQueries(filters, { cancelRefetch: false });
}
