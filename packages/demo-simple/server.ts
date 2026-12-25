import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import net from "node:net";
import { Kysely, PostgresDialect, sql, type Transaction } from "kysely";
import { Pool } from "pg";
import { createKvistLive, kvistdbBranches, kyselyAdapter, KvistLiveSession } from "@kvist/live";

interface Database {
  org_members: {
    id: number;
    org_id: string;
    user_id: string;
    role: string;
  };
  tasks: {
    id: number;
    org_id: string;
    title: string;
    status: "todo" | "doing" | "done";
    owner: string;
    internal_audit: string;
  };
}

const HTTP_PORT = Number(process.env.PORT ?? 4101);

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

// 1. Spawn embedded KvistDB native Rust binary
const tempDir = mkdtempSync(join(tmpdir(), "kvist-demo-simple-"));
const dbPort = await getFreePort();
const repoRoot = resolve(import.meta.dir, "../..");
const kvistBin = join(repoRoot, "target/debug/kvistdb");

const kvistProc = Bun.spawn(
  [kvistBin, "--data-dir", tempDir, "--listen", `127.0.0.1:${dbPort}`],
  { stdout: "pipe", stderr: "pipe" },
);

process.on("SIGINT", () => {
  kvistProc.kill();
  rmSync(tempDir, { recursive: true, force: true });
  process.exit(0);
});
process.on("SIGTERM", () => {
  kvistProc.kill();
  rmSync(tempDir, { recursive: true, force: true });
  process.exit(0);
});

await waitForPort(dbPort);

const branches = kvistdbBranches({ dataDir: tempDir });
const connectionString = await branches.url("main");
const pool = new Pool({ connectionString, max: 12 });
const db = new Kysely<Database>({ dialect: new PostgresDialect({ pool }) });

// 2. Seed initial schema + realistic tasks
await pool.query(`
  CREATE TABLE org_members (
    id INT PRIMARY KEY,
    org_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    role TEXT NOT NULL
  );
  CREATE INDEX idx_org_members_org ON org_members (org_id);

  CREATE TABLE tasks (
    id INT PRIMARY KEY,
    org_id TEXT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    owner TEXT NOT NULL,
    internal_audit TEXT NOT NULL
  );
  CREATE INDEX idx_tasks_org ON tasks (org_id);

  INSERT INTO org_members VALUES
    (1, 'acme', 'alice', 'owner'),
    (2, 'beta', 'alice', 'member');

  INSERT INTO tasks VALUES
    (1, 'acme', 'Wire KvistDB ReadSet tracking', 'done', 'Alice', 'init'),
    (2, 'acme', 'Ship commit-aware optimistic UI', 'doing', 'Marcus', 'init'),
    (3, 'acme', 'Test live CommitId time-travel slider', 'todo', 'Alice', 'init'),
    (4, 'acme', 'Try revoking org_members access live', 'todo', 'Elena', 'init'),
    (10, 'beta', 'Prepare Q3 beta roadmap', 'doing', 'Sam', 'init'),
    (11, 'beta', 'Benchmark CoW branch latency', 'todo', 'Priya', 'init');
`);

// 3. Create Convex-grade reactive KvistLiveEngine on top of standard Kysely!
const kvistLive = createKvistLive<Transaction<Database>, { userId: string }>({
  runner: kyselyAdapter(db),
  connectionString,
  branches,
  // Every branch has its own connection string, so each gets its own pool.
  connect: (url) => {
    const pool = new Pool({ connectionString: url, max: 5 });
    pool.on("error", () => {}); // lost connections are replaced; without this Node exits
    return kyselyAdapter(new Kysely<Database>({ dialect: new PostgresDialect({ pool }) }));
  },
  warnOnFullTableScan: true,
});

// Whole-function reactive query: RBAC check + indexed tasks + deterministic NOW() + TS summary!
kvistLive.defineQuery<{ orgId: string }, unknown>(
  "tasks.board",
  async ({ trx, input, auth }) => {
    const member = await trx
      .selectFrom("org_members")
      .select(["role"])
      .where("org_id", "=", input.orgId)
      .where("user_id", "=", auth.userId)
      .executeTakeFirst();

    if (!member) {
      const err = new Error(`Access revoked for workspace "${input.orgId}"`) as Error & {
        code?: string;
      };
      err.code = "FORBIDDEN";
      throw err;
    }

    const rows = await trx
      .selectFrom("tasks")
      .select(["id", "title", "status", "owner"])
      .where("org_id", "=", input.orgId)
      .orderBy("id", "asc")
      .execute();

    const tasks = rows.map((r) => ({
      id: Number(r.id),
      title: r.title,
      status: r.status,
      owner: r.owner,
    }));

    return {
      orgId: input.orgId,
      role: member.role,
      tasks,
      counts: {
        todo: tasks.filter((t) => t.status === "todo").length,
        doing: tasks.filter((t) => t.status === "doing").length,
        done: tasks.filter((t) => t.status === "done").length,
      },
    };
  },
  { authKey: (a) => a.userId },
);

