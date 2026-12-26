import { describe, expect, it } from "bun:test";
import {
  createKvistLive,
  KvistLiveSession,
  type LiveCommitBatchMessage,
  type ServerToClientMessage,
  type TransactionRunner,
} from "../src/index";

const URL = "postgresql://postgres@127.0.0.1:1/none";

/** A database that answers after `delayMs` and remembers its registered read sets. */
function fakeDb(delayMs = 2) {
  const db = {
    commit: 7,
    readSets: new Set<string>(),
    running: 0,
    peak: 0,
    fail: false,
    unregisterDelayMs: 0,
    /** How many evaluations find out that a newer commit changed their data. */
    stale: 0,
    /** The commits that queries ran at. */
    pins: [] as number[],
    runner: null as unknown as TransactionRunner<null>,
  };
  /** One connection, which remembers the commit that its transaction reads. */
  const connect = () => {
    let pinned = db.commit;
    return async (sql: string, params: unknown[] = []) => {
      await Bun.sleep(delayMs);
      const pin = /as_of_commit = (\d+)/.exec(sql);
      if (pin) db.pins.push((pinned = Number(pin[1])));
      if (sql.includes("kvist_current_commit")) return [{ cid: db.commit }];
      if (sql.includes("kvist_register_read_set")) {
        db.readSets.add(String(params[0]));
        const stale = db.stale > 0 && db.stale-- > 0;
        const headCommit = Math.max(db.commit, pinned) + 1;
        return [{ summary: JSON.stringify({ commitId: pinned, stale, headCommit }) }];
      }
      if (sql.includes("kvist_unregister_read_set(")) {
        await Bun.sleep(db.unregisterDelayMs);
        db.readSets.delete(String(params[0]));
      }
      return [];
    };
  };
  db.runner = {
    execRaw: (sql, params) => connect()(sql, params),
    async runInTransaction(fn) {
      db.running += 1;
      db.peak = Math.max(db.peak, db.running);
      try {
        if (db.fail) {
          await Bun.sleep(1);
          throw new Error("database is gone");
        }
        return await fn({ trx: null, execRaw: connect() });
      } finally {
        db.running -= 1;
      }
    },
  };
  return db;
}

function setup(maxParallelLoads?: number, poolSize: number | undefined = 10) {
  const main = fakeDb();
  const side = fakeDb();
  const runs: Array<{ branch: string; input: unknown }> = [];
  const errors: Error[] = [];
  const engine = createKvistLive<null, null>({
    runner: { ...main.runner, maxConnections: poolSize },
    maxParallelLoads,
    connectionString: URL,
    onError: (err) => errors.push(err),
    connect: () => ({ ...side.runner, maxConnections: 5 }),
    branches: {
      list: async () => [{ name: "main", headCommit: 7 }, { name: "side", headCommit: 7 }],
      url: async () => URL,
      create: async () => URL,
      commits: async () => [],
      reset: async () => {},
      delete: async () => {},
    },
  });
  engine.defineQuery<{ ms?: number }>("echo", async ({ input, branch }) => {
    runs.push({ branch, input });
    await Bun.sleep(input?.ms ?? 5);
    return { branch, input };
  });
  const open = () => {
    const sent: ServerToClientMessage[] = [];
    const sess = new KvistLiveSession(
      engine,
      { send: (d) => void sent.push(JSON.parse(d)) },
      { auth: null, allowDevTools: true },
    );
    const say = (msg: unknown) => sess.handleRawMessage(JSON.stringify(msg));
    return {
      sess,
      sent,
      say,
      sub: (subKey: string, input: unknown = { subKey }) =>
        say({ type: "subscribe", subKey, queryName: "echo", input }),
      batches: () => sent.filter((m): m is LiveCommitBatchMessage => m.type === "batch"),
    };
  };
  return { main, side, runs, errors, engine, open };
}

const keys = (n: number) => Array.from({ length: n }, (_, i) => `k${i}`);

