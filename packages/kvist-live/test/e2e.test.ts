import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { Kysely, PostgresDialect, sql } from "kysely";
import { Pool } from "pg";
import {
  createKvistLive,
  kvistdbBranches,
  kyselyAdapter,
  pgPoolAdapter,
  surviveLostConnections,
  toTrpcSubscription,
  KvistLiveSession,
  type KvistBranches,
  type LiveCommitBatchMessage,
} from "../src/index";
import { KvistLiveClient } from "../../kvist-react/src/store";

interface Database {
  org_members: {
    id: number;
    org_id: string;
    user_id: string;
    role: string;
  };
  orders: {
    id: number;
    org_id: string;
    customer: string;
    total_cents: number;
    status: string;
    internal_note: string;
  };
  notifications: {
    id: number;
    org_id: string;
    body: string;
    unread: boolean;
  };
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

async function spawnKvistdb(dataDir: string): Promise<{
  proc: ReturnType<typeof Bun.spawn>;
  branches: KvistBranches;
  connectionString: string;
}> {
  const repoRoot = resolve(import.meta.dir, "../../..");
  const targetDir = process.env.CARGO_TARGET_DIR
    ? resolve(repoRoot, process.env.CARGO_TARGET_DIR)
    : join(repoRoot, "target");
  const binPath = join(targetDir, "debug/kvistdb");

  if (!existsSync(binPath)) {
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
  try {
    const connectionString = await waitForServer(proc, branches);
    return { proc, branches, connectionString };
  } catch (err) {
    try {
      proc.kill();
      await proc.exited;
    } catch {
      // ignore
    }
    throw err;
  }
}

async function waitFor(predicate: () => boolean, timeoutMs = 5_000, label = "condition"): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    if (predicate()) return;
    await Bun.sleep(20);
  }
  throw new Error(`Timed out waiting for: ${label}`);
}

