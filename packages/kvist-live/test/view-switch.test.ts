import { describe, expect, it } from "bun:test";
import {
  createKvistLive,
  KvistLiveSession,
  type LiveCommitBatchMessage,
  type ServerToClientMessage,
  type TransactionRunner,
} from "../src/index";
import { KvistLiveClient, type WebSocketConstructorLike } from "../../kvist-react/src/store";

const URL = "postgresql://postgres@127.0.0.1:1/none";

interface Result {
  branch: string;
  /** The time-travel pin, or `null` for live data. */
  at: number | null;
  version: number;
}

/**
 * A page with the live queries "a" and "b" in a real client and session. No timers: a test holds
 * back one run of a query with `hold()`, and so decides what finishes first.
 */
async function openPage() {
  const db = { fail: false };
  const runner: TransactionRunner<{ at: number }> = {
    maxConnections: 20,
    execRaw: async (sql) => {
      if (db.fail) throw new Error("database is gone");
      return sql.includes("kvist_current_commit") ? [{ cid: 7 }] : [];
    },
    runInTransaction: (fn) => {
      const trx = { at: 7 };
      const execRaw = async (sql: string) => {
        const pin = /as_of_commit = (\d+)/.exec(sql);
        if (pin) trx.at = Number(pin[1]);
        return runner.execRaw(sql);
      };
      return fn({ trx, execRaw });
    },
  };
  const engine = createKvistLive<{ at: number }, null>({
    runner,
    connectionString: URL,
    connect: () => runner,
    branches: {
      list: async () => [{ name: "main", headCommit: 7 }, { name: "side", headCommit: 7 }],
      url: async () => URL,
      create: async () => URL,
      commits: async () => [],
      reset: async () => {},
      delete: async () => {},
    },
  });

  const state = { version: 1 };
  const holds: Array<{ name: string; reached: () => void; release: Promise<void> }> = [];
  /** The next run of query `name` reads its data and then waits for `release()`. */
  const hold = (name: string) => {
    const reached = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    holds.push({ name, reached: reached.resolve, release: release.promise });
    return { reached: reached.promise, release: release.resolve };
  };
  for (const name of ["a", "b"]) {
    engine.defineQuery(name, async ({ trx, branch, dependsOn }): Promise<Result> => {
      dependsOn(name);
      dependsOn("both");
      const result = { branch, at: trx.at === 7 ? null : trx.at, version: state.version };
      const i = holds.findIndex((h) => h.name === name);
      if (i !== -1) {
        const [held] = holds.splice(i, 1);
        held!.reached();
        await held!.release;
      }
      return result;
    });
  }

  const got: ServerToClientMessage[] = [];
  const jobs: Promise<void>[] = [];
  const link = { stalled: false };
  class Socket {
    readyState = 1;
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: string }) => void) | null = null;
    private readonly session = new KvistLiveSession(
      engine,
      {
        send: (data) => {
          if (link.stalled) return 0;
          got.push(JSON.parse(data));
          this.onmessage?.({ data });
        },
        getBufferedAmount: () => (link.stalled ? 1 : 0),
      },
      { auth: null, allowDevTools: true },
    );
    constructor() {
      queueMicrotask(() => this.onopen?.());
    }
    send(data: string) {
      jobs.push(this.session.handleRawMessage(data));
    }
    close() {
      void this.session.close();
    }
  }
  const client = new KvistLiveClient({
    url: "ws://test",
    WebSocketImpl: Socket as unknown as WebSocketConstructorLike,
  });
  await Promise.resolve();
  const close = ["a", "b"].map((name) => client.subscribeQuery(name, null, () => {}));
  /** Until the server has handled everything that the page asked for. */
  const settled = () => Promise.all(jobs);
  await settled();

  return {
    client,
    engine,
    state,
    db,
    link,
    hold,
    settled,
    closeQueries: () => close.forEach((fn) => fn()),
    batches: () => got.filter((m): m is LiveCommitBatchMessage => m.type === "batch"),
    /** What the page shows, and the view that it says it shows. */
    shown: () => {
      const { branch, pinnedCommit } = client.getDevState();
      const [a, b] = ["a", "b"].map((name) => client.getQuerySnapshot<Result>(name, null).data);
      return { branch, pinnedCommit, a, b };
    },
    /** A new version whose update has the new result of "a", but still waits for "b". */
    startUpdate: async () => {
      state.version += 1;
      const { reached, release } = hold("b");
      const sent = engine.invalidateTag("both");
      await reached;
      await flush();
      return async () => {
        release();
        await sent;
      };
    },
  };
}