describe("KvistLiveSession message order", () => {
  it("loads a page's queries in parallel, up to the limit", async () => {
    // [maxParallelLoads, pool size] -> loads at the same time
    for (const [limit, poolSize, peak] of [
      [undefined, 10, 4],
      [undefined, 100, 8],
      [undefined, 5, 2],
      [undefined, 2, 1],
      [undefined, 1, 1],
      [3, 10, 3],
      [1, 10, 1],
      [50, 5, 3],
    ] as const) {
      const { main, open } = setup(limit, poolSize);
      const page = open();
      await Promise.all(keys(12).map((k) => page.sub(k)));
      expect(main.peak).toBe(peak);
      expect(page.batches().map((b) => b.patches[0]!.subKey).sort()).toEqual(keys(12).sort());
    }
  });

  it("does not let a storm of pages multiply the load on the pool", async () => {
    const { main, engine, open } = setup();
    const pages = Array.from({ length: 30 }, () => open());
    await Promise.all(pages.flatMap((p) => keys(5).map((k) => p.sub(k))));
    expect(pages.every((p) => p.batches().length === 5)).toBe(true);
    // One load each, as if every page loaded its queries one by one.
    expect(main.peak).toBe(30);

    // A page that loads alone runs several again.
    main.peak = 0;
    const last = open();
    await Promise.all(keys(20).map((k) => last.sub(k)));
    expect(main.peak).toBe(4);
    expect(main.running).toBe(0);
    await Promise.all([...pages, last].map((p) => p.sess.close()));
    expect(engine.metrics.activeSharedSubscriptions).toBe(0);
    expect(main.readSets.size).toBe(0);
  });

  it("keeps subscribe, unsubscribe and resubscribe of one key in order", async () => {
    const { main, engine, open } = setup();
    const page = open();
    // The first load is the slowest, so any reordering would leave it as the last word.
    void page.sub("a", { ms: 60, v: 1 });
    void page.say({ type: "unsubscribe", subKey: "a" });
    void page.sub("a", { ms: 1, v: 2 });
    void page.sub("b", { ms: 1, v: 3 });
    const last = page.sub("a", { ms: 1, v: 4 });
    await last;
    const seen = page.batches().map((b) => [b.patches[0]!.subKey, (b.patches[0]!.data as any).input.v]);
    expect(seen).toEqual([["b", 3], ["a", 1], ["a", 2], ["a", 4]]);
    expect(engine.metrics.activeSharedSubscriptions).toBe(2);
    expect(main.readSets.size).toBe(2);

    await page.say({ type: "unsubscribe", subKey: "a" });
    expect(engine.metrics.activeSharedSubscriptions).toBe(1);
    await page.sess.close();
    expect(main.readSets.size).toBe(0);
  });

  it("runs a branch switch alone, and reloads every query in one batch", async () => {
    const { main, side, runs, open } = setup();
    const page = open();
    for (const k of keys(4)) void page.sub(k, { k, ms: k === "k0" ? 40 : 1 });
    const switched = page.say({ type: "set_branch", branch: "side" });
    await page.sub("late", { k: "late" });
    await switched;

    // Everything sent before the switch ran on `main`, and everything after it on `side`.
    expect(runs.slice(0, 4).every((r) => r.branch === "main")).toBe(true);
    expect(runs.slice(4).every((r) => r.branch === "side")).toBe(true);
    const onSide = page.batches().filter((b) => b.branch === "side");
    expect(onSide.map((b) => b.patches.map((p) => p.subKey).sort())).toEqual([keys(4), ["late"]]);
    expect(page.batches().slice(0, 4).every((b) => b.branch === "main")).toBe(true);
    // This branch has a smaller pool than `main`, so its own limit.
    expect(side.peak).toBe(2);
    expect(main.readSets.size).toBe(0);
    expect(side.readSets.size).toBe(5);

    await page.say({ type: "set_time_travel", commitId: 3 });
    expect(page.batches().at(-1)).toMatchObject({ branch: "side", commitId: 3, pinnedCommit: 3 });
    expect(page.batches().at(-1)!.patches).toHaveLength(5);
    await page.sess.close();
    expect(side.readSets.size).toBe(0);
  });

  it("stops loading and cleans up when the socket closes in the middle", async () => {
    const { main, runs, engine, open } = setup(3);
    const page = open();
    for (const k of keys(20)) void page.sub(k, { k, ms: 60 });
    while (runs.length < 3) await Bun.sleep(1);
    expect(runs).toHaveLength(3);
    await page.sess.close();
    expect(runs).toHaveLength(3);
    expect(page.sent).toEqual([]);
    expect(engine.metrics.activeSharedSubscriptions).toBe(0);
    await Bun.sleep(20);
    expect(main.readSets.size).toBe(0);

    main.peak = 0;
    const next = open();
    await Promise.all(keys(6).map((k) => next.sub(k)));
    expect(main.peak).toBe(3);
  });

  it("skips waiting queries of closed pages, but not one that another page shares", async () => {
    const { main, runs, engine, open } = setup();
    let sharedRuns = 0;
    const query = async () => ++sharedRuns;
    engine.defineQuery("shared", query, { shared: true });
    const [busy, a, b] = [open(), open(), open()];
    // One page uses all four loads, so everything after that has to wait.
    for (const k of keys(8)) void busy.sub(k, { k, ms: 40 });
    while (runs.length < 4) await Bun.sleep(1);
    const shared = { type: "subscribe", subKey: "s", queryName: "shared", input: null };
    void a.say(shared);
    const loaded = b.say(shared);
    await Bun.sleep(5);
    expect(sharedRuns).toBe(0);
    await Promise.all([a.sess.close(), busy.sess.close(), loaded]);
    expect(b.batches()).toHaveLength(1);
    expect(sharedRuns).toBe(1);
    expect(runs).toHaveLength(4);
    expect(engine.metrics.activeSharedSubscriptions).toBe(1);
    await b.sess.close();
    expect(main.readSets.size).toBe(0);
  });

  it("runs a changed query again even if its only page is closing", async () => {
    const { runs, engine, open } = setup();
    let version = 1;
    const query = async ({ dependsOn }: { dependsOn: (tag: string) => void }) => {
      dependsOn("news");
      return version;
    };
    engine.defineQuery("news", query, { shared: true });
    const news = { type: "subscribe", subKey: "n", queryName: "news", input: null };
    const [a, c] = [open(), open()];
    await a.say(news);
    void a.sub("slow", { ms: 60 });
    while (runs.length < 1) await Bun.sleep(1);
    // The page waits for its slow query before it unsubscribes from the other one.
    const closed = a.sess.close();
    version = 2;
    await engine.invalidateTag("news");
    await c.say(news);
    expect(c.batches()[0]!.patches[0]!.data).toBe(2);
    await closed;
    await c.sess.close();
  });

  it("keeps other pages and updates going while one page's queries never end", async () => {
    const { engine, open } = setup();
    let version = 1;
    const query = async ({ dependsOn }: { dependsOn: (tag: string) => void }) => {
      dependsOn("news");
      return version;
    };
    engine.defineQuery("own", query);
    engine.defineQuery("shared", query, { shared: true });
    engine.defineQuery("hangs", () => new Promise(() => {}));
    const sub = (queryName: string, input: unknown = null) => ({
      type: "subscribe",
      subKey: `${queryName}${input}`,
      queryName,
      input,
    });
    const reader = open();
    await Promise.all(keys(20).map((k) => reader.say(sub("own", k))));

    const stuck = open();
    for (const k of keys(20)) void stuck.say(sub("hangs", k));
    await Bun.sleep(30);
    const others = Array.from({ length: 8 }, () => open());
    await Promise.all(others.flatMap((p) => keys(5).map((k) => p.say(sub("own", k)))));
    expect(others.every((p) => p.batches().length === 5)).toBe(true);
    version = 2;
    await engine.invalidateTag("news");
    for (const p of [reader, ...others]) expect(p.batches().at(-1)!.patches[0]!.data).toBe(2);
    expect(reader.batches().at(-1)!.patches).toHaveLength(20);
  });

  it("does not wait for a shared query that is stuck behind another page's queries", async () => {
    const { side, engine, open } = setup();
    engine.defineQuery("shared", async () => "ok", { shared: true });
    engine.defineQuery("hangs", () => new Promise(() => {}));
    const [stuck, other] = [open(), open()];
    for (const p of [stuck, other]) await p.say({ type: "set_branch", branch: "side" });
    // This branch runs two at a time, so the shared query waits.
    for (const input of [1, 2]) {
      void stuck.say({ type: "subscribe", subKey: `${input}`, queryName: "hangs", input });
    }
    const shared = { type: "subscribe", subKey: "s", queryName: "shared", input: null };
    void stuck.say(shared);
    while (side.running < 2) await Bun.sleep(1);
    await Bun.sleep(10);
    await Promise.all([other.sub("first", { ms: 30 }), other.say(shared)]);
    expect(other.batches()).toHaveLength(2);
    expect(stuck.batches()).toHaveLength(1);
  });

  for (const when of ["runs again because of a newer commit", "waits for the branch to open"]) {
    it(`does not wait for another page's queries when a shared query ${when}`, async () => {
      const { side, engine } = setup();
      const again = when.startsWith("runs again");
      engine.defineQuery("shared", () => Bun.sleep(again ? 30 : 0), { shared: true });
      engine.defineQuery("hangs", () => new Promise(() => {}));
      const got = [0, 0];
      const [stuck, other] = [0, 1].map((i) => {
        const send = () => void (got[i]! += 1);
        const sess = new KvistLiveSession(engine, { send }, { auth: null, branch: "side" });
        return (queryName: string, input: unknown = null) =>
          sess.handleRawMessage(
            JSON.stringify({ type: "subscribe", subKey: `${queryName}${input}`, queryName, input }),
          );
      });
      if (again) await engine.openBranch("side");
      side.stale = again ? 1 : 0;
      // This branch runs two at a time.
      if (again) void stuck!("shared");
      for (const i of [1, 2]) void stuck!("hangs", i);
      if (!again) void stuck!("shared");
      if (again) while (side.running < 2) await Bun.sleep(1);
      await other!("shared");
      expect(side.stale).toBe(0);
      expect(got).toEqual([1, 1]);
    });
  }

  it("runs only the queries of the same page again when a commit overtook one of them", async () => {
    const { main, engine, open } = setup();
    let runs: string[] = [];
    engine.defineQuery<string>("tagged", async ({ input, dependsOn }) => {
      dependsOn(input);
      runs.push(input);
      return runs.length;
    });
    const pages = [open(), open(), open()];
    const sub = (i: number, name: string) =>
      pages[i]!.say({ type: "subscribe", subKey: name, queryName: "tagged", input: `${i}${name}` });
    for (const i of [0, 1, 2]) await Promise.all([sub(i, "a"), sub(i, "b")]);
    const before = pages.map((p) => p.batches().length);
    runs = [];
    main.stale = 1;
    await engine.invalidateTag("0a");
    expect(runs.sort()).toEqual(["0a", "0a", "0b"]);
    // One frame per run, and the last one has both queries.
    expect(pages.map((p, i) => p.batches().length - before[i]!)).toEqual([2, 0, 0]);
    expect(pages[0]!.batches().at(-1)!.patches).toHaveLength(2);
  });

  it("updates a page that opens a shared query while the query catches up", async () => {
    const { main, engine, open } = setup();
    let version = 1;
    let onRun = async () => {};
    engine.defineQuery(
      "shared",
      async ({ dependsOn }) => {
        dependsOn("shared");
        await onRun();
        return version;
      },
      { shared: true },
    );
    const [first, second] = [open(), open()];
    const sub = (page: typeof first) =>
      page.say({ type: "subscribe", subKey: "s", queryName: "shared", input: null });
    const shown = (page: typeof first) => page.batches().flatMap((b) => b.patches).at(-1)?.data;
    await sub(first);
    main.stale = 1;
    // The first run is overtaken by a commit. The second page comes during the next run.
    let nth = 0;
    let early: unknown;
    onRun = async () => {
      nth += 1;
      if (nth !== 2) return;
      await sub(second);
      early = shown(second);
      version = 2;
    };
    await engine.invalidateTag("shared");
    for (let i = 0; i < 100 && shown(second) !== 2; i++) await Bun.sleep(5);
    expect([early, shown(first), shown(second)]).toEqual([1, 2, 2]);
  });

  it("updates another page when a follow-up changes a query that both share", async () => {
    const { main, engine, open } = setup();
    let version = 1;
    engine.defineQuery("own", async ({ dependsOn }) => dependsOn("own"));
    engine.defineQuery("shared", async () => version, { shared: true });
    const [first, second] = [open(), open()];
    const sub = (page: typeof first, queryName: string) =>
      page.say({ type: "subscribe", subKey: queryName, queryName, input: null });
    await Promise.all([sub(first, "own"), sub(first, "shared"), sub(second, "shared")]);
    const shown = (page: typeof first) =>
      page.batches().flatMap((b) => b.patches).filter((p) => p.queryName === "shared").at(-1)?.data;
    expect([first, second].map(shown)).toEqual([1, 1]);
    // No commit names the shared query: it had already registered what it reads by now.
    version = 2;
    main.stale = 1;
    await engine.invalidateTag("own");
    for (let i = 0; i < 100 && shown(second) !== 2; i++) await Bun.sleep(5);
    expect([first, second].map(shown)).toEqual([2, 2]);
  });

  /** Pages with one query per name. Every query has its own name as its tag. */
  async function openPages(
    { engine, open }: ReturnType<typeof setup>,
    results: Record<string, () => unknown>,
    ...pages: string[][]
  ) {
    for (const [name, result] of Object.entries(results)) {
      const run = async ({ dependsOn }: { dependsOn(tag: string): void }) => {
        dependsOn(name);
        return result();
      };
      engine.defineQuery(name, run, { shared: name !== "own" });
    }
    return Promise.all(
      pages.map(async (names) => {
        const page = open();
        const sub = (queryName: string) =>
          page.say({ type: "subscribe", subKey: queryName, queryName, input: null });
        await Promise.all(names.map(sub));
        const shown = (name: string) =>
          page.batches().flatMap((b) => b.patches).filter((p) => p.queryName === name).at(-1)?.data;
        return { ...page, sub, shown };
      }),
    );
  }
  /** Until no query has run for a while. Fails if that never happens. */
  async function untilQuiet(engine: ReturnType<typeof setup>["engine"]) {
    let [runs, since] = [-1, 0];
    for (let i = 0; i < 100 && since < 10; i++) {
      since = engine.metrics.executions === runs ? since + 1 : 0;
      runs = engine.metrics.executions;
      await Bun.sleep(10);
    }
    expect(since).toBe(10);
  }

  it("stops with results that are different at every run", async () => {
    const env = setup();
    const { main, engine } = env;
    let n = 0;
    const next = () => ++n;
    const pages = await openPages(
      env,
      { own: () => 0, x: next, y: next },
      ["own", "x"],
      ["x", "y"],
      ["y"],
    );
    const before = engine.metrics.executions;
    main.stale = 1;
    await engine.invalidateTag("own");
    await untilQuiet(engine);
    // The run that was overtaken, and then one round for each page.
    expect(engine.metrics.executions - before).toBeLessThan(12);
    expect(pages.map((p) => p.batches().at(-1)!.commitId)).toEqual([8, 8, 8]);

    // Without a commit, a tag still reaches every page.
    main.commit = 8;
    for (const tag of ["x", "y", "x"]) await engine.invalidateTag(tag);
    await untilQuiet(engine);
    expect([pages[0]!.shown("x"), pages[1]!.shown("x")]).toEqual([n, n]);
    expect([pages[1]!.shown("y"), pages[2]!.shown("y")]).toEqual([n - 1, n - 1]);
  });

  it("does not try again and again when the database is gone", async () => {
    const env = setup();
    const { main, errors, engine } = env;
    let version = 1;
    let onShared = () => {};
    const results = { own: () => version, shared: () => (onShared(), version) };
    const pages = await openPages(env, results, ["own", "shared"], ["shared"]);
    version = 2;
    main.stale = 1;
    // The follow-up for the first page still works, and the one for the second page does not.
    onShared = () => void (main.fail = true);
    const before = engine.metrics.executions;
    await engine.invalidateTag("own");
    await untilQuiet(engine);
    expect(engine.metrics.executions - before).toBeLessThan(8);
    expect(errors.length).toBeGreaterThan(0);
    expect(errors.length).toBeLessThan(5);

    main.fail = false;
    onShared = () => {};
    version = 3;
    const internals = engine as unknown as {
      branch(name: string): Promise<object>;
      enqueueResync(state: object): Promise<void>;
    };
    await internals.enqueueResync(await internals.branch("main"));
    expect(pages.map((p) => p.shown("shared"))).toEqual([3, 3]);
  });

  it("does not try again and again while a first load runs and the database is gone", async () => {
    const env = setup();
    const { main, errors, engine } = env;
    const gate = Promise.withResolvers<void>();
    let onOwn = () => {};
    const results = { own: () => onOwn(), shared: () => gate.promise.then(() => "ok") };
    const pages = await openPages(env, results, ["own"], []);
    const loads = pages.map((p) => p.sub("shared"));
    while (main.running === 0) await Bun.sleep(1);
    await Bun.sleep(20);
    main.stale = 1;
    onOwn = () => void (main.fail = true);
    const before = engine.metrics.executions;
    await engine.invalidateTag("own");
    await untilQuiet(engine);
    expect(engine.metrics.executions - before).toBeLessThan(6);
    expect(errors.length).toBeLessThan(5);

    main.fail = false;
    gate.resolve();
    await Promise.all(loads);
    await untilQuiet(engine);
    expect(pages.map((p) => p.shown("shared"))).toEqual(["ok", "ok"]);
  });

  for (const [when, overtaken, pins] of [
    ["waits in the queue", 2, [3]],
    ["is about to start", 1, [3]],
    // The run itself and its first follow-up still come before the reload.
    ["comes from a run that starts before the reload", 2, [8, 9, 3]],
  ] as const) {
    it(`drops a follow-up at a reset of the branch if it ${when}`, async () => {
      const { main, engine, open } = setup();
      const gate = Promise.withResolvers<void>();
      let hold: Promise<void> | undefined;
      engine.defineQuery("tagged", async ({ dependsOn }) => {
        dependsOn("tag");
        await hold;
      });
      const page = open();
      await page.say({ type: "subscribe", subKey: "a", queryName: "tagged", input: null });
      const internals = engine as unknown as {
        branch(name: string): Promise<{ queue: Promise<void> }>;
        enqueue(state: object, job: () => Promise<unknown>): Promise<void>;
        enqueueResync(state: object): Promise<void>;
        handleReactiveNotification(state: object, event: object): Promise<void>;
      };
      const state = await internals.branch("main");
      const commit = () =>
        internals.handleReactiveNotification(state, { commit: 8, invalidated: [...main.readSets] });
      main.stale = overtaken;
      if (when === "waits in the queue") {
        void internals.enqueue(state, () => gate.promise);
        await commit();
      } else if (when === "is about to start") {
        hold = gate.promise;
        void internals.enqueue(state, commit);
        while (main.pins.at(-1) !== 8) await Bun.sleep(1);
      } else {
        void internals.enqueue(state, () => gate.promise);
        void internals.enqueue(state, commit);
      }
      main.commit = 3;
      main.pins = [];
      const reload = internals.enqueueResync(state);
      gate.resolve();
      await reload;
      await state.queue;
      expect(main.stale).toBe(0);
      expect(main.pins).toEqual([...pins]);
      expect(page.batches().at(-1)).toMatchObject({ commitId: 3, rewound: true });
    });
  }

  it("closes cleanly in the middle of a branch switch", async () => {
    const { main, side, engine, open } = setup();
    const page = open();
    await Promise.all(keys(10).map((k) => page.sub(k, { k, ms: 20 })));
    const switched = page.say({ type: "set_branch", branch: "side" });
    while (side.peak === 0) await Bun.sleep(1);
    await Promise.all([page.sess.close(), switched]);
    await Bun.sleep(20);
    expect(engine.metrics.activeSharedSubscriptions).toBe(0);
    expect(main.readSets.size + side.readSets.size).toBe(0);
  });

  it("a late unregister does not remove a newer subscription to the same query", async () => {
    const { main, open } = setup();
    const page = open();
    await page.sub("a", { q: 1 });
    main.unregisterDelayMs = 60;
    const gone = page.say({ type: "unsubscribe", subKey: "a" });
    await page.sub("b", { q: 1 });
    await gone;
    expect(main.readSets.size).toBe(1);
  });

  it("reports a failed reload once and keeps the session usable", async () => {
    const { side, open } = setup();
    const page = open();
    await Promise.all(keys(6).map((k) => page.sub(k)));
    side.fail = true;
    await page.say({ type: "set_branch", branch: "side" });
    expect(page.sent.filter((m) => m.type === "error")).toEqual([
      { type: "error", message: "database is gone" },
    ]);
    side.fail = false;
    await page.say({ type: "set_time_travel", commitId: null });
    expect(page.batches().at(-1)!.patches.map((p) => p.subKey).sort()).toEqual(keys(6));
  });

  it("answers JSON that is not a message object with an error", async () => {
    const { open } = setup();
    const page = open();
    for (const raw of ["null", "5", "nope"]) await page.sess.handleRawMessage(raw);
    await page.sub("a");
    expect(page.sent.map((m) => m.type)).toEqual(["error", "error", "error", "batch"]);
  });
});
