import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import net from "node:net";
import { Kysely, PostgresDialect, sql, type Transaction } from "kysely";
import { Pool } from "pg";
import { createKvistLive, kvistdbBranches, kyselyAdapter, KvistLiveSession } from "@kvist/live";

type Sector = "compute" | "energy" | "orbital";

interface Database {
  sector_clearance: {
    id: number;
    sector: string;
    operator_id: string;
    level: string;
  };
  positions: {
    id: number;
    sector: string;
    asset: string;
    allocation_usd: number;
    pnl_usd: number;
    health_pct: number;
    status: "nominal" | "warning" | "critical" | "optimized";
    audit_checksum: string;
  };
  telemetry_ticks: {
    id: number;
    sector: string;
    seq: number;
    value_usd: number;
    latency_ms: number;
  };
  incidents: {
    id: number;
    sector: string;
    severity: "info" | "warn" | "crit";
    message: string;
    resolved: boolean;
  };
}

const HTTP_PORT = Number(process.env.PORT ?? 4102);

function getFreePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close(() => res(port));
    });
    srv.on("error", rej);
  });
}

async function waitForPort(port: number, timeoutMs = 10_000): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      await new Promise<void>((res, rej) => {
        const s = net.connect({ host: "127.0.0.1", port }, () => {
          s.end();
          res();
        });
        s.on("error", rej);
      });
      return;
    } catch {
      await Bun.sleep(50);
    }
  }
  throw new Error(`Timed out waiting for kvistdb on port ${port}`);
}

// 1. Boot native KvistDB binary
const tempDir = mkdtempSync(join(tmpdir(), "kvist-demo-extreme-"));
const dbPort = await getFreePort();
const repoRoot = resolve(import.meta.dir, "../..");
const kvistBin = join(repoRoot, "target/debug/kvistdb");

const kvistProc = Bun.spawn(
  [kvistBin, "--data-dir", tempDir, "--listen", `127.0.0.1:${dbPort}`],
  { stdout: "pipe", stderr: "pipe" },
);

const cleanup = () => {
  kvistProc.kill();
  rmSync(tempDir, { recursive: true, force: true });
  process.exit(0);
};
process.on("SIGINT", cleanup);
process.on("SIGTERM", cleanup);

await waitForPort(dbPort);

const branches = kvistdbBranches({ dataDir: tempDir });
const connectionString = await branches.url("main");
const pool = new Pool({ connectionString, max: 20 });
const db = new Kysely<Database>({ dialect: new PostgresDialect({ pool }) });

