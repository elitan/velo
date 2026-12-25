/**
 * Shared live `kvistdb` test harness for ORM & migration runner compatibility tests.
 *
 * Spawns the real `kvistdb` binary with default per-branch password authentication enabled.
 */

import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { kvistdbBranches, type KvistBranches } from "@kvist/live";

export interface LiveKvistServer {
  readonly port: number;
  readonly dataDir: string;
  readonly branches: KvistBranches;
  readonly mainUrl: string;
  createBranch(name: string, from?: string): Promise<string>;
  stop(): Promise<void>;
}

async function waitForServer(
  proc: ReturnType<typeof Bun.spawn>,
  branches: KvistBranches,
  timeoutMs = 15_000,
): Promise<string> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    if (proc.exitCode !== null) {
      throw new Error(`kvistdb exited early with code ${proc.exitCode}`);
    }
    try {
      return await branches.url("main");
    } catch {
      await Bun.sleep(40);
    }
  }
  throw new Error("Timed out waiting for kvistdb to accept branch commands");
}

export async function startLiveKvistServer(prefix = "kvist-orm-compat-"): Promise<LiveKvistServer> {
  const dataDir = mkdtempSync(join(tmpdir(), prefix));
  const repoRoot = resolve(import.meta.dir, "../../..");
  const targetDir = process.env.CARGO_TARGET_DIR
    ? resolve(repoRoot, process.env.CARGO_TARGET_DIR)
    : join(repoRoot, "target");
  const binPath = join(targetDir, "debug/kvistdb");

  if (!existsSync(binPath)) {
    rmSync(dataDir, { recursive: true, force: true });
    throw new Error(
      `kvistdb binary not found at ${binPath}. Run \`cargo build -p kvist-db --bin kvistdb\` first.`,
    );
  }

  // Let kvistdb pick an ephemeral port (`127.0.0.1:0`) to avoid TOCTOU port races,
  // and avoid unread stdout/stderr pipes that can deadlock on Linux 64 KB pipe buffers.
  const proc = Bun.spawn([binPath, "--data-dir", dataDir, "--listen", "127.0.0.1:0"], {
    stdout: "ignore",
    stderr: "inherit",
  });

  const branches = kvistdbBranches({ dataDir });
  let mainUrl: string;
  try {
    mainUrl = await waitForServer(proc, branches);
  } catch (err) {
    try {
      proc.kill();
      await proc.exited;
    } catch {
      // ignore
    }
    rmSync(dataDir, { recursive: true, force: true });
    throw err;
  }

  const port = Number(new URL(mainUrl).port);

  return {
    port,
    dataDir,
    branches,
    mainUrl,
    createBranch: (name: string, from = "main") => branches.create(name, { from }),
    stop: async () => {
      try {
        proc.kill();
        await proc.exited;
      } catch {
        // ignore
      }
      rmSync(dataDir, { recursive: true, force: true });
    },
  };
}
