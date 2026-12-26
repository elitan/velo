import { describe, expect, it } from "bun:test";
import {
  createKvistLive,
  KvistLiveSession,
  type LiveCommitBatchMessage,
  type LiveQueryPatch,
  type TransactionRunner,
} from "../src/index";
import { encodeMessage, sharePatch } from "../src/frames";

const batch = (patches: LiveQueryPatch[], rewound?: boolean): LiveCommitBatchMessage => ({
  type: "batch",
  branch: "main",
  commitId: 12,
  timestampMs: 1_700_000_000_000,
  pinnedCommit: null,
  rewound,
  patches,
});

describe("encodeMessage", () => {
  const results: Array<Omit<LiveQueryPatch, "subKey">> = [
    { queryName: "q", status: "ok", data: [{ id: 1, name: 'quote " \u2028 å 🚲', at: new Date(0) }] },
    { queryName: "q", status: "ok", data: null, error: undefined, fullTableScans: ["orders"] },
    { queryName: "q", status: "ok", data: undefined, error: undefined, fullTableScans: undefined },
    { queryName: "q", status: "ok", data: 0 },
    { queryName: "q", status: "ok", data: "}" },
    { queryName: "q", status: "ok", data: { toJSON: () => ["custom"], subKey: "inner" } },
    { queryName: "q", status: "error", data: undefined, error: { message: "no", code: "FORBIDDEN" } },
  ];

  it("writes exactly the bytes of JSON.stringify, shared or not", () => {
    for (const result of results) {
      const evaluation = {};
      for (const subKey of ["a", 'q:{"x":"\\""}', "", "\n", "\ud800", undefined, null, 7]) {
        const shared = { subKey, ...result } as LiveQueryPatch;
        sharePatch(shared, evaluation);
        for (const msg of [batch([shared]), batch([shared, { subKey: "b", ...result }, shared], true)]) {
          expect(encodeMessage(msg)).toBe(JSON.stringify(msg));
        }
      }
    }
    const empty = batch([]);
    expect(encodeMessage(empty)).toBe(JSON.stringify(empty));
    const error = { type: "error", requestId: "r", message: "m" } as const;
    expect(encodeMessage(error)).toBe(JSON.stringify(error));
  });
});

describe("shared results over sessions", () => {
  const runner: TransactionRunner<null> = {
    execRaw: async (sql) => (sql.includes("kvist_current_commit") ? [{ cid: 5 }] : []),
    runInTransaction: (fn) => fn({ trx: null, execRaw: runner.execRaw }),
  };
  const open = (engine: ReturnType<typeof createKvistLive<null, string>>, auth: string) => {
    const sent: string[] = [];
    const sess = new KvistLiveSession(engine, { send: (d) => void sent.push(d) }, { auth });
    const sub = (queryName: string, ...key: unknown[]) => {
      const subKey = key.length > 0 ? key[0] : "k";
      return sess.handleRawMessage(
        JSON.stringify({ type: "subscribe", subKey, queryName, input: null }),
      );
    };
    return { sent, sub, last: () => JSON.parse(sent.at(-1)!).patches[0] };
  };
  const newEngine = () =>
    createKvistLive<null, string>({ runner, connectionString: "postgresql://127.0.0.1:1/none" });

  it("encodes a result once per evaluation, however many clients watch it", async () => {
    const engine = newEngine();
    let encoded = 0;
    let version = 0;
    engine.defineQuery(
      "rows",
      async ({ dependsOn }) => {
        dependsOn("rows");
        const row = { version: ++version };
        return { ...row, inner: { toJSON: () => ((encoded += 1), "x") } };
      },
      { shared: true },
    );
    const clients = Array.from({ length: 50 }, () => open(engine, "u"));
    await Promise.all(clients.map((c, i) => c.sub("rows", `key-${i}`)));
    expect(encoded).toBe(1);
    await engine.invalidateTag("rows");
    expect(encoded).toBe(2);
    clients.forEach((c, i) => {
      expect(c.sent).toHaveLength(2);
      expect(c.last()).toEqual({ subKey: `key-${i}`, queryName: "rows", status: "ok", data: { version: 2, inner: "x" } });
    });
  });

  it("answers a client that sent no subKey like before", async () => {
    const engine = newEngine();
    engine.defineQuery("rows", async () => [1], { shared: true });
    const clients = [open(engine, "u"), open(engine, "u")];
    await clients[0]!.sub("rows");
    await clients[1]!.sub("rows", undefined);
    await clients[1]!.sub("rows", null);
    expect(clients[1]!.sent.map((d) => JSON.parse(d).patches)).toEqual([
      [{ queryName: "rows", status: "ok", data: [1] }],
      [{ subKey: null, queryName: "rows", status: "ok", data: [1] }],
    ]);
  });

  it("never sends one user's payload to another, even if a query reuses its result object", async () => {
    const engine = newEngine();
    const reused = { who: "", secret: "" };
    engine.defineQuery(
      "me",
      async ({ auth, dependsOn }) => {
        dependsOn("me");
        reused.who = auth;
        reused.secret = `secret of ${auth}`;
        return reused;
      },
      { authKey: (auth) => auth },
    );
    engine.defineQuery("alone", async ({ auth }) => ({ who: auth }));

    const alice = [open(engine, "alice"), open(engine, "alice"), open(engine, "alice")];
    const bob = [open(engine, "bob"), open(engine, "bob")];
    await alice[0]!.sub("me");
    await alice[1]!.sub("me");
    for (const b of bob) await b.sub("me");
    // Alice's result is cached. Bob's run has since changed the object it points to.
    await alice[2]!.sub("me");
    for (const a of alice) expect(a.last().data).toEqual({ who: "alice", secret: "secret of alice" });
    for (const b of bob) expect(b.last().data).toEqual({ who: "bob", secret: "secret of bob" });

    // Without an auth key every client has its own evaluation.
    await Promise.all([...alice, ...bob].map((c) => c.sub("alone")));
    for (const a of alice) expect(a.last().data).toEqual({ who: "alice" });
    for (const b of bob) expect(b.last().data).toEqual({ who: "bob" });
  });
});