kvistLive.defineQuery<null, string>(
  "system.clock",
  async ({ trx }) => {
    const nowRow = await sql<{ ts: Date | string }>`SELECT NOW() AS ts`.execute(trx);
    const rawTs = nowRow.rows[0]?.ts;
    return rawTs instanceof Date ? rawTs.toISOString() : rawTs ? new Date(rawTs).toISOString() : "";
  },
  { shared: true },
);

// Second live query on the same page to demonstrate atomic CommitId batching (zero tearing!)
kvistLive.defineQuery<{ orgId: string }, unknown>(
  "tasks.progress",
  async ({ trx, input }) => {
    const rows = await trx
      .selectFrom("tasks")
      .select(["status"])
      .where("org_id", "=", input.orgId)
      .execute();
    const total = rows.length;
    const done = rows.filter((r) => r.status === "done").length;
    return { total, done, pct: total === 0 ? 0 : Math.round((done / total) * 100) };
  },
);

await kvistLive.start();

// 4. Bundle React client once via Bun.build
const buildOut = await Bun.build({
  entrypoints: [join(import.meta.dir, "client.tsx")],
  target: "browser",
  minify: false,
  sourcemap: "inline",
});
if (!buildOut.success) {
  console.error("Failed building demo-simple client:", buildOut.logs);
  process.exit(1);
}
const clientJs = await buildOut.outputs[0]!.text();

const STYLES = await Bun.file(join(import.meta.dir, "styles.css")).text();

const HTML = `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="theme-color" content="#0a0c0b" />
  <title>Kvist Live Tasks</title>
  <link rel="preconnect" href="https://fonts.googleapis.com" />
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
  <link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;600&display=swap" />
  <style>${STYLES}</style>
</head>
<body>
  <div id="root"></div>
  <script type="module" src="/client.js"></script>
</body>
</html>`;

let nextTaskId = 100;
const sessions = new WeakMap<object, KvistLiveSession<Transaction<Database>, { userId: string }>>();

Bun.serve<{ userId: string }>({
  port: HTTP_PORT,
  async fetch(req, server) {
    const url = new URL(req.url);

    if (url.pathname === "/ws") {
      const userId = url.searchParams.get("user") ?? "alice";
      if (server.upgrade(req, { data: { userId } })) return;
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

    if (url.pathname === "/api/metrics" && req.method === "GET") {
      return Response.json(kvistLive.metrics);
    }

    if (url.pathname === "/api/tasks" && req.method === "POST") {
      const body = (await req.json()) as {
        orgId: string;
        title: string;
        owner?: string;
        branch?: string;
      };
      const id = nextTaskId++;
      const res = await kvistLive.mutate(
        async (trx) => {
          await trx
            .insertInto("tasks")
            .values({
              id,
              org_id: body.orgId,
              title: body.title.trim(),
              status: "todo",
              owner: body.owner ?? "Alice",
              internal_audit: `created:${Date.now()}`,
            })
            .execute();
          return { id };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    if (url.pathname === "/api/tasks/status" && req.method === "POST") {
      const body = (await req.json()) as {
        id: number;
        status: "todo" | "doing" | "done";
        branch?: string;
      };
      const res = await kvistLive.mutate(
        async (trx) => {
          await trx
            .updateTable("tasks")
            .set({ status: body.status })
            .where("id", "=", body.id)
            .execute();
          return { ok: true };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    if (url.pathname === "/api/tasks/delete" && req.method === "POST") {
      const body = (await req.json()) as { id: number; branch?: string };
      const res = await kvistLive.mutate(
        async (trx) => {
          await trx.deleteFrom("tasks").where("id", "=", body.id).execute();
          return { ok: true };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    if (url.pathname === "/api/tasks/noise" && req.method === "POST") {
      const body = (await req.json()) as { orgId: string; branch?: string };
      const res = await kvistLive.mutate(
        async (trx) => {
          await trx
            .updateTable("tasks")
            .set({ internal_audit: `silent-audit-${Date.now()}` })
            .where("org_id", "=", body.orgId)
            .execute();
          return { ok: true };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    if (url.pathname === "/api/access" && req.method === "POST") {
      const body = (await req.json()) as { orgId: string; grant: boolean; branch?: string };
      const res = await kvistLive.mutate(
        async (trx) => {
          if (body.grant) {
            await trx
              .deleteFrom("org_members")
              .where("org_id", "=", body.orgId)
              .where("user_id", "=", "alice")
              .execute();
            await trx
              .insertInto("org_members")
              .values({
                id: body.orgId === "acme" ? 1 : 2,
                org_id: body.orgId,
                user_id: "alice",
                role: body.orgId === "acme" ? "owner" : "member",
              })
              .execute();
          } else {
            await trx
              .deleteFrom("org_members")
              .where("org_id", "=", body.orgId)
              .where("user_id", "=", "alice")
              .execute();
          }
          return { granted: body.grant };
        },
        { branch: body.branch },
      );
      return Response.json(res);
    }

    return new Response("Not Found", { status: 404 });
  },
  websocket: {
    open(ws) {
      const sess = new KvistLiveSession(kvistLive, ws, {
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

console.log(`[demo-simple] KvistDB on :${dbPort} | Demo ready at http://127.0.0.1:${HTTP_PORT}`);