// 2. Seed rich multi-sector mission control database
await pool.query(`
  CREATE TABLE sector_clearance (
    id INT PRIMARY KEY,
    sector TEXT NOT NULL,
    operator_id TEXT NOT NULL,
    level TEXT NOT NULL
  );
  CREATE INDEX idx_clearance_sector ON sector_clearance (sector);

  CREATE TABLE positions (
    id INT PRIMARY KEY,
    sector TEXT NOT NULL,
    asset TEXT NOT NULL,
    allocation_usd INT NOT NULL,
    pnl_usd INT NOT NULL,
    health_pct INT NOT NULL,
    status TEXT NOT NULL,
    audit_checksum TEXT NOT NULL
  );
  CREATE INDEX idx_positions_sector ON positions (sector);

  CREATE TABLE telemetry_ticks (
    id INT PRIMARY KEY,
    sector TEXT NOT NULL,
    seq INT NOT NULL,
    value_usd INT NOT NULL,
    latency_ms INT NOT NULL
  );
  CREATE INDEX idx_ticks_sector ON telemetry_ticks (sector);

  CREATE TABLE incidents (
    id INT PRIMARY KEY,
    sector TEXT NOT NULL,
    severity TEXT NOT NULL,
    message TEXT NOT NULL,
    resolved BOOL NOT NULL
  );
  CREATE INDEX idx_incidents_sector ON incidents (sector);

  INSERT INTO sector_clearance VALUES
    (1, 'compute', 'commander', 'L5-COMMAND'),
    (2, 'energy', 'commander', 'L5-COMMAND'),
    (3, 'orbital', 'commander', 'L5-COMMAND');

  INSERT INTO positions VALUES
    (1, 'compute', 'H200-Cluster-East', 420000, 18400, 96, 'nominal', 'c0'),
    (2, 'compute', 'TPU-Pod-Nordic',    310000, -4200, 71, 'warning', 'c0'),
    (3, 'compute', 'Inference-Edge-EU', 195000,  9100, 92, 'nominal', 'c0'),
    (4, 'compute', 'Vector-Mesh-West',  260000, -8900, 58, 'critical', 'c0'),
    (5, 'energy',  'Hydro-Grid-North',  540000, 22100, 98, 'nominal', 'c0'),
    (6, 'energy',  'Battery-Vault-07',  285000, -1800, 77, 'warning', 'c0'),
    (7, 'energy',  'Solar-Array-Atacama',390000, 15200, 94, 'nominal', 'c0'),
    (8, 'orbital', 'Relay-Sat-LEO-12',  610000, 31500, 95, 'nominal', 'c0'),
    (9, 'orbital', 'Optical-Link-Polar',240000, -6400, 62, 'critical', 'c0'),
    (10,'orbital', 'Ground-Dish-Svalbard',180000, 4800, 89, 'nominal', 'c0');

  INSERT INTO incidents VALUES
    (1, 'compute', 'crit', 'Vector-Mesh-West thermal throttling at 58% health', false),
    (2, 'compute', 'warn', 'TPU-Pod-Nordic queue depth rising above 80%', false),
    (3, 'energy',  'warn', 'Battery-Vault-07 inverter harmonic drift detected', false),
    (4, 'orbital', 'crit', 'Optical-Link-Polar packet loss spike in polar pass', false);
`);

// Seed initial sparkline ticks so charts start rich and alive!
let nextTickId = 1;
let nextTickSeq = 1;
for (const [sector, base] of [
  ["compute", 1185000],
  ["energy", 1215000],
  ["orbital", 1030000],
] as const) {
  let v = base;
  for (let i = 0; i < 16; i++) {
    v += Math.round((Math.sin(i * 0.7) * 6500) + (i * 800));
    await pool.query(
      "INSERT INTO telemetry_ticks VALUES ($1, $2, $3, $4, $5)",
      [nextTickId++, sector, nextTickSeq++, v, 12 + (i % 9)],
    );
  }
}

// 3. Configure KvistLiveEngine with full-scan warning capture
const fullScanAlerts: Array<{ queryName: string; tables: string[]; at: number }> = [];
const kvistLive = createKvistLive<Transaction<Database>, { operatorId: string }>({
  runner: kyselyAdapter(db),
  connectionString,
  branches,
  // Every branch has its own connection string, so each gets its own pool.
  connect: (url) => {
    const pool = new Pool({ connectionString: url, max: 5 });
    pool.on("error", () => {}); // lost connections are replaced; without this Node exits
    return kyselyAdapter(new Kysely<Database>({ dialect: new PostgresDialect({ pool }) }));
  },
  onFullTableScan: (info) => {
    fullScanAlerts.unshift({ queryName: info.queryName, tables: info.tables, at: Date.now() });
    if (fullScanAlerts.length > 10) fullScanAlerts.pop();
  },
});

// Query 1: Positions + RBAC Clearance Check + deterministic SQL NOW()
kvistLive.defineQuery<{ sector: Sector }, unknown>(
  "ops.positions",
  async ({ trx, input, auth }) => {
    const clearance = await trx
      .selectFrom("sector_clearance")
      .select(["level"])
      .where("sector", "=", input.sector)
      .where("operator_id", "=", auth.operatorId)
      .executeTakeFirst();

    if (!clearance) {
      const err = new Error(`CLEARANCE REVOKED for sector "${input.sector.toUpperCase()}"`) as Error & {
        code?: string;
      };
      err.code = "FORBIDDEN";
      throw err;
    }

    const rows = await trx
      .selectFrom("positions")
      .select(["id", "asset", "allocation_usd", "pnl_usd", "health_pct", "status"])
      .where("sector", "=", input.sector)
      .orderBy("id", "asc")
      .execute();

    return {
      clearance: clearance.level,
      positions: rows.map((r) => ({
        id: Number(r.id),
        asset: r.asset,
        allocationUsd: Number(r.allocation_usd),
        pnlUsd: Number(r.pnl_usd),
        healthPct: Number(r.health_pct),
        status: r.status,
      })),
    };
  },
  { authKey: (a) => a.operatorId },
);

