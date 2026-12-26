import { describe, expect, it } from "bun:test";
import { EventEmitter } from "node:events";
import type { Pool, PoolClient } from "pg";
import {
  createKvistLive,
  drizzleAdapter,
  KvistLiveSession,
  kyselyAdapter,
  pgPoolAdapter,
  sanitizeCommitId,
  sanitizeIdent,
  surviveLostConnections,
  type TransactionRunner,
} from "../src/index";

describe("@kvist/live unit tests", () => {
  describe("sanitizers", () => {
    it("accepts valid identifiers and rejects SQL injection or invalid characters", () => {
      expect(sanitizeIdent("main", "branch")).toBe("main");
      expect(sanitizeIdent("agent_1.preview-2", "branch")).toBe("agent_1.preview-2");
      expect(() => sanitizeIdent("", "branch")).toThrow("Invalid branch");
      expect(() => sanitizeIdent("main; DROP TABLE users", "branch")).toThrow("Invalid branch");
      expect(() => sanitizeIdent("../etc/passwd", "branch")).toThrow("Invalid branch");
      expect(() => sanitizeIdent("a".repeat(129), "branch")).toThrow("Invalid branch");
      expect(() => sanitizeIdent(123, "branch")).toThrow("Invalid branch");
    });

    it("accepts null/undefined or positive safe integers for commitId", () => {
      expect(sanitizeCommitId(null)).toBeNull();
      expect(sanitizeCommitId(undefined)).toBeNull();
      expect(sanitizeCommitId(1)).toBe(1);
      expect(sanitizeCommitId(42_000)).toBe(42_000);

      for (const bad of [0, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, "42", "latest; DELETE"]) {
        expect(() => sanitizeCommitId(bad)).toThrow("Invalid commitId");
      }
    });
  });

  describe("surviveLostConnections", () => {
    it("swallows error events on the pool and each acquired client without crashing", () => {
      const fakePool = new EventEmitter();
      const fakeClient = new EventEmitter();

      const ret = surviveLostConnections(fakePool as unknown as Pool);
      expect(ret).toBe(fakePool as unknown as Pool);

      // Should not throw Unhandled 'error' event
      fakePool.emit("error", new Error("terminating connection due to administrator command"));
      fakePool.emit("acquire", fakeClient as unknown as PoolClient);
      fakeClient.emit("error", new Error("socket closed"));

      // Re-acquiring the same client attaches only one listener
      fakePool.emit("acquire", fakeClient as unknown as PoolClient);
      expect(fakeClient.listenerCount("error")).toBe(1);
    });
  });

  describe("adapters", () => {
    it("pgPoolAdapter runs BEGIN/COMMIT, ROLLBACK on error, and delegates close", async () => {
      const queries: string[] = [];
      let released = 0;
      let ended = false;
      const client = Object.assign(new EventEmitter(), {
        query: async (sql: string) => {
          queries.push(sql);
          return { rows: [{ ok: 1 }] };
        },
        release: () => {
          released += 1;
        },
      });
      const pool = Object.assign(new EventEmitter(), {
        connect: async () => client,
        query: async (sql: string) => {
          queries.push(`pool:${sql}`);
          return { rows: [{ standalone: true }] };
        },
        end: async () => {
          ended = true;
        },
      });

      const runner = pgPoolAdapter(pool as unknown as Pool);
      const val = await runner.runInTransaction(async ({ execRaw }) => {
        const rows = await execRaw("SELECT 1");
        return rows[0]?.ok;
      });
      expect(val).toBe(1);
      expect(queries).toEqual(["BEGIN", "SELECT 1", "COMMIT"]);
      expect(released).toBe(1);

      queries.length = 0;
      await expect(
        runner.runInTransaction(async () => {
          throw new Error("boom");
        }),
      ).rejects.toThrow("boom");
      expect(queries).toEqual(["BEGIN", "ROLLBACK"]);
      expect(released).toBe(2);

      const standalone = await runner.execRaw("SELECT 2");
      expect(standalone).toEqual([{ standalone: true }]);

      await runner.close?.();
      expect(ended).toBe(true);
    });

    it("pgPoolAdapter.runMutation captures exact post-COMMIT kvist_last_commit on same connection", async () => {
      const queries: string[] = [];
      let commitCounter = 10;
      const client = Object.assign(new EventEmitter(), {
        query: async (sql: string) => {
          queries.push(sql);
          if (sql.includes("last_cid")) {
            return { rows: [{ last_cid: String(commitCounter), cur_cid: String(commitCounter + 5) }] };
          }
          if (sql.includes("kvist_last_commit")) {
            return { rows: [{ cid: String(commitCounter) }] };
          }
          if (sql === "COMMIT") {
            commitCounter = 11;
          }
          return { rows: [] };
        },
        release: () => {},
      });
      const pool = Object.assign(new EventEmitter(), {
        connect: async () => client,
        query: async () => ({ rows: [] }),
        end: async () => {},
      });

      const runner = pgPoolAdapter(pool as unknown as Pool);
      const res = await runner.runMutation!(async ({ execRaw }) => {
        await execRaw("INSERT INTO t VALUES (1)");
        return "done";
      });
      // Must return exact `last_cid` (11), NOT a concurrent `cur_cid` (16)!
      expect(res).toEqual({ result: "done", commitId: 11 });
      expect(queries).toEqual([
        "SELECT kvist_last_commit() AS cid",
        "BEGIN",
        "INSERT INTO t VALUES (1)",
        "COMMIT",
        "SELECT kvist_last_commit() AS last_cid, kvist_current_commit() AS cur_cid",
      ]);
    });

    it("kyselyAdapter executes raw queries on the pinned transaction and calls destroy on close", async () => {
      const calls: Array<{ sql: string; parameters: readonly unknown[] }> = [];
      let destroyed = false;
      const fakeDb = {
        transaction: () => ({
          execute: async <T>(cb: (trx: { executeQuery: (c: any) => Promise<{ rows: any[] }> }) => Promise<T>) =>
            cb({
              executeQuery: async (compiled: any) => {
                calls.push({ sql: compiled.sql, parameters: compiled.parameters });
                return { rows: [{ n: 7 }] };
              },
            }),
        }),
        executeQuery: async <R = unknown>(compiled: any): Promise<{ rows: R[] }> => {
          calls.push({ sql: `db:${compiled.sql}`, parameters: compiled.parameters });
          return { rows: [{ n: 8 } as unknown as R] };
        },
        destroy: async () => {
          destroyed = true;
        },
      };

      const runner = kyselyAdapter(fakeDb);
      const txRes = await runner.runInTransaction(async ({ execRaw }) => execRaw("SELECT $1", [7]));
      expect(txRes).toEqual([{ n: 7 }]);
      const dbRes = await runner.execRaw("SELECT $1", [8]);
      expect(dbRes).toEqual([{ n: 8 }]);
      await runner.close?.();
      expect(destroyed).toBe(true);
      expect(calls).toEqual([
        { sql: "SELECT $1", parameters: [7] },
        { sql: "db:SELECT $1", parameters: [8] },
      ]);
    });

    it("drizzleAdapter unwraps both `{ rows }` and array responses and calls close", async () => {
      let closed = false;
      const fakeDb = {
        transaction: async <T>(cb: (tx: { execute: (q: unknown) => Promise<any> }) => Promise<T>) =>
          cb({
            execute: async (q: any) => ({ rows: [{ q }] }),
          }),
        execute: async (q: any) => [{ direct: q }],
      };

      const runner = drizzleAdapter(
        fakeDb,
        (sqlText, params) => ({ sqlText, params }),
        async () => {
          closed = true;
        },
      );
      const txRows = await runner.runInTransaction(({ execRaw }) => execRaw("SELECT $1", ["a"]));
      expect(txRows).toEqual([{ q: { sqlText: "SELECT $1", params: ["a"] } }]);
      const directRows = await runner.execRaw("SELECT 1");
      expect(directRows).toEqual([{ direct: { sqlText: "SELECT 1", params: [] } }]);
      await runner.close?.();
      expect(closed).toBe(true);
    });
  });

  describe("engine & session guards", () => {
    const noopRunner: TransactionRunner<null> = {
      runInTransaction: async (fn) => fn({ trx: null, execRaw: async () => [] }),
      execRaw: async () => [],
    };

    it("requires `connect` when `branches` is provided", () => {
      expect(() =>
        createKvistLive({
          runner: noopRunner,
          connectionString: "postgresql://postgres@127.0.0.1:5432/postgres",
          branches: {
            list: async () => [],
            url: async () => "",
            create: async () => "",
            commits: async () => [],
            reset: async () => {},
            delete: async () => {},
          },
        }),
      ).toThrow("`branches` needs `connect`");
    });

    it("rejects malformed JSON and blocks all DevTools messages when allowDevTools is false", async () => {
      const engine = createKvistLive({
        runner: noopRunner,
        connectionString: "postgresql://postgres@127.0.0.1:5432/postgres",
      });
      const sent: Array<{ type: string; message?: string; requestId?: string }> = [];
      const sess = new KvistLiveSession(
        engine,
        { send: (d) => sent.push(JSON.parse(d)) },
        { auth: { userId: "u1" } },
      );

      await sess.handleRawMessage("{not valid json");
      await sess.handleRawMessage("null");
      await sess.handleRawMessage("42");
      await sess.handleRawMessage(JSON.stringify({ type: "set_time_travel", commitId: 1 }));
      await sess.handleRawMessage(JSON.stringify({ type: "set_branch", branch: "dev" }));
      await sess.handleRawMessage(JSON.stringify({ type: "get_dev_state" }));
      await sess.handleRawMessage(
        JSON.stringify({ type: "fork_branch", requestId: "req_1", newBranch: "b", commitId: 1 }),
      );

      expect(sent.map((m) => m.message)).toEqual([
        "Invalid JSON message",
        "Invalid JSON message",
        "Invalid JSON message",
        "DevTools time-travel is disabled",
        "DevTools branch switching is disabled",
        "DevTools is disabled",
        "DevTools fork is disabled",
      ]);
      expect(sent[6]?.requestId).toBe("req_1");

      await sess.close();
      await engine.close();
    });
  });
});
