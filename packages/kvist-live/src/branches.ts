/**
 * Branch management, outside SQL.
 *
 * A connection only ever sees its own branch, so listing, creating and opening branches goes
 * through a separate interface. `kvistdbBranches()` talks to a local `kvistdb` over the same Unix
 * socket as the `kvistdb branch` commands.
 */

import { existsSync } from "node:fs";
import net from "node:net";
import { homedir } from "node:os";
import { join } from "node:path";
import type { KvistBranchInfo, KvistCommitInfo } from "./types";

export interface KvistBranches {
  list(): Promise<KvistBranchInfo[]>;
  /** Connection string for one branch. */
  url(name: string): Promise<string>;
  /** Create a branch and return its connection string. `atCommit` must be in `from`'s history. */
  create(name: string, opts: { from: string; atCommit?: number }): Promise<string>;
  /** Newest commits first. */
  commits(name: string, limit: number): Promise<KvistCommitInfo[]>;
  /** Make `name` a fresh copy of `from`. */
  reset(name: string, opts: { from: string }): Promise<void>;
  delete(name: string): Promise<void>;
}

const TIMEOUT_MS = 30_000;

/** Same default as the `kvistdb` command. */
function defaultDataDir(): string {
  return existsSync("kvistdb-data") ? "kvistdb-data" : join(homedir(), ".kvist/data");
}

function request<T>(socketPath: string, command: Record<string, unknown>): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const socket = net.connect({ path: socketPath });
    let reply = "";
    socket.setEncoding("utf8");
    socket.setTimeout(TIMEOUT_MS, () => socket.destroy(new Error("kvistdb did not answer in time")));
    socket.on("connect", () => socket.write(`${JSON.stringify(command)}\n`));
    socket.on("data", (chunk) => {
      reply += chunk;
      if (!reply.endsWith("\n")) return;
      socket.end();
      try {
        const msg = JSON.parse(reply) as { ok?: T; error?: string };
        if (msg.error !== undefined) reject(new Error(msg.error));
        else resolve(msg.ok as T);
      } catch (err) {
        reject(err);
      }
    });
    socket.on("error", (err) =>
      reject(new Error(`Cannot reach kvistdb on ${socketPath}: ${err.message}`)),
    );
    // No effect if a reply was already handled.
    socket.on("close", () => reject(new Error("kvistdb closed the connection without an answer")));
  });
}

/**
 * Branches of a `kvistdb` running on this machine.
 *
 * Whoever can use this can open every branch, so keep it in your backend. Give agents only the
 * connection string of their own branch.
 */
export function kvistdbBranches(opts: { dataDir?: string } = {}): KvistBranches {
  const socketPath = join(opts.dataDir ?? defaultDataDir(), "kvistdb.sock");
  const send = <T>(command: Record<string, unknown>) => request<T>(socketPath, command);
  return {
    list: () => send({ op: "list" }),
    url: (name) => send({ op: "url", name }),
    create: (name, { from, atCommit }) => send({ op: "create", name, from, at_commit: atCommit }),
    commits: (name, limit) => send({ op: "commits", name, limit }),
    reset: async (name, { from }) => void (await send({ op: "reset", name, from })),
    delete: async (name) => void (await send({ op: "delete", name })),
  };
}