kvistLive.defineQuery<null, string>(
  "ops.clock",
  async ({ trx }) => {
    const nowRow = await sql<{ ts: Date | string }>`SELECT NOW() AS ts`.execute(trx);
    const rawTs = nowRow.rows[0]?.ts;
    return rawTs instanceof Date ? rawTs.toISOString() : rawTs ? new Date(rawTs).toISOString() : "";
  },
  { shared: true },
);

// Query 2: Atomic Derived KPIs (always evaluated at the exact same CommitId as positions & sparkline!)
kvistLive.defineQuery<{ sector: Sector }, unknown>(
  "ops.kpis",
  async ({ trx, input }) => {
    const pos = await trx
      .selectFrom("positions")
      .select(["allocation_usd", "pnl_usd", "health_pct", "status"])
      .where("sector", "=", input.sector)
      .execute();
    const inc = await trx
      .selectFrom("incidents")
      .select(["resolved"])
      .where("sector", "=", input.sector)
      .execute();

    const totalAllocation = pos.reduce((s, p) => s + Number(p.allocation_usd), 0);
    const totalPnl = pos.reduce((s, p) => s + Number(p.pnl_usd), 0);
    const avgHealth =
      pos.length === 0
        ? 100
        : Math.round(pos.reduce((s, p) => s + Number(p.health_pct), 0) / pos.length);
    const openIncidents = inc.filter((i) => !Boolean(i.resolved)).length;
    const criticalCount = pos.filter((p) => p.status === "critical").length;

    return {
      totalAllocation,
      totalPnl,
      avgHealth,
      openIncidents,
      criticalCount,
      assetCount: pos.length,
    };
  },
);

// Query 3: Live SVG Sparkline Ticks
kvistLive.defineQuery<{ sector: Sector }, unknown>(
  "ops.sparkline",
  async ({ trx, input }) => {
    const rows = await trx
      .selectFrom("telemetry_ticks")
      .select(["seq", "value_usd", "latency_ms"])
      .where("sector", "=", input.sector)
      .orderBy("seq", "desc")
      .limit(28)
      .execute();
    return rows
      .reverse()
      .map((r) => ({
        seq: Number(r.seq),
        valueUsd: Number(r.value_usd),
        latencyMs: Number(r.latency_ms),
      }));
  },
);

// Query 4: Live Incidents Feed
kvistLive.defineQuery<{ sector: Sector }, unknown>(
  "ops.incidents",
  async ({ trx, input }) => {
    const rows = await trx
      .selectFrom("incidents")
      .select(["id", "severity", "message", "resolved"])
      .where("sector", "=", input.sector)
      .orderBy("id", "desc")
      .limit(12)
      .execute();
    return rows.map((r) => ({
      id: Number(r.id),
      severity: r.severity,
      message: r.message,
      resolved: Boolean(r.resolved),
    }));
  },
);

// Query 5 (Optional Trap): Deliberately unindexed query to showcase KvistDB's Full-Table-Scan Warning!
kvistLive.defineQuery<null, unknown>("ops.unindexedAudit", async ({ trx }) => {
  const rows = await trx
    .selectFrom("positions")
    .select(["id", "asset", "health_pct"])
    .where("health_pct", "<", 80)
    .execute();
  return {
    atRiskAssets: rows.map((r) => ({ id: Number(r.id), asset: r.asset, healthPct: Number(r.health_pct) })),
  };
});

await kvistLive.start();