describe("KvistDB End-to-End Convex-Grade Reactive Stack (Rust kvistdb + Kysely + @kvist/live + @kvist/react)", () => {
  let tempDir: string;
  let kvistProc: ReturnType<typeof Bun.spawn> | undefined;
  let connectionString: string;
  let branches: KvistBranches;
  let pool: Pool;
  let db: Kysely<Database> | undefined;

  beforeAll(async () => {
    tempDir = mkdtempSync(join(tmpdir(), "kvist-live-e2e-"));
    const started = await spawnKvistdb(tempDir);
    kvistProc = started.proc;
    branches = started.branches;
    connectionString = started.connectionString;
    pool = new Pool({ connectionString, max: 10 });
    db = new Kysely<Database>({
      dialect: new PostgresDialect({ pool }),
    });

    // Seed schema & indexed tables
    await pool.query(`
      CREATE TABLE org_members (
        id INT PRIMARY KEY,
        org_id TEXT NOT NULL,
        user_id TEXT NOT NULL,
        role TEXT NOT NULL
      );
      CREATE INDEX idx_org_members_org ON org_members (org_id);

      CREATE TABLE orders (
        id INT PRIMARY KEY,
        org_id TEXT NOT NULL,
        customer TEXT NOT NULL,
        total_cents INT NOT NULL,
        status TEXT NOT NULL,
        internal_note TEXT NOT NULL
      );
      CREATE INDEX idx_orders_org ON orders (org_id);

      CREATE TABLE notifications (
        id INT PRIMARY KEY,
        org_id TEXT NOT NULL,
        body TEXT NOT NULL,
        unread BOOL NOT NULL
      );
      CREATE INDEX idx_notifs_org ON notifications (org_id);

      INSERT INTO org_members VALUES
        (1, 'org_a', 'alice', 'admin'),
        (2, 'org_b', 'bob', 'admin');

      INSERT INTO orders VALUES
        (100, 'org_a', 'Acme Co', 5000, 'open', 'v1'),
        (200, 'org_b', 'Beta LLC', 9000, 'open', 'v1');

      INSERT INTO notifications VALUES
        (1, 'org_a', 'Welcome', true);
    `);
  }, 30_000);

  afterAll(async () => {
    try {
      await db?.destroy();
    } catch {
      // ignore
    }
    try {
      kvistProc?.kill();
      if (kvistProc) await kvistProc.exited;
    } catch {
      // ignore
    }
    if (tempDir) rmSync(tempDir, { recursive: true, force: true });
  });

  it("delivers whole-function Kysely reactivity, isolation, no-op suppression, atomic batches, optimistic UI, permissions, time-travel & branching", async () => {
    const fullScanWarnings: Array<{ queryName: string; tables: string[] }> = [];
    const engine = createKvistLive<import("kysely").Transaction<Database>, { userId: string }>({
      runner: kyselyAdapter(db!),
      connectionString,
      branches,
      connect: (url) =>
        kyselyAdapter(
          new Kysely<Database>({
            dialect: new PostgresDialect({ pool: new Pool({ connectionString: url, max: 5 }) }),
          }),
        ),
      onFullTableScan: (info) =>
        fullScanWarnings.push({ queryName: info.queryName, tables: info.tables }),
    });

    // Query 1: Multi-query Kysely handler (auth/RBAC + indexed orders + TS math)
    // Notice ZERO casts — `trx` is fully typed as `Transaction<Database>`!
    const dashboardQuery = engine.defineQuery(
      "orders.dashboard",
      async ({ trx, input, auth }: { trx: import("kysely").Transaction<Database>; input: { orgId: string }; auth: { userId: string } }) => {
        const member = await trx
          .selectFrom("org_members")
          .select(["role"])
          .where("org_id", "=", input.orgId)
          .where("user_id", "=", auth.userId)
          .executeTakeFirst();

        if (!member) {
          const err = new Error("Forbidden") as Error & { code?: string };
          err.code = "FORBIDDEN";
          throw err;
        }

        const orders = await trx
          .selectFrom("orders")
          .select(["id", "customer", "total_cents", "status"])
          .where("org_id", "=", input.orgId)
          .orderBy("id", "asc")
          .execute();

        const openTotal = orders
          .filter((o) => o.status === "open")
          .reduce((sum, o) => sum + Number(o.total_cents), 0);

        return {
          role: member.role,
          orders: orders.map((o) => ({
            id: Number(o.id),
            customer: o.customer,
            totalCents: Number(o.total_cents),
            status: o.status,
          })),
          openTotal,
        };
      },
      { authKey: (auth) => auth.userId },
    );

    // Query 1b: Deterministic commit-pinned NOW() query (tests time-travel NOW() without making no-op hash time-dependent!)
    engine.defineQuery<null, string>("system.clock", async ({ trx }) => {
      const nowRes = await sql<{ ts: Date | string }>`SELECT NOW() AS ts`.execute(trx);
      const raw = nowRes.rows[0]?.ts;
      return raw instanceof Date ? raw.toISOString() : String(raw ?? "");
    });

    // Query 2: Unread notification count on the same page (tests atomic commit batching!)
    engine.defineQuery<{ orgId: string }, { count: number }>(
      "notifications.unreadCount",
      async ({ trx, input }) => {
        const rows = await trx
          .selectFrom("notifications")
          .select(["id", "unread"])
          .where("org_id", "=", input.orgId)
          .execute();
        return { count: rows.filter((r) => Boolean(r.unread)).length };
      },
      { shared: true },
    );

    // Query 3: Intentionally unindexed query to verify full-table-scan dev warning + manual tag!
    engine.defineQuery<null, { count: number }>(
      "orders.expensiveScan",
      async ({ trx, dependsOn }) => {
        dependsOn("manual:refresh");
        const rows = await trx
          .selectFrom("orders")
          .select(["id"])
          .where("total_cents", ">", 1000)
          .execute();
        return { count: rows.length };
      },
    );

    await engine.start();

    // Spin up a real Bun WebSocket server hosting KvistLiveSession!
    const sessions = new WeakMap<object, KvistLiveSession<any, { userId: string }>>();
    const wsServer = Bun.serve<{ userId: string }>({
      port: 0,
      fetch(req, server) {
        const url = new URL(req.url);
        const userId = url.searchParams.get("user") ?? "alice";
        if (server.upgrade(req, { data: { userId } })) return;
        return new Response("ok");
      },
      websocket: {
        open(ws) {
          const sess = new KvistLiveSession(engine, ws, {
            auth: { userId: ws.data.userId },
            allowDevTools: true,
          });
          sessions.set(ws, sess);
        },
        message(ws, msg) {
          const sess = sessions.get(ws);
          if (sess) void sess.handleRawMessage(msg as string | Uint8Array);
        },
        close(ws) {
          const sess = sessions.get(ws);
          if (sess) void sess.close();
        },
      },
    });

    const aliceClient = new KvistLiveClient({
      url: `ws://127.0.0.1:${wsServer.port}/?user=alice`,
    });
    const aliceClient2 = new KvistLiveClient({
      url: `ws://127.0.0.1:${wsServer.port}/?user=alice`,
    });

    const unsubDash = aliceClient.subscribeQuery("orders.dashboard", { orgId: "org_a" }, () => {});
    const unsubUnread = aliceClient.subscribeQuery("notifications.unreadCount", { orgId: "org_a" }, () => {});
    const unsubClock = aliceClient.subscribeQuery("system.clock", null, () => {});
    // Second tab for Alice subscribes to identical query -> must deduplicate to 1 ReadSet!
    const unsubDash2 = aliceClient2.subscribeQuery("orders.dashboard", { orgId: "org_a" }, () => {});

    await waitFor(
      () =>
        aliceClient.getQuerySnapshot("orders.dashboard", { orgId: "org_a" }).status === "ok" &&
        aliceClient.getQuerySnapshot("notifications.unreadCount", { orgId: "org_a" }).status === "ok" &&
        aliceClient.getQuerySnapshot("system.clock", null).status === "ok" &&
        aliceClient2.getQuerySnapshot("orders.dashboard", { orgId: "org_a" }).status === "ok",
      5_000,
      "initial snapshots",
    );

    const snapBefore = aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" });
    expect(snapBefore.data.openTotal).toBe(5000);
    expect(snapBefore.data.role).toBe("admin");
    expect(aliceClient.getQuerySnapshot<any>("notifications.unreadCount", { orgId: "org_a" }).data.count).toBe(1);
    // 2 tabs subscribed to orders.dashboard (deduped via authKey) + unreadCount + clock = 3 shared ReadSets!
    expect(engine.metrics.activeSharedSubscriptions).toBe(3);
    const cBefore = snapBefore.commitId!;
    const dbNowBefore = aliceClient.getQuerySnapshot<string>("system.clock", null).data!;

    // --- 2. Unrelated write in org_b: ZERO re-executions & ZERO batches for Alice! ---
    const execsBeforeOrgB = engine.metrics.executions;
    const batchesBeforeOrgB = engine.metrics.batchesSent;
    await engine.mutate(async (trx) => {
      await trx
        .insertInto("orders")
        .values({
          id: 201,
          org_id: "org_b",
          customer: "Gamma",
          total_cents: 4200,
          status: "open",
          internal_note: "b-only",
        })
        .execute();
    });
    await Bun.sleep(150);
    expect(engine.metrics.executions).toBe(execsBeforeOrgB);
    expect(engine.metrics.batchesSent).toBe(batchesBeforeOrgB);

    // --- 3. No-op suppression: update an unselected column (`internal_note`) on org_a ---
    const suppressedBefore = engine.metrics.suppressedNoOps;
    const batchesBeforeNoOp = engine.metrics.batchesSent;
    await engine.mutate(async (trx) => {
      await trx
        .updateTable("orders")
        .set({ internal_note: "v2-unselected" })
        .where("id", "=", 100)
        .execute();
    });
    await waitFor(
      () => engine.metrics.suppressedNoOps > suppressedBefore,
      5_000,
      "no-op suppression",
    );
    expect(engine.metrics.batchesSent).toBe(batchesBeforeNoOp);

    // --- 4. Optimistic update + Atomic multi-query commit batch (ZERO UI tearing!) ---
    const opt = aliceClient.beginOptimistic((store) => {
      store.update<any>("orders.dashboard", { orgId: "org_a" }, (prev) => ({
        ...prev,
        openTotal: 0,
        orders: prev.orders.map((o: any) => (o.id === 100 ? { ...o, status: "paid" } : o)),
      }));
    });
    const optSnap = aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" });
    expect(optSnap.isOptimistic).toBe(true);
    expect(optSnap.data.openTotal).toBe(0);

    // Single transaction mutates BOTH orders AND notifications!
    const mutRes = await engine.mutate(async (trx) => {
      await trx.updateTable("orders").set({ status: "paid" }).where("id", "=", 100).execute();
      await trx
        .insertInto("notifications")
        .values({ id: 2, org_id: "org_a", body: "Order 100 paid!", unread: true })
        .execute();
    });
    opt.resolveAtCommit(mutRes.commitId);

    await waitFor(
      () => {
        const d = aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" });
        const u = aliceClient.getQuerySnapshot<any>("notifications.unreadCount", { orgId: "org_a" });
        return !d.isOptimistic && d.commitId === mutRes.commitId && u.commitId === mutRes.commitId;
      },
      5_000,
      "atomic batch & optimistic clear",
    );
    expect(aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).data.openTotal).toBe(0);
    expect(aliceClient.getQuerySnapshot<any>("notifications.unreadCount", { orgId: "org_a" }).data.count).toBe(2);

    // --- 5. Permission revocation in org_members (orders untouched!) + Auto-recovery ---
    await engine.mutate(async (trx) => {
      await trx.deleteFrom("org_members").where("id", "=", 1).execute();
    });
    await waitFor(
      () => aliceClient.getQuerySnapshot("orders.dashboard", { orgId: "org_a" }).status === "error",
      5_000,
      "permission revocation error",
    );
    expect(aliceClient.getQuerySnapshot("orders.dashboard", { orgId: "org_a" }).error?.code).toBe(
      "FORBIDDEN",
    );

    // Re-grant Alice access -> live query recovers automatically!
    await engine.mutate(async (trx) => {
      await trx
        .insertInto("org_members")
        .values({ id: 1, org_id: "org_a", user_id: "alice", role: "owner" })
        .execute();
    });
    await waitFor(
      () =>
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).status === "ok" &&
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).data.role ===
          "owner",
      5_000,
      "permission auto-recovery",
    );

    // --- 6. Time-Travel Scrubber + DDL marker + Deterministic NOW() + 1-click Fork Branch ---
    await pool.query("ALTER TABLE orders ADD COLUMN priority INT;");
    aliceClient.refreshDevState(30);
    await waitFor(() => aliceClient.getDevState().commits.length >= 4, 5_000, "dev state commits");
    const devCommits = aliceClient.getDevState().commits;
    expect(devCommits[0]?.isDdl).toBe(true); // ALTER TABLE flagged as DDL!

    // Scrub back to `cBefore`!
    aliceClient.setTimeTravel(cBefore);
    await waitFor(
      () =>
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).pinnedCommit ===
          cBefore &&
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).data.openTotal ===
          5000,
      5_000,
      "time-travel rewind",
    );
    // Deterministic NOW() matches the exact historical commit timestamp!
    expect(aliceClient.getQuerySnapshot<string>("system.clock", null).data).toBe(dbNowBefore);
    expect(
      aliceClient.getQuerySnapshot<any>("notifications.unreadCount", { orgId: "org_a" }).data.count,
    ).toBe(1);

    // Fork a brand-new CoW branch from historical commit `cBefore` and switch live to it!
    const forked = await aliceClient.forkBranch("debug_historical", cBefore);
    expect(forked.branch).toBe("debug_historical");
    aliceClient.setBranch("debug_historical");
    await waitFor(
      () =>
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).branch ===
          "debug_historical" &&
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).pinnedCommit ===
          null,
      5_000,
      "live branch switch",
    );
    // Mutating on `debug_historical` updates Alice on that branch while `main` stays untouched!
    await engine.mutate(
      async (trx) => {
        await trx
          .insertInto("orders")
          .values({
            id: 109,
            org_id: "org_a",
            customer: "BranchTest",
            total_cents: 1234,
            status: "open",
            internal_note: "br",
          })
          .execute();
      },
      { branch: "debug_historical" },
    );
    await waitFor(
      () =>
        aliceClient.getQuerySnapshot<any>("orders.dashboard", { orgId: "org_a" }).data.openTotal ===
        6234,
      5_000,
      "live update on forked CoW branch",
    );
    expect(Number((await pool.query("SELECT COUNT(*) FROM orders WHERE id = 109")).rows[0]?.count)).toBe(0);

    // --- 7. Full-table scan dev warning + tRPC v11 async-generator adapter ---
    const unsubScan = aliceClient.subscribeQuery("orders.expensiveScan", null, () => {});
    await waitFor(() => fullScanWarnings.length > 0, 5_000, "full-table-scan warning");
    expect(fullScanWarnings[0]?.tables).toContain("orders");
    unsubScan();

    const ac = new AbortController();
    const trpcGen = toTrpcSubscription(engine, dashboardQuery, {
      input: { orgId: "org_a" },
      auth: { userId: "alice" },
      signal: ac.signal,
    });
    const firstTrpc = await trpcGen.next();
    expect(firstTrpc.done).toBe(false);
    expect((firstTrpc.value as any).data.role).toBe("owner");
    ac.abort();
    await trpcGen.return(undefined as any);

    // --- 8. Verify ORM-agnostic raw `pgPoolAdapter` works identically ---
    const rawEngine = createKvistLive({
      runner: pgPoolAdapter(pool),
      connectionString,
    });
    rawEngine.defineQuery("raw.count", async ({ trx }) => {
      const res = await trx.query("SELECT COUNT(*)::int AS c FROM orders WHERE org_id = $1", [
        "org_a",
      ]);
      return Number(res.rows[0]?.c ?? 0);
    });
    await rawEngine.start();
    const batches: LiveCommitBatchMessage[] = [];
    const sub = await rawEngine.subscribe({
      subscriber: { id: "raw_1", sendBatch: (b) => batches.push(b) },
      subKey: "raw_count",
      queryName: "raw.count",
      input: null,
      auth: null,
    });
    expect(sub.patch.data).toBe(1);
    await rawEngine.mutate(async (client) => {
      await client.query(
        "INSERT INTO orders (id, org_id, customer, total_cents, status, internal_note) VALUES ($1, $2, $3, $4, $5, $6)",
        [110, "org_a", "RawPG", 500, "open", "raw"],
      );
    });
    await waitFor(() => batches.length > 0, 5_000, "raw pg adapter reactive update");
    expect(batches[0]?.patches[0]?.data).toBe(2);
    await sub.unsubscribe();
    await rawEngine.close();

    // --- 9. Security & Isolation Regression Tests (SQLi rejection, default allowDevTools=false, cross-user isolation, StrictMode reopen) ---
    // 9a. Default KvistLiveSession has allowDevTools=false and rejects time-travel/SQLi!
    const sentMessages: string[] = [];
    const lockedSess = new KvistLiveSession(
      engine,
      { send: (d) => sentMessages.push(d) },
      { auth: { userId: "alice" } }, // allowDevTools omitted -> defaults to false!
    );
    await lockedSess.handleRawMessage(
      JSON.stringify({ type: "set_time_travel", commitId: "latest; DELETE FROM orders" }),
    );
    expect(sentMessages.some((m) => m.includes("DevTools time-travel is disabled"))).toBe(true);
    await lockedSess.close();

    // 9b. Even with allowDevTools=true, SQLi commitId payload is strictly rejected!
    const devSent: string[] = [];
    const devSess = new KvistLiveSession(
      engine,
      { send: (d) => devSent.push(d) },
      { auth: { userId: "alice" }, allowDevTools: true },
    );
    await devSess.handleRawMessage(
      JSON.stringify({ type: "set_time_travel", commitId: "latest; DELETE FROM orders" }),
    );
    expect(devSent.some((m) => m.includes("Invalid commitId"))).toBe(true);
    // Verify orders were NOT deleted!
    const intact = await pool.query("SELECT COUNT(*)::int AS c FROM orders");
    expect(Number(intact.rows[0]?.c)).toBeGreaterThan(0);
    await devSess.close();

    // 9c. Missing `authKey` isolates subscribers by default (no cross-user data leak!)
    engine.defineQuery("auth.whoami", async ({ auth }) => ({ who: auth.userId }));
    const subA = await engine.subscribe({
      subscriber: { id: "user_a_sess", sendBatch: () => {} },
      subKey: "me",
      queryName: "auth.whoami",
      input: null,
      auth: { userId: "alice" },
    });
    const subB = await engine.subscribe({
      subscriber: { id: "user_b_sess", sendBatch: () => {} },
      subKey: "me",
      queryName: "auth.whoami",
      input: null,
      auth: { userId: "bob" },
    });
    expect((subA.patch.data as any).who).toBe("alice");
    expect((subB.patch.data as any).who).toBe("bob");
    await subA.unsubscribe();
    await subB.unsubscribe();

    // 9d. React <StrictMode> double-mount lifecycle (`open()` -> `close()` -> `open()`) reconnects cleanly!
    const strictClient = new KvistLiveClient({
      url: `ws://127.0.0.1:${wsServer.port}/?user=alice`,
      autoConnect: false,
    });
    strictClient.open();
    strictClient.close(); // StrictMode simulated unmount #1
    strictClient.open(); // StrictMode simulated remount #2
    const unsubStrict = strictClient.subscribeQuery("orders.dashboard", { orgId: "org_a" }, () => {});
    await waitFor(
      () => strictClient.getQuerySnapshot("orders.dashboard", { orgId: "org_a" }).status === "ok",
      5_000,
      "StrictMode client reconnect",
    );
    unsubStrict();
    strictClient.close();

    // Clean teardown
    unsubDash();
    unsubUnread();
    unsubClock();
    unsubDash2();
    aliceClient.close();
    aliceClient2.close();
    wsServer.stop(true);
    await engine.close();
  }, 30_000);

  describe("branches", () => {
    const connect = (url: string) => pgPoolAdapter(new Pool({ connectionString: url, max: 5 }));

    async function openEngine(name: string) {
      const errors: Error[] = [];
      const engine = createKvistLive({
        runner: pgPoolAdapter(pool),
        connectionString,
        branches,
        connect,
        onError: (err) => errors.push(err),
      });
      engine.defineQuery<null, number>("members", async ({ trx }) => {
        const res = await trx.query("SELECT COUNT(*)::int AS c FROM org_members");
        return Number(res.rows[0]?.c);
      });
      await engine.start();
      const batches: LiveCommitBatchMessage[] = [];
      const watch = (branch: string) =>
        engine.subscribe({
          subscriber: { id: `${name}_${branch}`, sendBatch: (b) => batches.push(b) },
          subKey: branch,
          queryName: "members",
          input: null,
          auth: null,
          branch,
        });
      // What a client shows. A batch without patches only moves the commit forward; the resync
      // after a reconnect sends one at any time.
      const lastUpdate = (branch: string) =>
        batches.filter((b) => b.branch === branch && b.patches.length > 0).at(-1);
      const latest = (branch: string) => lastUpdate(branch)?.patches[0]?.data;
      const add = (id: number, branch: string) =>
        engine.mutate((c) => c.query("INSERT INTO org_members VALUES ($1, 'org_x', 'u', 'r')", [id]), {
          branch,
        });
      return { engine, errors, batches, watch, lastUpdate, latest, add };
    }

    it("keeps live queries on two branches apart", async () => {
      const { engine, errors, batches, watch, latest, add } = await openEngine("apart");
      const head = await engine.currentCommit();
      await engine.forkBranchAtCommit("Side", head);
      const onMain = (await watch("main")).patch.data as number;
      expect((await watch("side")).patch.data).toBe(onMain);

      await add(900, "side");
      await waitFor(() => latest("side") === onMain + 1, 5_000, "update on side");
      expect(batches.every((b) => b.branch === "side")).toBe(true);
      await add(901, "main");
      await waitFor(() => latest("main") === onMain + 1, 5_000, "update on main");

      // main's newest commit is not part of side's history.
      const mainHead = await engine.currentCommit("main");
      await expect(engine.assertCommit("side", mainHead)).rejects.toThrow("not in the history");
      await expect(engine.forkBranchAtCommit("side2", mainHead, "side")).rejects.toThrow(
        "not in the history",
      );
      expect(errors).toEqual([]);
      await engine.close();
      await branches.delete("side");
    }, 15_000);

    it("follows a branch that is reset to an older commit", async () => {
      const { engine, errors, watch, latest, lastUpdate, add } = await openEngine("reset");
      await engine.forkBranchAtCommit("scratch", await engine.currentCommit());
      const before = (await watch("scratch")).patch.data as number;
      await add(910, "scratch");
      await waitFor(() => latest("scratch") === before + 1, 5_000, "update before reset");

      await branches.reset("scratch", { from: "main" });
      await waitFor(() => latest("scratch") === before, 5_000, "update after reset");
      expect(lastUpdate("scratch")?.rewound).toBe(true);
      await add(911, "scratch");
      await waitFor(() => latest("scratch") === before + 1, 5_000, "update after new commit");
      expect(errors).toEqual([]);
      await engine.close();
      await branches.delete("scratch");
    }, 15_000);

    it("reconnects when a branch is deleted and created again", async () => {
      const { engine, watch, latest, add } = await openEngine("again");
      await branches.create("again", { from: "main" });
      const before = (await watch("again")).patch.data as number;
      await add(920, "again");
      await waitFor(() => latest("again") === before + 1, 5_000, "update on first branch");

      const oldUrl = await branches.url("again");
      await branches.delete("again");
      await branches.create("again", { from: "main" });
      expect(await branches.url("again")).not.toBe(oldUrl);
      await engine.openBranch("again");
      await waitFor(() => latest("again") === before, 5_000, "state of the new branch");
      await add(921, "again");
      await waitFor(() => latest("again") === before + 1, 5_000, "update on new branch");

      // Deleting through the engine must not leave cached results for the next "again".
      await add(922, "again");
      await waitFor(() => latest("again") === before + 2, 5_000, "second update");
      await engine.deleteBranch("again");
      await branches.create("again", { from: "main" });
      expect((await watch("again")).patch.data).toBe(before);
      await engine.deleteBranch("again");
      await expect(engine.openBranch("again")).rejects.toThrow("not found");
      await engine.close();
    }, 15_000);

    it("revives live queries when a deleted branch comes back later", async () => {
      const { engine, errors, watch, latest, add } = await openEngine("later");
      await branches.create("later", { from: "main" });
      const before = (await watch("later")).patch.data as number;
      await add(960, "later");
      await waitFor(() => latest("later") === before + 1, 5_000, "update");

      // No other traffic: the engine must notice the delete by itself.
      await branches.delete("later");
      await waitFor(() => errors.length > 0, 5_000, "delete to be noticed");
      expect(errors.map((e) => e.message)).toEqual(['Branch "later" was deleted']);

      await branches.create("later", { from: "main" });
      await engine.openBranch("later");
      await waitFor(() => latest("later") === before, 5_000, "state of the new branch");
      await add(961, "later");
      await waitFor(() => latest("later") === before + 1, 5_000, "update on the new branch");
      await engine.close();
      await branches.delete("later");
    }, 15_000);

    it("lets mutate recover when a branch is recreated outside the engine", async () => {
      const { engine, add } = await openEngine("outside");
      await branches.create("outside", { from: "main" });
      await add(940, "outside");
      await branches.delete("outside");
      await branches.create("outside", { from: "main" });
      await expect(add(941, "outside")).rejects.toThrow("deleted");
      await add(942, "outside");
      await engine.deleteBranch("outside");
      await engine.close();
    }, 15_000);

    it("shows the right data when a branch is reset while the browser is offline", async () => {
      const { engine, add } = await openEngine("offline");
      await branches.create("offline", { from: "main" });
      const sessions = new WeakMap<object, KvistLiveSession<any, unknown>>();
      const server = Bun.serve({
        port: 0,
        fetch: (req, srv) => (srv.upgrade(req) ? undefined : new Response("no", { status: 400 })),
        websocket: {
          open: (ws) =>
            void sessions.set(ws, new KvistLiveSession(engine, ws, { auth: null, branch: "offline" })),
          message: (ws, msg) => void sessions.get(ws)?.handleRawMessage(msg as string),
          close: (ws) => void sessions.get(ws)?.close(),
        },
      });
      let online = true;
      let socket: WebSocket | undefined;
      class Socket extends WebSocket {
        constructor(url: string) {
          super(online ? url : "ws://127.0.0.1:1");
          socket = this;
        }
      }
      const client = new KvistLiveClient({
        url: `ws://127.0.0.1:${server.port}`,
        WebSocketImpl: Socket as any,
      });
      const unsub = client.subscribeQuery("members", null, () => {});
      const shown = () => client.getQuerySnapshot<number>("members", null).data;
      await waitFor(() => shown() !== undefined, 5_000, "first result");
      const before = shown()!;
      await add(950, "offline");
      await waitFor(() => shown() === before + 1, 5_000, "update");

      online = false;
      socket!.close();
      await branches.reset("offline", { from: "main" });
      await Bun.sleep(50);
      online = true;
      await waitFor(() => shown() === before, 5_000, "data after the reset");

      unsub();
      client.close();
      server.stop(true);
      await engine.close();
      await branches.delete("offline");
    }, 15_000);

    it("rejects an unknown commit without breaking the session", async () => {
      const { engine } = await openEngine("session");
      const sent: string[] = [];
      const sess = new KvistLiveSession(
        engine,
        { send: (d) => sent.push(d) },
        { auth: null, allowDevTools: true },
      );
      const say = (msg: object) => sess.handleRawMessage(JSON.stringify(msg));
      await say({ type: "subscribe", subKey: "m", queryName: "members", input: null });
      await say({ type: "set_time_travel", commitId: 999_999 });
      expect(sent.at(-1)).toContain("not in the history");
      const count = sent.length;
      await engine.mutate((c) => c.query("INSERT INTO org_members VALUES (930, 'x', 'u', 'r')"));
      await waitFor(() => sent.length > count, 5_000, "live update after the error");
      expect(JSON.parse(sent.at(-1)!).pinnedCommit).toBeNull();
      await sess.close();
      await engine.close();
    }, 15_000);

    it("needs `branches` to leave the default branch", async () => {
      const engine = createKvistLive({ runner: pgPoolAdapter(pool), connectionString });
      await expect(engine.currentCommit("other")).rejects.toThrow("Only branch \"main\" is available");
      expect((await engine.listBranches()).map((b) => b.name)).toEqual(["main"]);
      await engine.close();
    });

    it("works with a >120-char data directory path", async () => {
      const root = mkdtempSync(join(tmpdir(), "kvist-long-sdk-"));
      const longDir = join(root, `worktree-${"a".repeat(50)}`, `nested-${"b".repeat(50)}`, "data");
      expect(longDir.length).toBeGreaterThan(120);
      mkdirSync(longDir, { recursive: true });

      const longPools: Pool[] = [];
      let proc: ReturnType<typeof Bun.spawn> | undefined;
      try {
        const started = await spawnKvistdb(longDir);
        proc = started.proc;
        const longBranches = started.branches;
        const longMainUrl = started.connectionString;
        const mainPool = new Pool({ connectionString: longMainUrl, max: 2 });
        longPools.push(mainPool);

        await mainPool.query("CREATE TABLE items (id INT PRIMARY KEY); INSERT INTO items VALUES (1), (2);");
        const agentUrl = await longBranches.create("agent_long", { from: "main" });
        const listed = await longBranches.list();
        expect(listed.map((b) => b.name)).toEqual(["agent_long", "main"]);

        const agentPool = surviveLostConnections(new Pool({ connectionString: agentUrl, max: 2 }));
        longPools.push(agentPool);
        await agentPool.query("DELETE FROM items");
        expect(Number((await agentPool.query("SELECT COUNT(*) FROM items")).rows[0]?.count)).toBe(0);
        expect(Number((await mainPool.query("SELECT COUNT(*) FROM items")).rows[0]?.count)).toBe(2);

        const history = await longBranches.commits("main", 10);
        expect(history.length).toBeGreaterThanOrEqual(2);

        await longBranches.reset("agent_long", { from: "main" });
        expect(Number((await agentPool.query("SELECT COUNT(*) FROM items")).rows[0]?.count)).toBe(2);

        await longBranches.delete("agent_long");
        expect((await longBranches.list()).map((b) => b.name)).toEqual(["main"]);

        // Symlink + `..` traversal must resolve symlinks before collapsing `..` (matching Rust).
        const realSub = join(root, `worktree-${"a".repeat(50)}`, `nested-${"b".repeat(50)}`, "sub");
        mkdirSync(realSub, { recursive: true });
        const decoyParent = join(root, `decoy-${"c".repeat(50)}`);
        mkdirSync(decoyParent, { recursive: true });
        symlinkSync(realSub, join(decoyParent, "link"));
        const viaSymlinkDotDot = `${decoyParent}/link/../data`;
        expect((await kvistdbBranches({ dataDir: viaSymlinkDotDot }).list()).map((b) => b.name)).toEqual([
          "main",
        ]);

        // Concurrent requests on a >120-char path all succeed without collisions.
        const concurrent = await Promise.all(
          Array.from({ length: 6 }, () => longBranches.list()),
        );
        expect(concurrent.every((rows) => rows.length === 1 && rows[0]?.name === "main")).toBe(true);

        // Private XDG_RUNTIME_DIR is completely cleaned up on both success and failure.
        const prevXdg = process.env.XDG_RUNTIME_DIR;
        const privRuntime = mkdtempSync("/tmp/kv-rx-");
        chmodSync(privRuntime, 0o700);
        const unsafeRuntime = mkdtempSync("/tmp/kv-ru-");
        chmodSync(unsafeRuntime, 0o777);
        try {
          process.env.XDG_RUNTIME_DIR = privRuntime;
          expect((await longBranches.list()).map((b) => b.name)).toEqual(["main"]);
          const missingDir = join(longDir, "does-not-exist");
          await expect(kvistdbBranches({ dataDir: missingDir }).list()).rejects.toThrow(missingDir);
          expect(readdirSync(privRuntime)).toEqual([]);

          // Unsafe non-sticky 0777 XDG_RUNTIME_DIR is refused and falls back safely.
          process.env.XDG_RUNTIME_DIR = unsafeRuntime;
          expect((await longBranches.list()).map((b) => b.name)).toEqual(["main"]);
          expect(readdirSync(unsafeRuntime)).toEqual([]);
        } finally {
          if (prevXdg === undefined) delete process.env.XDG_RUNTIME_DIR;
          else process.env.XDG_RUNTIME_DIR = prevXdg;
          rmSync(privRuntime, { recursive: true, force: true });
          rmSync(unsafeRuntime, { recursive: true, force: true });
        }
      } finally {
        for (const p of longPools) {
          try {
            await p.end();
          } catch {
            // ignore
          }
        }
        try {
          proc?.kill();
          if (proc) await proc.exited;
        } catch {
          // ignore
        }
        rmSync(root, { recursive: true, force: true });
      }
    }, 20_000);
  });
});
