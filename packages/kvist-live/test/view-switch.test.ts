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
  const db = { fail: false, head: 7 };
  const runner: TransactionRunner<{ at: number }> = {
    maxConnections: 20,
    execRaw: async (sql) => {
      if (db.fail) throw new Error("database is gone");
      return sql.includes("kvist_current_commit") ? [{ cid: db.head }] : [];
    },
    runInTransaction: (fn) => {
      const trx = { at: db.head };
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
      const result = { branch, at: trx.at === db.head ? null : trx.at, version: state.version };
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
      const { pinnedCommit } = page.shown();

      const { reached, release } = page.hold("b");
      go(page.client);
      await reached;
      await flush();
      page.state.version = 2;
      await page.engine.invalidateTag("a");
      // "a" would already be in the new view, and "b" still in the old one.
      const old = page.shown();
      expect(old).toMatchObject({ branch: "main", pinnedCommit });
      for (const result of [old.a, old.b]) {
        expect(result).toMatchObject({ branch: "main", at: pinnedCommit });
      }

      const before = page.batches().length;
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

  it("still reaches every query if one of them cannot load in the other view", async () => {
    for (const go of [
      (c: KvistLiveClient) => c.setBranch("side"),
      (c: KvistLiveClient) => c.setTimeTravel(null),
    ]) {
      const page = await openPage();
      const { reached, release } = page.hold("b");
      go(page.client);
      await reached;
      await flush();
      await page.engine.invalidateTag("a");
      page.db.fail = true;
      release();
      await page.settled();
      page.db.fail = false;
      expect(page.engine.metrics.activeSharedSubscriptions).toBe(2);

      // Not even a query that loads later moves the page to the other view.
      page.client.subscribeQuery("a", "new", () => {});
      page.client.refreshDevState();
      await page.settled();
      page.state.version = 2;
      await page.engine.invalidateTag("both");
      expect(page.shown()).toEqual(view("main", null, 2));

      page.client.setTimeTravel(3);
      await page.settled();
      expect(page.shown()).toEqual(view("main", 3, 2));
      page.client.close();
    }
  });
});

it("shows the older data of a branch that was reset when the page loads it again", async () => {
  const page = await openPage();
  page.db.head = 3;
  page.state.version = 2;
  page.client.setTimeTravel(null);
  await page.settled();
  expect(page.shown()).toEqual(view("main", null, 2));
  expect(page.client.getDevState().serverCommitId).toBe(3);
  page.client.close();
});

it("sends a commit to everybody who shares a query, also if one page has loaded it already", async () => {
  let head = 7;
  let readSet = "";
  const runner: TransactionRunner<null> = {
    execRaw: async (sql, params) => {
      if (sql.includes("kvist_register_read_set")) readSet = String(params![0]);
      return sql.includes("kvist_current_commit") ? [{ cid: head }] : [];
    },
    runInTransaction: (fn) => fn({ trx: null, execRaw: runner.execRaw }),
  };
  const engine = createKvistLive<null, null>({ runner, connectionString: URL });
  engine.defineQuery("head", async () => head, { shared: true });
  const open = async (id: string, snapshotCommit?: number) => {
    const got: LiveCommitBatchMessage[] = [];
    const subscriber = { id, sendBatch: (batch: LiveCommitBatchMessage) => void got.push(batch) };
    await engine.subscribe({ subscriber, subKey: id, queryName: "head", input: null, auth: null, snapshotCommit });
    return got;
  };
  const first = await open("first");
  head = 8;
  // This page comes back to live data before the engine hears of commit 8.
  const second = await open("second", 8);
  const internals = engine as unknown as {
    branch(name: string): Promise<unknown>;
    handleReactiveNotification(state: unknown, event: object): Promise<void>;
  };
  const commit = async () =>
    internals.handleReactiveNotification(await internals.branch("main"), {
      branch: "main",
      commit: head,
      invalidated: [readSet],
    });
  await commit();
  expect(first.map((b) => b.patches.map((p) => p.data))).toEqual([[8]]);
  expect(second.map((b) => b.patches)).toEqual([[]]);
  await commit();
  expect(first).toHaveLength(1);
});

