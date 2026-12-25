import { describe, expect, it } from "bun:test";
import { KvistLiveClient, makeSubKey, type WebSocketConstructorLike } from "../src/store";

class MockWebSocket {
  static instances: MockWebSocket[] = [];
  readyState = 0;
  sent: Array<Record<string, unknown>> = [];
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: unknown) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;

  constructor(public readonly url: string) {
    MockWebSocket.instances.push(this);
  }

  openNow(): void {
    this.readyState = 1;
    this.onopen?.({});
  }

  receive(msg: unknown): void {
    this.onmessage?.({ data: JSON.stringify(msg) });
  }

  send(data: string): void {
    this.sent.push(JSON.parse(data));
  }

  close(): void {
    this.readyState = 3;
    this.onclose?.({});
  }
}

describe("@kvist/react store unit tests", () => {
  it("makeSubKey produces canonical keys regardless of object property order", () => {
    expect(makeSubKey("orders.list", { b: 2, a: 1 })).toBe(makeSubKey("orders.list", { a: 1, b: 2 }));
    expect(makeSubKey("orders.list", undefined)).toBe(makeSubKey("orders.list", null));
    expect(makeSubKey("orders.list", { at: new Date("2026-01-01T00:00:00.000Z"), n: 9n })).toBe(
      'orders.list:{"at":"2026-01-01T00:00:00.000Z","n":"9"}',
    );
  });

  it("applies atomic batches, enforces monotonic commit guard, and honors rewound batches", () => {
    MockWebSocket.instances.length = 0;
    const client = new KvistLiveClient({
      url: "ws://mock",
      WebSocketImpl: MockWebSocket as unknown as WebSocketConstructorLike,
    });
    const ws = MockWebSocket.instances.at(-1)!;
    ws.openNow();

    let notifications = 0;
    const unsub1 = client.subscribeQuery("q.a", { id: 1 }, () => {
      notifications += 1;
    });
    const unsub2 = client.subscribeQuery("q.b", { id: 1 }, () => {
      notifications += 1;
    });

    // Deduplicates identical subscriptions by refCount
    const unsub1Dup = client.subscribeQuery("q.a", { id: 1 }, () => {});
    expect(ws.sent.filter((m) => m.type === "subscribe")).toHaveLength(2);

    ws.receive({
      type: "batch",
      branch: "main",
      commitId: 10,
      timestampMs: 1000,
      pinnedCommit: null,
      patches: [
        { subKey: makeSubKey("q.a", { id: 1 }), queryName: "q.a", status: "ok", data: "v10" },
        { subKey: makeSubKey("q.b", { id: 1 }), queryName: "q.b", status: "ok", data: 100 },
      ],
    });

    expect(notifications).toBe(2);
    expect(client.getQuerySnapshot("q.a", { id: 1 }).data).toBe("v10");
    expect(client.getQuerySnapshot("q.b", { id: 1 }).data).toBe(100);

    // Older live commit without rewound=true must be ignored
    ws.receive({
      type: "batch",
      branch: "main",
      commitId: 9,
      timestampMs: 900,
      pinnedCommit: null,
      patches: [{ subKey: makeSubKey("q.a", { id: 1 }), queryName: "q.a", status: "ok", data: "stale" }],
    });
    expect(client.getQuerySnapshot("q.a", { id: 1 }).data).toBe("v10");

    // Rewound batch (after branch reset) must be accepted even when commitId decreases
    ws.receive({
      type: "batch",
      branch: "main",
      commitId: 5,
      timestampMs: 1100,
      pinnedCommit: null,
      rewound: true,
      patches: [{ subKey: makeSubKey("q.a", { id: 1 }), queryName: "q.a", status: "ok", data: "rewound" }],
    });
    expect(client.getQuerySnapshot("q.a", { id: 1 }).data).toBe("rewound");
    expect(client.getQuerySnapshot("q.a", { id: 1 }).commitId).toBe(5);

    // Unsubscribing duplicate keeps subscription alive; last unsub sends unsubscribe
    unsub1Dup();
    expect(ws.sent.filter((m) => m.type === "unsubscribe")).toHaveLength(0);
    unsub1();
    expect(ws.sent.filter((m) => m.type === "unsubscribe")).toHaveLength(1);
    unsub2();
    client.close();
  });

  it("layers optimistic overlays and expires them at resolvedCommitId or on rollback", () => {
    MockWebSocket.instances.length = 0;
    const client = new KvistLiveClient({
      url: "ws://mock",
      WebSocketImpl: MockWebSocket as unknown as WebSocketConstructorLike,
    });
    const ws = MockWebSocket.instances.at(-1)!;
    ws.openNow();

    const unsub = client.subscribeQuery("counter", null, () => {});
    const subKey = makeSubKey("counter", null);
    ws.receive({
      type: "batch",
      branch: "main",
      commitId: 1,
      timestampMs: 1000,
      pinnedCommit: null,
      patches: [{ subKey, queryName: "counter", status: "ok", data: 10 }],
    });

    const opt1 = client.beginOptimistic((s) => s.update<number>("counter", null, (n) => n + 5));
    const opt2 = client.beginOptimistic((s) => s.update<number>("counter", null, (n) => n + 1));
    expect(client.getQuerySnapshot<number>("counter", null).data).toBe(16);
    expect(client.getQuerySnapshot<number>("counter", null).isOptimistic).toBe(true);

    // Rolling back opt2 leaves opt1 active
    opt2.rollback();
    expect(client.getQuerySnapshot<number>("counter", null).data).toBe(15);

    // Resolve opt1 at commit 3; commit 2 keeps it active, commit 3 clears it
    opt1.resolveAtCommit(3);
    ws.receive({
      type: "batch",
      branch: "main",
      commitId: 2,
      timestampMs: 1001,
      pinnedCommit: null,
      patches: [{ subKey, queryName: "counter", status: "ok", data: 10 }],
    });
    expect(client.getQuerySnapshot<number>("counter", null).isOptimistic).toBe(true);
    expect(client.getQuerySnapshot<number>("counter", null).data).toBe(15);

    ws.receive({
      type: "batch",
      branch: "main",
      commitId: 3,
      timestampMs: 1002,
      pinnedCommit: null,
      patches: [{ subKey, queryName: "counter", status: "ok", data: 15 }],
    });
    expect(client.getQuerySnapshot<number>("counter", null).isOptimistic).toBe(false);
    expect(client.getQuerySnapshot<number>("counter", null).data).toBe(15);

    unsub();
    client.close();
  });

  it("rejects pending forkBranch requests on error message or close", async () => {
    MockWebSocket.instances.length = 0;
    const client = new KvistLiveClient({
      url: "ws://mock",
      WebSocketImpl: MockWebSocket as unknown as WebSocketConstructorLike,
    });
    const ws = MockWebSocket.instances.at(-1)!;
    ws.openNow();

    const p1 = client.forkBranch("bad", 999);
    const req1 = ws.sent.at(-1)!;
    ws.receive({ type: "error", requestId: req1.requestId, message: "commit not found" });
    await expect(p1).rejects.toThrow("commit not found");

    const p2 = client.forkBranch("closed_case", 1);
    client.close();
    await expect(p2).rejects.toThrow("KvistLiveClient closed");
  });
});
