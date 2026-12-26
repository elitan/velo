import { describe, expect, it } from "bun:test";
import net from "node:net";
import {
  createKvistLive,
  KvistLiveSession,
  type KvistLiveEngine,
  type LiveCommitBatchMessage,
  type ServerToClientMessage,
  type TransactionRunner,
} from "../src/index";
import { KvistLiveClient } from "../../kvist-react/src/store";

const runner: TransactionRunner<null> = {
  execRaw: async (sql) => (sql.includes("kvist_current_commit") ? [{ cid: 5 }] : []),
  runInTransaction: (fn) => fn({ trx: null, execRaw: runner.execRaw }),
};

/** A live query whose result is `padding` bytes and gets a new version on every `bump()`. */
function setup(padding = 0) {
  const engine = createKvistLive<null, null>({
    runner,
    connectionString: "postgresql://127.0.0.1:1/none",
  });
  const state = { version: 0 };
  const text = "x".repeat(padding);
  engine.defineQuery("doc", async ({ dependsOn }) => {
    dependsOn("doc");
    return { version: state.version, text };
  });
  const bump = async () => {
    state.version += 1;
    await engine.invalidateTag("doc");
  };
  return { engine, state, bump };
}

describe("a browser that reads slower than the server sends", () => {
  it("gets the newest data after it stopped reading for a while", async () => {
    const { engine, state, bump } = setup(1024 * 1024);
    const page = await openPage(engine);
    page.client.subscribeQuery("doc", null, () => {});
    const shown = () =>
      page.client.getQuerySnapshot<{ version: number }>("doc", null).data?.version;
    await until(() => shown() === 0);

    // Far more than the 16 MB that Bun keeps for one browser.
    page.pause();
    for (let i = 0; i < 60; i++) await bump();
    page.resume();
    await until(() => shown() === state.version);
    expect(page.connections()).toBe(1);
    page.close();
  }, 20_000);

  // 20 queries of 1.5 MB are more than Bun keeps, so sending them all at once loses some.
  for (const [name, updateEveryMs] of [
    ["", 0],
    [" while updates come faster than it can take them", 40],
  ] as const) {
    it(`loads a page that is larger than the socket's limit over a slow link${name}`, async () => {
      const { engine, bump } = setup(1_500_000);
      const page = await openPage(engine, 20_000_000);
      const inputs = Array.from({ length: 20 }, (_, i) => i);
      for (const i of inputs) page.client.subscribeQuery("doc", i, () => {});
      let loading = true;
      // Each commit changes all 20 queries.
      const commits = (async () => {
        while (updateEveryMs && loading) {
          await bump();
          await Bun.sleep(updateEveryMs);
        }
      })();
      const missing = () =>
        inputs.filter((i) => page.client.getQuerySnapshot("doc", i).status !== "ok");
      await until(() => missing().length === 0);
      loading = false;
      await commits;
      expect(page.connections()).toBe(1);
      if (!updateEveryMs) {
        expect(engine.metrics.executions).toBe(20);
        expect(page.received()).toBeLessThan(31_000_000);
      }
      page.close();
    }, 20_000);
  }

  it("can still unsubscribe and travel in time while it takes nothing", async () => {
    const { engine, bump } = setup();
    let stalled = true;
    const got: ServerToClientMessage[] = [];
    const send = (data: string) => (stalled ? 0 : got.push(JSON.parse(data)));
    const socket = { send, getBufferedAmount: () => (stalled ? 1 : 0) };
    const sess = new KvistLiveSession(engine, socket, { auth: null, allowDevTools: true });
    const say = (msg: object) => sess.handleRawMessage(JSON.stringify(msg));
    const keys = Array.from({ length: 12 }, (_, i) => `k${i}`);
    const loads = keys.map((subKey, input) =>
      say({ type: "subscribe", subKey, queryName: "doc", input }),
    );
    await Promise.all([...loads, say({ type: "unsubscribe", subKey: "k0" })]);
    expect(engine.metrics.activeSharedSubscriptions).toBe(11);
    await bump();
    await say({ type: "set_time_travel", commitId: 3 });
    expect(got).toEqual([]);

    stalled = false;
    await until(() => got.length >= 3);
    await sess.close();
    expect(engine.metrics.activeSharedSubscriptions).toBe(0);
    // One batch for before the time travel, one for after it, then the DevTools state.
    expect(got.map((m) => (m.type === "batch" ? m.pinnedCommit : m.type))).toEqual([
      null,
      3,
      "dev_state",
    ]);
    // The query that the page unsubscribed from is in none of them.
    for (const msg of got.slice(0, 2) as LiveCommitBatchMessage[]) {
      expect(msg.patches.map((p) => p.subKey).sort()).toEqual(keys.slice(1).sort());
    }
  });

  it("gets errors and the DevTools state behind a result larger than the socket's limit", async () => {
    const { engine } = setup(20_000_000);
    const page = await openPage(engine, 20_000_000);
    const forks: string[] = [];
    await until(() => page.client.getDevState().connectionState === "open");
    page.client.subscribeQuery("doc", null, () => {});
    page.client.subscribeQuery("unknown", null, () => {});
    page.client.refreshDevState();
    page.client.forkBranch("copy", 5).catch((err: Error) => forks.push(err.message));
    await until(() => page.client.getQuerySnapshot("doc", null).status === "ok");
    await until(() => page.client.getDevState().branches.length === 1 && forks.length === 1);
    await Bun.sleep(500);
    expect(page.connections()).toBe(1);
    expect(page.received()).toBeLessThan(21_000_000);
    page.close();
  }, 20_000);
});