describe("what a subscriber without a page has got", () => {
  /** Shared query "q" on an engine where the test decides the commit, the data and the order. */
  const setup = async () => {
    const db = { head: 7, value: "v1", readSet: "" };
    const holds: Array<{ reached: () => void; release: Promise<void> }> = [];
    const runner: TransactionRunner<null> = {
      maxConnections: 20,
      execRaw: async (sql, params) => {
        if (sql.includes("kvist_register_read_set")) db.readSet = String(params![0]);
        return sql.includes("kvist_current_commit") ? [{ cid: db.head }] : [];
      },
      runInTransaction: (fn) => fn({ trx: null, execRaw: runner.execRaw }),
    };
    const engine = createKvistLive<null, null>({ runner, connectionString: URL });
    const query = async ({ dependsOn }: { dependsOn: (tag: string) => void }) => {
      dependsOn("tag");
      const { value } = db;
      const held = holds.shift();
      held?.reached();
      await held?.release;
      return value;
    };
    engine.defineQuery("q", query, { shared: true });
    const internals = engine as unknown as {
      branch(name: string): Promise<unknown>;
      resync(state: unknown): Promise<void>;
      handleReactiveNotification(state: unknown, event: object): Promise<void>;
    };
    const main = await internals.branch("main");
    return {
      db,
      engine,
      hold: () => {
        const reached = Promise.withResolvers<void>();
        const release = Promise.withResolvers<void>();
        holds.push({ reached: reached.resolve, release: release.promise });
        return { reached: reached.promise, release: release.resolve };
      },
      subscribe: async (id: string, snapshotCommit?: number) => {
        const updates: unknown[] = [];
        const { patch, unsubscribe } = await engine.subscribe({
          subscriber: {
            id,
            sendBatch: (batch) => void updates.push(...batch.patches.map((p) => p.data)),
          },
          subKey: id,
          queryName: "q",
          input: null,
          auth: null,
          snapshotCommit,
        });
        return { first: patch.data, updates, unsubscribe };
      },
      resync: () => internals.resync(main),
      commit: (head: number, value: string) => {
        Object.assign(db, { head, value });
        const event = { branch: "main", commit: head, invalidated: [db.readSet] };
        return internals.handleReactiveNotification(main, event);
      },
    };
  };

  it("follows a branch that was reset, also if another page loaded it first", async () => {
    const { db, subscribe, resync, commit } = await setup();
    db.head = 100;
    const sub = await subscribe("sub");
    Object.assign(db, { head: 3, value: "old" });
    const page = await subscribe("page", 3);
    await resync();
    await page.unsubscribe();
    await commit(4, "v4");
    expect(sub.updates).toEqual(["old", "v4"]);
  });

  it("does not get the result of a tag update after that of a newer commit", async () => {
    const { db, engine, hold, subscribe, commit } = await setup();
    const sub = await subscribe("sub");
    db.value = "v2";
    const { reached, release } = hold();
    const tagUpdate = engine.invalidateTag("tag");
    await reached;
    await commit(8, "v3");
    release();
    await tagUpdate;
    await commit(9, "v3");
    expect(sub.updates).toEqual(["v3"]);
  });

  it("gets the newest data if a tag update overtakes the first load", async () => {
    const { db, engine, hold, subscribe } = await setup();
    await subscribe("other");
    const { reached, release } = hold();
    const loads = subscribe("sub", 7);
    await reached;
    db.value = "v2";
    await engine.invalidateTag("tag");
    release();
    const sub = await loads;
    expect(sub.first).toBe("v2");
    db.value = "v1";
    await engine.invalidateTag("tag");
    expect(sub.updates).toEqual(["v2", "v1"]);
  });
});

/** Lets everything finish that does not wait for a `hold()`: none of it uses timers. */
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));