/** A page where both queries show the same view. */
const view = (branch: string, at: number | null, version: number) => ({
  branch,
  pinnedCommit: at,
  a: { branch, at, version },
  b: { branch, at, version },
});

describe("an update that is sent after the page switched to another view", () => {
  type Client = KvistLiveClient;
  const switches: Array<[string, Array<(c: Client) => void>, string, number | null]> = [
    ["live -> time travel", [(c) => c.setTimeTravel(3)], "main", 3],
    ["live -> time travel -> other commit", [(c) => c.setTimeTravel(3), (c) => c.setTimeTravel(4)], "main", 4],
    ["branch -> other branch", [(c) => c.setBranch("side")], "side", null],
    ["branch -> other branch -> back", [(c) => c.setBranch("side"), (c) => c.setBranch("main")], "main", null],
    ["live -> time travel -> live", [(c) => c.setTimeTravel(3), (c) => c.setTimeTravel(null)], "main", null],
    ["branch -> time travel on other branch", [(c) => c.setBranch("side"), (c) => c.setTimeTravel(3)], "side", 3],
  ];
  for (const [name, steps, branch, at] of switches) {
    it(`does not replace the new view: ${name}`, async () => {
      const page = await openPage();
      expect(page.shown()).toEqual(view("main", null, 1));
      const finishUpdate = await page.startUpdate();
      page.state.version += 1;
      for (const step of steps) step(page.client);
      await page.settled();
      expect(page.shown()).toEqual(view(branch, at, 3));

      const before = page.batches().length;
      await finishUpdate();
      expect(page.shown()).toEqual(view(branch, at, 3));
      expect(page.batches()).toHaveLength(before);
      page.client.close();
    });
  }

  it("does not replace the new view of a browser that reads slowly", async () => {
    const page = await openPage();
    page.link.stalled = true;
    const finishUpdate = await page.startUpdate();
    page.client.setTimeTravel(3);
    await page.settled();
    await finishUpdate();
    page.link.stalled = false;
    for (let i = 0; i < 100 && page.shown().pinnedCommit === null; i++) await Bun.sleep(10);
    await Bun.sleep(80);
    expect(page.shown()).toEqual(view("main", 3, 2));
    page.client.close();
  });

  it("does not bring back the old view of a page that closed its queries", async () => {
    const page = await openPage();
    const finishUpdate = await page.startUpdate();
    page.closeQueries();
    page.client.setTimeTravel(3);
    await page.settled();
    await finishUpdate();
    expect(page.client.getDevState().pinnedCommit).toBe(3);
    page.client.close();
  });
});

describe("an update while the page loads another view", () => {
  for (const [name, start, go, branch] of [
    ["time travel -> live", (c) => c.setTimeTravel(3), (c) => c.setTimeTravel(null), "main"],
    ["branch -> other branch", () => {}, (c) => c.setBranch("side"), "side"],
  ] as Array<[string, (c: KvistLiveClient) => void, (c: KvistLiveClient) => void, string]>) {
    it(`waits until every query has loaded: ${name}`, async () => {
      const page = await openPage();
      start(page.client);
      await page.settled();
      const before = page.batches().length;
      const old = page.shown();

      const { reached, release } = page.hold("b");
      go(page.client);
      await reached;
      await flush();
      page.state.version = 2;
      await page.engine.invalidateTag("a");
      // "a" would already be in the new view, and "b" still in the old one.
      expect(page.shown()).toEqual(old);

      release();
      await page.settled();
      const [first, second] = page.batches().slice(before);
      expect(first!.patches.map((p) => p.queryName)).toEqual(["a", "b"]);
      expect(second!.patches.map((p) => p.queryName)).toEqual(["a"]);
      expect(page.shown()).toEqual({
        ...view(branch, null, 1),
        a: { branch, at: null, version: 2 },
      });
      page.client.close();
    });
  }

  it("still reaches the page if the other view cannot load", async () => {
    const page = await openPage();
    page.client.setTimeTravel(null);
    await page.settled();
    page.db.fail = true;
    page.client.setTimeTravel(null);
    await page.settled();
    page.db.fail = false;
    page.state.version = 2;
    await page.engine.invalidateTag("both");
    expect(page.shown()).toEqual(view("main", null, 2));

    page.client.setTimeTravel(3);
    await page.settled();
    expect(page.shown()).toEqual(view("main", 3, 2));
    page.client.close();
  });
});

/** Lets everything finish that does not wait for a `hold()`: none of it uses timers. */
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