// ---- Background Stress Storm & Autonomous AI Agent State ----
let stormTimer: ReturnType<typeof setInterval> | null = null;
let stormCommits = 0;
let stormNoiseCommits = 0;
let nextIncidentId = 100;
let ddlCount = 0;

interface AgentRun {
  branch: string;
  sector: Sector;
  stepsDone: number;
  maxSteps: number;
  status: "running" | "done";
  log: string[];
  timer?: ReturnType<typeof setInterval>;
}
const agents = new Map<string, AgentRun>();

function startStorm() {
  if (stormTimer) return;
  const sectors: Sector[] = ["compute", "energy", "orbital"];
  const assetIdsBySector: Record<Sector, number[]> = {
    compute: [1, 2, 3, 4],
    energy: [5, 6, 7],
    orbital: [8, 9, 10],
  };

  stormTimer = setInterval(async () => {
    try {
      const sec = sectors[stormCommits % sectors.length]!;
      const isNoise = stormCommits % 3 === 1;
      stormCommits += 1;

      if (isNoise) {
        // Noise write to unselected column -> proves SHA-256 no-op suppression live!
        stormNoiseCommits += 1;
        await kvistLive.mutate(async (trx) => {
          const aid = assetIdsBySector[sec][stormCommits % assetIdsBySector[sec].length]!;
          await trx
            .updateTable("positions")
            .set({ audit_checksum: `chk_${Date.now()}_${stormCommits}` })
            .where("id", "=", aid)
            .execute();
        });
      } else {
        // Real market tick + position PnL & health update in ONE atomic commit!
        await kvistLive.mutate(async (trx) => {
          const ids = assetIdsBySector[sec];
          const aid = ids[stormCommits % ids.length]!;
          const deltaPnl = Math.round((Math.random() - 0.44) * 3200);
          const cur = await trx
            .selectFrom("positions")
            .select(["allocation_usd", "pnl_usd", "health_pct"])
            .where("id", "=", aid)
            .executeTakeFirst();
          if (!cur) return;
          const nextPnl = Number(cur.pnl_usd) + deltaPnl;
          const nextHealth = Math.max(
            45,
            Math.min(99, Number(cur.health_pct) + Math.round((Math.random() - 0.48) * 6)),
          );
          const nextStatus =
            nextHealth < 65 ? "critical" : nextHealth < 82 ? "warning" : "nominal";
          await trx
            .updateTable("positions")
            .set({ pnl_usd: nextPnl, health_pct: nextHealth, status: nextStatus })
            .where("id", "=", aid)
            .execute();

          const allPos = await trx
            .selectFrom("positions")
            .select(["allocation_usd", "pnl_usd"])
            .where("sector", "=", sec)
            .execute();
          const totalVal = allPos.reduce(
            (s, p) => s + Number(p.allocation_usd) + Number(p.pnl_usd),
            0,
          );
          await trx
            .insertInto("telemetry_ticks")
            .values({
              id: nextTickId++,
              sector: sec,
              seq: nextTickSeq++,
              value_usd: totalVal,
              latency_ms: 8 + Math.floor(Math.random() * 14),
            })
            .execute();
        });
      }
    } catch {
      // ignore transient contention
    }
  }, 140);
}

function stopStorm() {
  if (stormTimer) {
    clearInterval(stormTimer);
    stormTimer = null;
  }
}