/** Shared queries that load in parallel, and what the server did for them. */
function setupShared(padding = 0) {
  const work = { commit: 5, version: 0, running: 0, peak: 0, encoded: 0 };
  const execRaw = async (sql: string) => {
    if (sql.includes("kvist_current_commit")) return [{ cid: work.commit }];
    return [{ summary: JSON.stringify({ commitId: work.commit }) }];
  };
  const engine = createKvistLive<null, null>({
    runner: {
      maxConnections: 10,
      execRaw,
      runInTransaction: async (fn) => {
        work.peak = Math.max(work.peak, ++work.running);
        try {
          return await fn({ trx: null, execRaw });
        } finally {
          work.running -= 1;
        }
      },
    },
    connectionString: "postgresql://127.0.0.1:1/none",
  });
  const text = "x".repeat(padding);
  engine.defineQuery<number>(
    "doc",
    async ({ input, dependsOn }) => {
      dependsOn("doc");
      await Bun.sleep(1);
      const { version } = work;
      return { input, version, text: { toJSON: () => ((work.encoded += 1), text) } };
    },
    { shared: true },
  );
  const bump = async () => {
    work.version += 1;
    work.commit += 1;
    await engine.invalidateTag("doc");
  };
  return { engine, work, bump };
}

describe("a slow browser that shares its queries with others", () => {
  const inputs = Array.from({ length: 12 }, (_, i) => i);

  it("gets its own missing results, and the others get nothing twice", async () => {
    const { engine, work, bump } = setupShared();
    const open = async (name: string, stalled = false) => {
      const got: LiveCommitBatchMessage[] = [];
      const socket = {
        stalled,
        send: (data: string) => (socket.stalled ? 0 : got.push(JSON.parse(data))),
        getBufferedAmount: () => (socket.stalled ? 1 : 0),
      };
      const sess = new KvistLiveSession(engine, socket, { auth: null });
      const load = Promise.all(
        inputs.map((input) =>
          sess.handleRawMessage(
            JSON.stringify({ type: "subscribe", subKey: `${name}-${input}`, queryName: "doc", input }),
          ),
        ),
      );
      return { got, socket, sess, load };
    };
    const all = await Promise.all([open("slow", true), open("fast"), open("other")]);
    const [slow, ...others] = all;
    await Promise.all(all.map((c) => c.load));
    expect(work.peak).toBeGreaterThan(1);
    await bump();
    await bump();
    // Each result was turned into JSON once, also for the browser that did not get it.
    expect(work.encoded).toBe(3 * inputs.length);
    expect(slow.got).toEqual([]);
    for (const { got } of others) expect(got).toHaveLength(inputs.length + 2);

    slow.socket.stalled = false;
    await until(() => slow.got.length > 0);
    await Bun.sleep(80);
    expect(slow.got).toHaveLength(1);
    for (const { got } of others) expect(got).toHaveLength(inputs.length + 2);
    await bump();

    for (const [i, name] of ["slow", "fast", "other"].entries()) {
      const { got, sess } = all[i]!;
      const expected = (version: number) =>
        inputs.map((input) => ({ subKey: `${name}-${input}`, data: { input, version, text: "" } }));
      const results = (msg: LiveCommitBatchMessage) =>
        msg.patches
          .map(({ subKey, data }) => ({ subKey, data: data as { input: number } }))
          .sort((a, b) => a.data.input - b.data.input);
      expect(got.slice(-2).map(results)).toMatchObject([expected(2), expected(3)]);
      expect(got.slice(-2).map((m) => m.commitId)).toEqual([7, 8]);
      await sess.close();
    }
    expect(engine.metrics.activeSharedSubscriptions).toBe(0);
  });

  it("loads a page larger than the socket's limit while another one is fast", async () => {
    const { engine, work } = setupShared(1_500_000);
    const [slow, fast] = await Promise.all([openPage(engine, 20_000_000), openPage(engine)]);
    const many = Array.from({ length: 20 }, (_, i) => i);
    for (const page of [slow, fast]) {
      for (const i of many) page.client.subscribeQuery("doc", i, () => {});
    }
    const loaded = (page: typeof slow) =>
      many.every((i) => page.client.getQuerySnapshot<{ input: number }>("doc", i).data?.input === i);
    await until(() => loaded(fast));
    expect(loaded(slow)).toBe(false);
    await until(() => loaded(slow));
    expect(work.peak).toBeGreaterThan(1);
    expect(engine.metrics.executions).toBe(20);
    for (const page of [slow, fast]) {
      expect(page.connections()).toBe(1);
      expect(page.received()).toBeLessThan(31_000_000);
      page.close();
    }
  }, 20_000);
});

