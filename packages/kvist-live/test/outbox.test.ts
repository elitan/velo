import { describe, expect, it } from "bun:test";
import { KvistLiveClient, type WebSocketConstructorLike } from "../../kvist-react/src/store";
import { mergeBatches, Outbox } from "../src/outbox";
import type { LiveCommitBatchMessage, ServerToClientMessage } from "../src/types";

/** `batch(9, { a: 1 })`: at commit 9 the result of query "a" is 1. */
const batch = (
  commitId: number,
  results: Record<string, unknown>,
  more: Partial<LiveCommitBatchMessage> = {},
): LiveCommitBatchMessage => ({
  type: "batch",
  branch: "main",
  commitId,
  timestampMs: 0,
  pinnedCommit: null,
  patches: Object.entries(results).map(([name, data]) => ({
    subKey: `${name}:null`,
    queryName: name,
    status: "ok",
    data,
  })),
  ...more,
});
const error = (message: string): ServerToClientMessage => ({ type: "error", message });

function setup() {
  const socket = {
    result: undefined as number | undefined,
    buffered: 0,
    got: [] as ServerToClientMessage[],
    send(data: string) {
      if (this.result !== 0) this.got.push(JSON.parse(data));
      return this.result;
    },
    getBufferedAmount() {
      return this.buffered;
    },
  };
  return { socket, outbox: new Outbox(socket) };
}

/** What a page with the queries a, b and c shows. */
function openPage() {
  const sockets: FakeSocket[] = [];
  class FakeSocket {
    readyState = 1;
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: string }) => void) | null = null;
    constructor() {
      sockets.push(this);
    }
    send() {}
    close() {}
  }
  const client = new KvistLiveClient({
    url: "ws://test",
    WebSocketImpl: FakeSocket as unknown as WebSocketConstructorLike,
  });
  sockets[0]!.onopen!();
  const names = ["a", "b", "c"];
  for (const name of names) client.subscribeQuery(name, null, () => {});
  return {
    /** An optimistic edit that the server saved in `commitId`. */
    edit: (name: string, change: (old: unknown) => unknown, commitId: number) =>
      client
        .beginOptimistic((store) => store.update(name, null, change))
        .resolveAtCommit(commitId),
    receive: (msg: ServerToClientMessage) => sockets[0]!.onmessage!({ data: JSON.stringify(msg) }),
    shows: () => ({
      queries: names.map((name) => {
        const { status, data, commitId, isOptimistic } = client.getQuerySnapshot(name, null);
        return { name, status, data, commitId, isOptimistic };
      }),
      branch: client.getDevState().branch,
      pinnedCommit: client.getDevState().pinnedCommit,
      headCommit: client.getDevState().headCommit,
    }),
  };
}

describe("Outbox", () => {
  it("sends everything at once and in order while the socket takes it", () => {
    const { socket, outbox } = setup();
    const msgs = [batch(1, { a: 1 }), error("x"), batch(2, { a: 2 }), batch(1, { b: 1 })];
    // Nothing reported, waiting in the buffer (even a lot), sent.
    for (const result of [undefined, -1, 100]) {
      Object.assign(socket, { result, buffered: 10_000_000, got: [] });
      for (const m of msgs) outbox.send(m);
      expect(socket.got).toEqual(msgs);
    }
  });

  it("sends once on a socket that returns 0 for a message it took", async () => {
    const msgs = [batch(1, { a: 1 }), error("x"), batch(2, { a: 2 }), error("y")];
    for (const buffered of [
      undefined, // crossws on Node: no way to ask
      () => 0, // nothing queued, or a closed Bun socket
      (got: number) => 1000 + got, // uWebSockets.js: queued
    ]) {
      const got: ServerToClientMessage[] = [];
      const send = (data: string) => (got.push(JSON.parse(data)), 0);
      const outbox = new Outbox({
        send,
        getBufferedAmount: buffered && (() => buffered(got.length)),
      });
      for (const m of msgs) outbox.send(m);
      expect(got).toEqual(msgs);
      await Bun.sleep(120);
      expect(got).toEqual(msgs);
    }
  });

  it("forgets the results of queries that the page stopped watching", async () => {
    const { socket, outbox } = setup();
    Object.assign(socket, { result: 0, buffered: 1 });
    outbox.send(batch(1, { a: 1 }));
    for (let i = 2; i < 200; i++) {
      outbox.send(batch(i, { [`search${i}`]: "result" }));
      outbox.send(error("unknown"));
      outbox.forget(`search${i}:null`);
    }
    Object.assign(socket, { result: 1, buffered: 0 });
    await Bun.sleep(120);
    const batches = socket.got.filter((m) => m.type === "batch");
    const kept = { ...batch(1, { a: 1 }).patches[0]!, commitId: 1 };
    expect(batches).toEqual([batch(199, {}, { patches: [kept] })]);
  });

  it("loses only the result that cannot be JSON", async () => {
    const { socket, outbox } = setup();
    outbox.send(batch(1, { a: 1n }));
    Object.assign(socket, { result: 0, buffered: 1 });
    outbox.send(batch(2, { b: 2 }));
    outbox.send(batch(3, { a: 3n }));
    outbox.send(batch(4, { c: 4 }));
    Object.assign(socket, { result: 1, buffered: 0 });
    await Bun.sleep(120);
    const page = openPage();
    for (const m of socket.got) page.receive(m);
    expect(page.shows().queries.map((q) => q.data)).toEqual([undefined, 2, 4]);
  });

  it("keeps errors and batches after a dropped message until the buffer is empty", async () => {
    const { socket, outbox } = setup();
    Object.assign(socket, { result: 0, buffered: 20_000_000 });
    outbox.send(error("first"));
    socket.result = -1; // there is room again, but nothing may overtake what waits
    outbox.send(batch(9, { a: 9 }));
    outbox.send(batch(10, { b: 10 }));
    outbox.send(error("second"));
    outbox.send(batch(11, {}));
    await Bun.sleep(120);
    expect(socket.got).toEqual([]);
    socket.buffered = 0;
    await Bun.sleep(120);
    expect(socket.got.map((m) => (m.type === "batch" ? m.commitId : m.type))).toEqual([
      "error",
      11,
      "error",
    ]);
    outbox.send(batch(12, { a: 12 }));
    expect(socket.got).toHaveLength(4);
  });

  it("does not collect errors without end, and never loses a batch", async () => {
    const { socket, outbox } = setup();
    Object.assign(socket, { result: 0, buffered: 1 });
    for (let i = 0; i < 5000; i++) outbox.send(error(`${i}`));
    outbox.send(batch(9, { a: 9 }));
    Object.assign(socket, { result: 1, buffered: 0 });
    await Bun.sleep(120);
    expect(socket.got).toHaveLength(101);
    expect(socket.got.at(-1)).toEqual(batch(9, { a: 9 }));
  });

  it("stops when it is closed", async () => {
    const { socket, outbox } = setup();
    Object.assign(socket, { result: 0, buffered: 1 });
    outbox.send(batch(9, { a: 9 }));
    outbox.close();
    Object.assign(socket, { result: 1, buffered: 0 });
    outbox.send(batch(10, { a: 10 }));
    await Bun.sleep(80);
    expect(socket.got).toEqual([]);
  });
});