async function spawnOptimizerAgent(sector: Sector): Promise<AgentRun> {
  const head = await kvistLive.currentCommit("main");
  const branch = `agent_${sector}_${Date.now().toString(36).slice(-4)}`;
  await kvistLive.forkBranchAtCommit(branch, head);

  const run: AgentRun = {
    branch,
    sector,
    stepsDone: 0,
    maxSteps: 6,
    status: "running",
    log: [`Forked zero-copy CoW branch "${branch}" from main @ #${head} in µs`],
  };
  agents.set(branch, run);

  run.timer = setInterval(async () => {
    if (run.status !== "running") {
      if (run.timer) clearInterval(run.timer);
      return;
    }
    try {
      run.stepsDone += 1;
      const res = await kvistLive.mutate(
        async (trx) => {
          const rows = await trx
            .selectFrom("positions")
            .select(["id", "asset", "allocation_usd", "pnl_usd", "health_pct", "status"])
            .where("sector", "=", sector)
            .orderBy("health_pct", "asc")
            .execute();

          const target = rows[0];
          if (target) {
            const newHealth = Math.min(99, Number(target.health_pct) + 14);
            const bonusPnl = 6500 + run.stepsDone * 1200;
            const newPnl = Number(target.pnl_usd) + bonusPnl;
            await trx
              .updateTable("positions")
              .set({
                health_pct: newHealth,
                pnl_usd: newPnl,
                status: newHealth >= 88 ? "optimized" : "nominal",
              })
              .where("id", "=", Number(target.id))
              .execute();

            const totalVal = rows.reduce(
              (s, r) => s + Number(r.allocation_usd) + Number(r.pnl_usd),
              bonusPnl,
            );
            await trx
              .insertInto("telemetry_ticks")
              .values({
                id: nextTickId++,
                sector,
                seq: nextTickSeq++,
                value_usd: totalVal,
                latency_ms: 6,
              })
              .execute();

            if (run.stepsDone === 3) {
              await trx
                .updateTable("incidents")
                .set({ resolved: true })
                .where("sector", "=", sector)
                .execute();
              await trx
                .insertInto("incidents")
                .values({
                  id: nextIncidentId++,
                  sector,
                  severity: "info",
                  message: `AI Agent resolved all active ${sector} alerts & rebalanced thermal load`,
                  resolved: true,
                })
                .execute();
            }
            return `Boosted ${target.asset} health → ${newHealth}% (+$${bonusPnl.toLocaleString()} PnL)`;
          }
          return "No positions to optimize";
        },
        { branch },
      );
      run.log.unshift(`[#${res.commitId}] ${res.result}`);
      if (run.stepsDone >= run.maxSteps) {
        run.status = "done";
        run.log.unshift(`Finished on "${branch}". main never changed.`);
        if (run.timer) clearInterval(run.timer);
      }
    } catch (err) {
      if (!agents.has(branch)) return; // deleted while working
      run.log.unshift(`Agent step error: ${err instanceof Error ? err.message : String(err)}`);
    }
  }, 650);

  return run;
}

// 4. Bundle React client
const buildOut = await Bun.build({
  entrypoints: [join(import.meta.dir, "client.tsx")],
  target: "browser",
  minify: false,
  sourcemap: "inline",
});
if (!buildOut.success) {
  console.error("Failed building demo-extreme client:", buildOut.logs);
  process.exit(1);
}
const clientJs = await buildOut.outputs[0]!.text();

const STYLES = await Bun.file(join(import.meta.dir, "styles.css")).text();

const HTML = `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="theme-color" content="#05070b" />
  <title>Kvist Mission Control</title>
  <link rel="preconnect" href="https://fonts.googleapis.com" />
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
  <link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;600;700&display=swap" />
  <style>${STYLES}</style>
</head>
<body>
  <div id="root"></div>
  <script type="module" src="/client.js"></script>
</body>
</html>`;

const sessions = new WeakMap<object, KvistLiveSession<Transaction<Database>, { operatorId: string }>>();

