/**
 * Branch management, outside SQL.
 *
 * A connection only ever sees its own branch, so listing, creating and opening branches goes
 * through a separate interface. `kvistdbBranches()` talks to a local `kvistdb` over the same Unix
 * socket as the `kvistdb branch` commands.
 */

import {
  chmodSync,
  existsSync,
  mkdtempSync,
  realpathSync,
  rmdirSync,
  statSync,
  symlinkSync,
  unlinkSync,
} from "node:fs";
import net from "node:net";
import { homedir, tmpdir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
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

const SOCKET_FILE = "kvistdb.sock";
const MAX_SOCKET_PATH = process.platform === "linux" ? 107 : 103;
const TIMEOUT_MS = 30_000;

/** Same default as the `kvistdb` command. */
function defaultDataDir(): string {
  return existsSync("kvistdb-data") ? "kvistdb-data" : join(homedir(), ".kvist/data");
}

interface SocketTarget {
  connectPath: string;
  displayPath: string;
  cleanup(): void;
}

/**
 * Only place ephemeral symlink directories inside an absolute parent directory where another user
 * cannot rename or replace our `0700` child directory:
 * - owned by our effective UID and not group/world-writable (`mode & 0o022 === 0`), or
 * - sticky (`0o1000`) and owned by root or our effective UID (such as `/tmp`).
 */
function isSafeTempParent(dir: string): boolean {
  if (!isAbsolute(dir)) return false;
  try {
    const st = statSync(dir);
    if (!st.isDirectory()) return false;
    const mode = st.mode & 0o7777;
    const euid = typeof process.geteuid === "function" ? process.geteuid() : undefined;
    const privateToOwner = (mode & 0o022) === 0 && (euid === undefined || st.uid === euid);
    const stickyShared =
      (mode & 0o1000) !== 0 && (st.uid === 0 || euid === undefined || st.uid === euid);
    return privateToOwner || stickyShared;
  } catch {
    return false;
  }
}

/**
 * Unix domain socket paths are capped at ~104 bytes (`sun_path`). When `dataDir/kvistdb.sock`
 * exceeds that limit, connect through a private (`0700`) temporary symlink and remove it right
 * after the connect attempt finishes.
 */
function resolveSocketTarget(dataDir: string): SocketTarget {
  // Avoid `path.join`, which lexically collapses `..` before the kernel can resolve symlinks.
  const displayPath = dataDir.endsWith("/") ? `${dataDir}${SOCKET_FILE}` : `${dataDir}/${SOCKET_FILE}`;
  const noop = () => {};
  if (Buffer.byteLength(displayPath, "utf8") <= MAX_SOCKET_PATH) {
    return { connectPath: displayPath, displayPath, cleanup: noop };
  }

  // Use POSIX `realpath(3)` (`realpathSync.native`) so symlinks are resolved BEFORE `..`
  // (JS `realpathSync` / `path.resolve` collapse `..` lexically first, diverging from Rust).
  let resolvedDir: string;
  try {
    resolvedDir = realpathSync.native(dataDir);
  } catch {
    resolvedDir = resolve(dataDir);
  }
  const resolvedSock = join(resolvedDir, SOCKET_FILE);
  if (Buffer.byteLength(resolvedSock, "utf8") <= MAX_SOCKET_PATH) {
    return { connectPath: resolvedSock, displayPath, cleanup: noop };
  }

  const candidates = [process.env.XDG_RUNTIME_DIR, tmpdir(), "/tmp"].filter(
    (dir, idx, arr): dir is string =>
      typeof dir === "string" && dir.length > 0 && arr.indexOf(dir) === idx && isSafeTempParent(dir),
  );
  let lastErr: unknown;
  for (const base of candidates) {
    // mkdtempSync appends 6 random characters to the "kv-" prefix.
    const sample = join(base, "kv-000000", "d", SOCKET_FILE);
    if (Buffer.byteLength(sample, "utf8") > MAX_SOCKET_PATH) continue;
    let tmpDir: string | undefined;
    try {
      tmpDir = mkdtempSync(join(base, "kv-"));
      chmodSync(tmpDir, 0o700);
      const linkPath = join(tmpDir, "d");
      symlinkSync(resolvedDir, linkPath);
      const connectPath = join(linkPath, SOCKET_FILE);
      if (Buffer.byteLength(connectPath, "utf8") > MAX_SOCKET_PATH) {
        unlinkSync(linkPath);
        rmdirSync(tmpDir);
        continue;
      }
      let cleaned = false;
      const cleanup = () => {
        if (cleaned) return;
        cleaned = true;
        try {
          unlinkSync(linkPath);
        } catch {
          // ignore
        }
        try {
          rmdirSync(tmpDir!);
        } catch {
          // ignore
        }
      };
      return { connectPath, displayPath, cleanup };
    } catch (err) {
      lastErr = err;
      if (tmpDir) {
        try {
          unlinkSync(join(tmpDir, "d"));
        } catch {
          // ignore
        }
        try {
          rmdirSync(tmpDir);
        } catch {
          // ignore
        }
      }
    }
  }
  const detail = lastErr instanceof Error ? lastErr.message : "no short temporary directory available";
  throw new Error(`Cannot reach kvistdb on ${displayPath}: ${detail}`);
}

function request<T>(dataDir: string, command: Record<string, unknown>): Promise<T> {
  return new Promise<T>((resolvePromise, reject) => {
    let target: SocketTarget;
    try {
      target = resolveSocketTarget(dataDir);
    } catch (err) {
      reject(err);
      return;
    }
    let socket: net.Socket;
    try {
      socket = net.connect({ path: target.connectPath });
    } catch (err) {
      target.cleanup();
      reject(
        new Error(
          `Cannot reach kvistdb on ${target.displayPath}: ${err instanceof Error ? err.message : String(err)}`,
        ),
      );
      return;
    }
    let reply = "";
    socket.setEncoding("utf8");
    socket.setTimeout(TIMEOUT_MS, () => socket.destroy(new Error("kvistdb did not answer in time")));
    socket.on("connect", () => {
      target.cleanup();
      socket.write(`${JSON.stringify(command)}\n`);
    });
    socket.on("data", (chunk) => {
      reply += chunk;
      if (!reply.endsWith("\n")) return;
      socket.end();
      try {
        const msg = JSON.parse(reply) as { ok?: T; error?: string };
        if (msg.error !== undefined) reject(new Error(msg.error));
        else resolvePromise(msg.ok as T);
      } catch (err) {
        reject(err);
      }
    });
    socket.on("error", (err) => {
      target.cleanup();
      reject(new Error(`Cannot reach kvistdb on ${target.displayPath}: ${err.message}`));
    });
    // No effect if a reply was already handled.
    socket.on("close", () => {
      target.cleanup();
      reject(new Error("kvistdb closed the connection without an answer"));
    });
  });
}

/**
 * Branches of a `kvistdb` running on this machine.
 *
 * Whoever can use this can open every branch, so keep it in your backend. Give agents only the
 * connection string of their own branch.
 */
export function kvistdbBranches(opts: { dataDir?: string } = {}): KvistBranches {
  const dataDir = opts.dataDir ?? defaultDataDir();
  const send = <T>(command: Record<string, unknown>) => request<T>(dataDir, command);
  return {
    list: () => send({ op: "list" }),
    url: (name) => send({ op: "url", name }),
    create: (name, { from, atCommit }) => send({ op: "create", name, from, at_commit: atCommit }),
    commits: (name, limit) => send({ op: "commits", name, limit }),
    reset: async (name, { from }) => void (await send({ op: "reset", name, from })),
    delete: async (name) => void (await send({ op: "delete", name })),
  };
}