describe("mergeBatches", () => {
  it("never replaces a result with an older one or makes one look newer than it is", () => {
    const merged = mergeBatches(
      mergeBatches(batch(9, { a: 9 }), batch(8, { a: 8 })),
      batch(12, { c: 12 }),
    );
    const page = openPage();
    page.receive(merged);
    expect(page.shows().queries.map((q) => [q.data, q.commitId])).toEqual([
      [9, 9],
      [undefined, null],
      [12, 12],
    ]);
    // The update of commit 10 comes after the first result of "c" at commit 12.
    page.receive(batch(10, { a: 10 }));
    expect(page.shows().queries[0]!.data).toBe(10);
  });

  it("does not take back an edit that a later batch confirms", () => {
    const page = openPage();
    page.receive(batch(7, { a: ["old"], b: 7 }));
    page.edit("a", (d) => [...(d as string[]), "mine"], 8);
    page.receive(mergeBatches(batch(8, { a: ["old", "mine"] }), batch(9, { b: 9 })));
    expect(page.shows().queries[0]).toMatchObject({ data: ["old", "mine"], isOptimistic: false });
  });

  it("leaves the page in the same state as all messages one by one", async () => {
    const checks: Array<() => void> = [];
    let seed = 1;
    const random = (n: number) => {
      seed = (seed * 48271) % 2147483647;
      return seed % n;
    };
    let sent = 0;
    let received = 0;
    for (let round = 0; round < 3000; round++) {
      const all = openPage();
      const some = openPage();
      const both = (msg: ServerToClientMessage) => {
        all.receive(msg);
        some.receive(msg);
      };
      let head = 50;
      let place = { branch: "main", pinnedCommit: null as number | null };
      both(batch(head, { a: "a0", b: "b0", c: "c0" }));
      for (const query of ["a", "b"]) {
        const commit = head + 1 + random(4);
        for (const p of [all, some]) p.edit(query, (d) => `${String(d)}+edit`, commit);
      }
      const { socket, outbox } = setup();
      Object.assign(socket, { result: 0, buffered: 1 });
      for (let i = 0; i < 1 + random(6); i++) {
        const value = (q: string) => `${q}${round}.${i}`;
        const everything = { a: value("a"), b: value("b"), c: value("c") };
        let next: LiveCommitBatchMessage;
        const kind = random(8);
        if (kind === 0) {
          // Branch switch or time travel: always every query of the page.
          head = 40 + random(20);
          place =
            random(2) === 0
              ? { branch: "side", pinnedCommit: null }
              : { branch: place.branch, pinnedCommit: head };
          next = batch(head, everything, place);
        } else if (kind === 1 && place.pinnedCommit === null) {
          // The branch was reset to an older commit.
          head -= random(20);
          next = batch(head, everything, { ...place, rewound: true });
        } else {
          head += random(3);
          // A first result can be from a slightly older commit than the last batch.
          const at = place.pinnedCommit ?? head - (random(3) === 0 ? random(3) : 0);
          const names = ["a", "b", "c"].filter(() => random(2) === 0);
          next = batch(at, Object.fromEntries(names.map((q) => [q, value(q)])), place);
        }
        const msgs = random(5) === 0 ? [next, error("x")] : [next];
        for (const msg of msgs) {
          all.receive(msg);
          outbox.send(msg);
          sent += 1;
        }
      }
      Object.assign(socket, { result: 1, buffered: 0 });
      checks.push(() => {
        received += socket.got.length;
        for (const msg of socket.got) some.receive(msg);
        expect(some.shows()).toEqual(all.shows());
      });
    }
    await Bun.sleep(200);
    for (const check of checks) check();
    expect(received).toBeLessThan(sent * 0.7);
  });
});