const until = async (done: () => boolean) => {
  for (let i = 0; i < 1000 && !done(); i++) await Bun.sleep(10);
  expect(done()).toBe(true);
};

/** A real Bun server and client with a network between them that can stall or be slow. */
async function openPage(engine: KvistLiveEngine<null, null>, bytesPerSecond = Infinity) {
  const sessions = new WeakMap<object, KvistLiveSession<null, null>>();
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch: (req, srv) => (srv.upgrade(req) ? undefined : new Response("no", { status: 400 })),
    websocket: {
      open: (ws) => void sessions.set(ws, new KvistLiveSession(engine, ws, { auth: null, allowDevTools: true })),
      message: (ws, msg) => void sessions.get(ws)?.handleRawMessage(msg as string),
      close: (ws) => void sessions.get(ws)?.close(),
    },
  });
  const links: net.Socket[] = [];
  let received = 0;
  const network = net.createServer((browser) => {
    const link = net.connect(server.port!, "127.0.0.1");
    links.push(link);
    let open = true;
    let freeAt = 0;
    browser.on("data", (d) => link.write(d));
    link.on("data", (d) => {
      browser.write(d);
      received += d.length;
      freeAt = Math.max(freeAt, performance.now()) + (d.length / bytesPerSecond) * 1000;
      const waitMs = freeAt - performance.now();
      if (waitMs < 2) return;
      link.pause();
      setTimeout(() => open && link.resume(), waitMs);
    });
    browser.on("close", () => link.destroy());
    link.on("close", () => {
      open = false;
      browser.end();
    });
    for (const s of [browser, link]) s.on("error", () => {});
  });
  await new Promise<void>((r) => network.listen(0, "127.0.0.1", () => r()));
  const client = new KvistLiveClient({
    url: `ws://127.0.0.1:${(network.address() as net.AddressInfo).port}`,
  });
  return {
    client,
    pause: () => links.at(-1)!.pause(),
    resume: () => links.at(-1)!.resume(),
    connections: () => links.length,
    received: () => received,
    close: () => {
      client.close();
      network.close();
      server.stop(true);
    },
  };
}