Bun.serve<{ operatorId: string }>({
  port: HTTP_PORT,
  async fetch(req, server) {
    const url = new URL(req.url);

    if (url.pathname === "/ws") {
      if (server.upgrade(req, { data: { operatorId: "commander" } })) return;
      return new Response("upgrade failed", { status: 400 });
    }
    if (url.pathname === "/") {
      return new Response(HTML, { headers: { "Content-Type": "text/html; charset=utf-8" } });
    }
    if (url.pathname === "/client.js") {
      return new Response(clientJs, {
        headers: { "Content-Type": "application/javascript; charset=utf-8" },
      });
    }

    if (url.pathname === "/api/status" && req.method === "GET") {
      return Response.json({
        metrics: kvistLive.metrics,
        stormActive: stormTimer !== null,
        stormCommits,
        stormNoiseCommits,
        fullScanAlerts,
        agents: [...agents.values()].map(({ timer: _t, ...rest }) => rest),
      });
    }

    if (url.pathname === "/api/storm" && req.method === "POST") {
      const body = (await req.json()) as { active: boolean };
      if (body.active) startStorm();
      else stopStorm();
      return Response.json({ stormActive: stormTimer !== null });
    }

    if (url.pathname === "/api/boost" && req.method === "POST") {
      const body = (await req.json()) as { id: number; sector: Sector; branch?: string };
      const res = await kvistLive.mutate(
        async (trx) => {
          const cur = await trx
            .selectFrom("positions")
            .select(["allocation_usd", "pnl_usd", "health_pct"])
            .where("id", "=", body.id)
            .executeTakeFirst();
          if (!cur) return { ok: false };
          const nextHealth = Math.min(99, Number(cur.health_pct) + 12);
          const nextPnl = Number(cur.pnl_usd) + 4500;
          await trx
            .updateTable("positions")
            .set({
              health_pct: nextHealth,
              pnl_usd: nextPnl,
              status: nextHealth >= 88 ? "optimized" : "nominal",
            })
            .where("id", "=", body.id)
            .execute();
          const allPos = await trx
            .selectFrom("positions")
            .select(["allocation_usd", "pnl_usd"])
            .where("sector", "=", body.sector)
            .execute();
          const totalVal = allPos.reduce(
            (s, p) => s + Number(p.allocation_usd) + Number(p.pnl_usd),
            0,
          );
          await trx
            .insertInto("telemetry_ticks")
            .values({
              id: nextTickId++,
              sector: body.sector,
              seq: nextTickSeq++,
              value_usd: totalVal,
              latency_ms: 9,
            })
            .execute();
          return { ok: true };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    if (url.pathname === "/api/clearance" && req.method === "POST") {
      const body = (await req.json()) as { sector: Sector; grant: boolean; branch?: string };
      const res = await kvistLive.mutate(
        async (trx) => {
          await trx
            .deleteFrom("sector_clearance")
            .where("sector", "=", body.sector)
            .where("operator_id", "=", "commander")
            .execute();
          if (body.grant) {
            const id = body.sector === "compute" ? 1 : body.sector === "energy" ? 2 : 3;
            await trx
              .insertInto("sector_clearance")
              .values({
                id,
                sector: body.sector,
                operator_id: "commander",
                level: "L5-COMMAND",
              })
              .execute();
          }
          return { granted: body.grant };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    if (url.pathname === "/api/ddl" && req.method === "POST") {
      ddlCount += 1;
      const col = `meta_v${ddlCount}`;
      await pool.query(`ALTER TABLE positions ADD COLUMN ${col} TEXT;`);
      const cid = await kvistLive.currentCommit("main");
      return Response.json({ column: col, commitId: cid });
    }

    if (url.pathname === "/api/agent/spawn" && req.method === "POST") {
      const body = (await req.json()) as { sector: Sector };
      const run = await spawnOptimizerAgent(body.sector);
      const { timer: _t, ...pub } = run;
      return Response.json(pub);
    }

    if (url.pathname === "/api/agent/delete" && req.method === "POST") {
      const body = (await req.json()) as { branch: string };
      const run = agents.get(body.branch);
      if (!run) return Response.json({ error: "agent branch not found" }, { status: 404 });
      if (run.timer) clearInterval(run.timer);
      agents.delete(run.branch);
      await kvistLive.deleteBranch(run.branch);
      return Response.json({ deleted: true });
    }

    return new Response("Not Found", { status: 404 });
  },
  websocket: {
    open(ws) {
      const sess = new KvistLiveSession(kvistLive, ws, {
        auth: { operatorId: ws.data.operatorId },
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

console.log(`[demo-extreme] KvistDB on :${dbPort} | War Room ready at http://127.0.0.1:${HTTP_PORT}`);
