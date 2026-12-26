/** Turns messages into WebSocket text. Internal: not exported from the package. */

import type { LiveQueryPatch, ServerToClientMessage } from "./types";

/** One evaluation of a live query. `json` is filled in for the first client that shares it. */
export interface SharedResult {
  json?: string;
}

/**
 * The evaluation behind each patch that goes to more than one client. Keyed by patch, not by its
 * data: two evaluations (such as for two users) may return the same object with other contents.
 */
const sharedResults = new WeakMap<LiveQueryPatch, SharedResult>();

/** `patch` holds the result of `evaluation`, and so do the patches of other clients. */
export function sharePatch(patch: LiveQueryPatch, evaluation: SharedResult): void {
  sharedResults.set(patch, evaluation);
}

function encodePatch(patch: LiveQueryPatch): string {
  const shared = sharedResults.get(patch);
  // A client can leave out `subKey`. Then the patch has none either.
  if (!shared || typeof patch.subKey !== "string") return JSON.stringify(patch);
  if (shared.json === undefined) {
    // Only `subKey` differs between clients.
    const { subKey: _, ...result } = patch;
    shared.json = JSON.stringify(result).slice(1);
  }
  return `{"subKey":${JSON.stringify(patch.subKey)},${shared.json}`;
}

/** Same text as `JSON.stringify(msg)`, but a result that many clients share is encoded only once. */
export function encodeMessage(msg: ServerToClientMessage): string {
  if (msg.type !== "batch") return JSON.stringify(msg);
  const { patches, ...head } = msg;
  return `${JSON.stringify(head).slice(0, -1)},"patches":[${patches.map(encodePatch).join(",")}]}`;
}
