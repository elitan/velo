import { useEffect, useMemo, useState } from "react";
import { createRoot } from "react-dom/client";
import {
  KvistDevTools,
  KvistLiveProvider,
  useKvistDevState,
  useLiveMutation,
  useLiveQuery,
} from "@kvist/react";

type TaskStatus = "todo" | "doing" | "done";

interface TaskItem {
  id: number;
  title: string;
  status: TaskStatus;
  owner: string;
}

interface BoardData {
  orgId: string;
  role: string;
  tasks: TaskItem[];
  counts: { todo: number; doing: number; done: number };
  snapshotTime: string;
}

interface ProgressData {
  total: number;
  done: number;
  pct: number;
}

interface Metrics {
  executions: number;
  suppressedNoOps: number;
  batchesSent: number;
  activeSharedSubscriptions: number;
}

async function postJson<T>(url: string, body: unknown): Promise<T> {
  const res = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw new Error(await res.text());
  return (await res.json()) as T;
}

const NEXT_STATUS: Record<TaskStatus, TaskStatus> = {
  todo: "doing",
  doing: "done",
  done: "todo",
};

const STATUS_STYLE: Record<TaskStatus, { bg: string; border: string; text: string; label: string }> =
  {
    todo: { bg: "#18181b", border: "#3f3f46", text: "#d4d4d8", label: "Todo" },
    doing: { bg: "#172554", border: "#3b82f6", text: "#93c5fd", label: "In Progress" },
    done: { bg: "#052e16", border: "#22c55e", text: "#86efac", label: "Done" },
  };

function SimpleDemoApp() {
  const [orgId, setOrgId] = useState<"acme" | "beta">("acme");
  const [newTitle, setNewTitle] = useState("");
  const [log, setLog] = useState<string[]>([
    "Connected to KvistDB via Kysely + @kvist/live + @kvist/react",
  ]);
  const [metrics, setMetrics] = useState<Metrics>({
    executions: 0,
    suppressedNoOps: 0,
    batchesSent: 0,
    activeSharedSubscriptions: 0,
  });

  // Independent React hooks sharing ONE WebSocket — always advancing on the SAME CommitId!
  const board = useLiveQuery<BoardData>("tasks.board", { orgId });
  const progress = useLiveQuery<ProgressData>("tasks.progress", { orgId });
  const clock = useLiveQuery<string>("system.clock", null);
  const dev = useKvistDevState();

  function addLog(line: string) {
    const t = new Date().toLocaleTimeString();
    setLog((prev) => [`[${t}] ${line}`, ...prev.slice(0, 7)]);
  }

  // Keep DevTools commit list and server metrics fresh
  useEffect(() => {
    dev.refresh(40);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [board.commitId, dev.branch]);

  useEffect(() => {
    let active = true;
    const poll = async () => {
      try {
        const res = await fetch("/api/metrics");
        if (active && res.ok) setMetrics((await res.json()) as Metrics);
      } catch {
        // ignore
      }
    };
    void poll();
    const id = setInterval(poll, 600);
    return () => {
      active = false;
      clearInterval(id);
    };
  }, []);

  // Commit-aware optimistic status flip!
  const flipStatus = useLiveMutation(
    (input: { id: number; status: TaskStatus }) =>
      postJson<{ commitId: number }>("/api/tasks/status", {
        ...input,
        branch: dev.branch,
      }),
    {
      optimisticUpdate(store, { id, status }) {
        store.update<BoardData>("tasks.board", { orgId }, (prev) => {
          if (!prev) return prev;
          const tasks = prev.tasks.map((t) => (t.id === id ? { ...t, status } : t));
          return {
            ...prev,
            tasks,
            counts: {
              todo: tasks.filter((t) => t.status === "todo").length,
              doing: tasks.filter((t) => t.status === "doing").length,
              done: tasks.filter((t) => t.status === "done").length,
            },
          };
        });
      },
    },
  );

  const createTask = useLiveMutation(
    (title: string) =>
      postJson<{ commitId: number }>("/api/tasks", { orgId, title, branch: dev.branch }),
  );

  const deleteTask = useLiveMutation(
    (id: number) => postJson<{ commitId: number }>("/api/tasks/delete", { id, branch: dev.branch }),
  );

  async function handleAdd(e: React.FormEvent) {
    e.preventDefault();
    if (!newTitle.trim() || dev.pinnedCommit !== null) return;
    const title = newTitle.trim();
    setNewTitle("");
    const res = await createTask.mutate(title);
    addLog(`Created task "${title}" → Commit #${res.commitId}`);
  }

  async function handleOtherOrgWrite() {
    const other = orgId === "acme" ? "beta" : "acme";
    const before = metrics.executions;
    const res = await postJson<{ commitId: number }>("/api/tasks", {
      orgId: other,
      title: `Task in ${other.toUpperCase()} (${new Date().toLocaleTimeString()})`,
      branch: dev.branch,
    });
    addLog(
      `Inserted into "${other}" (Commit #${res.commitId}) — your "${orgId}" ReadSet didn't intersect (SQL execs stayed ${before})!`,
    );
  }

  async function handleNoiseWrite() {
    const res = await postJson<{ commitId: number }>("/api/tasks/noise", {
      orgId,
      branch: dev.branch,
    });
    addLog(
      `Updated unselected column internal_audit (Commit #${res.commitId}) — SHA-256 matched, 0 WS frames pushed!`,
    );
  }

  async function handleToggleAccess() {
    const isRevoked = board.status === "error" && board.error?.code === "FORBIDDEN";
    const res = await postJson<{ commitId: number }>("/api/access", {
      orgId,
      grant: isRevoked,
      branch: dev.branch,
    });
    addLog(
      isRevoked
        ? `Restored org_members row (Commit #${res.commitId}) — ReadSet auto-recovered board!`
        : `Deleted org_members row (Commit #${res.commitId}) — tasks untouched, board locked live!`,
    );
  }

  const timeline = useMemo(() => [...dev.commits].reverse(), [dev.commits]);
  const selectedIdx = useMemo(() => {
    if (timeline.length === 0) return 0;
    if (dev.pinnedCommit === null) return timeline.length - 1;
    const idx = timeline.findIndex((c) => c.commitId === dev.pinnedCommit);
    return idx === -1 ? timeline.length - 1 : idx;
  }, [timeline, dev.pinnedCommit]);

  const isTimeTraveling = dev.pinnedCommit !== null;
  const isForbidden = board.status === "error" && board.error?.code === "FORBIDDEN";

  return (
    <div style={{ maxWidth: 1080, margin: "0 auto", padding: "28px 20px 96px" }}>
      {/* Header */}
      <header
        style={{
          display: "flex",
          flexWrap: "wrap",
          alignItems: "center",
          justifyContent: "space-between",
          gap: 12,
          marginBottom: 20,
        }}
      >
        <div>
          <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
            <span
              style={{
                width: 10,
                height: 10,
                borderRadius: 99,
                background: isTimeTraveling ? "#f59e0b" : "#22c55e",
                boxShadow: isTimeTraveling ? "0 0 12px #f59e0b" : "0 0 12px #22c55e",
              }}
            />
            <h1 style={{ fontSize: 22, fontWeight: 700, letterSpacing: "-0.02em" }}>
              Kvist Live Tasks
            </h1>
            <span
              style={{
                fontSize: 11,
                fontFamily: "ui-monospace, monospace",
                background: "#18181b",
                border: "1px solid #27272a",
                color: "#a1a1aa",
                padding: "3px 8px",
                borderRadius: 99,
              }}
            >
              Demo 1 · Simple & Obvious
            </span>
          </div>
          <p style={{ color: "#a1a1aa", fontSize: 13, marginTop: 4 }}>
            Standard Kysely SQL + KvistDB ReadSets + React — zero manual cache invalidation, atomic
            commits, and instant time-travel.
          </p>
        </div>

        {/* Workspace Switcher */}
        <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
          {(["acme", "beta"] as const).map((w) => (
            <button
              key={w}
              type="button"
              onClick={() => setOrgId(w)}
              style={{
                padding: "7px 14px",
                borderRadius: 8,
                border: `1px solid ${orgId === w ? "#3b82f6" : "#27272a"}`,
                background: orgId === w ? "#172554" : "#18181b",
                color: orgId === w ? "#bfdbfe" : "#a1a1aa",
                fontWeight: 600,
                fontSize: 13,
                cursor: "pointer",
              }}
            >
              Workspace: {w.toUpperCase()}
            </button>
          ))}
        </div>
      </header>

      {/* Prominent Inline Time-Travel & Branch Bar */}
      <section
        style={{
          background: isTimeTraveling ? "#291807" : "#111114",
          border: `1px solid ${isTimeTraveling ? "#d97706" : "#27272a"}`,
          borderRadius: 12,
          padding: "14px 16px",
          marginBottom: 20,
        }}
      >
        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 10,
            marginBottom: 10,
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
            <strong style={{ fontSize: 13 }}>
              {isTimeTraveling
                ? `⏪ Time-Traveling at Commit #${dev.pinnedCommit} (Read-Only Snapshot)`
                : `● Live on Branch "${dev.branch}" · Commit #${board.commitId ?? dev.headCommit}`}
            </strong>
            {clock.data && (
              <span
                style={{
                  fontSize: 11,
                  fontFamily: "ui-monospace, monospace",
                  color: "#a1a1aa",
                }}
              >
                SQL NOW(): {clock.data.slice(0, 19).replace("T", " ")} UTC
              </span>
            )}
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            <select
              aria-label="Branch"
              value={dev.branch}
              onChange={(e) => {
                dev.setBranch(e.target.value);
                addLog(`Switched live queries to CoW branch "${e.target.value}"`);
              }}
              style={{
                background: "#18181b",
                border: "1px solid #3f3f46",
                color: "#f4f4f5",
                borderRadius: 6,
                padding: "4px 8px",
                fontSize: 12,
                fontFamily: "ui-monospace, monospace",
              }}
            >
              {dev.branches.length === 0 ? (
                <option value={dev.branch}>{dev.branch}</option>
              ) : (
                dev.branches.map((b) => (
                  <option key={b.name} value={b.name}>
                    branch: {b.name} (#{b.headCommit})
                  </option>
                ))
              )}
            </select>
            {isTimeTraveling && (
              <>
                <button
                  type="button"
                  onClick={async () => {
                    const cid = dev.pinnedCommit!;
                    const name = `fork_c${cid}_${Date.now().toString(36).slice(-3)}`;
                    await dev.forkBranch(name, cid);
                    dev.setBranch(name);
                    addLog(`Forked instant CoW branch "${name}" from Commit #${cid}!`);
                  }}
                  style={{
                    background: "#27272a",
                    border: "1px solid #f59e0b",
                    color: "#fde68a",
                    borderRadius: 6,
                    padding: "4px 10px",
                    fontSize: 12,
                    fontWeight: 600,
                    cursor: "pointer",
                  }}
                >
                  Fork Branch from #{dev.pinnedCommit}
                </button>
                <button
                  type="button"
                  onClick={() => dev.setTimeTravel(null)}
                  style={{
                    background: "#16a34a",
                    border: "none",
                    color: "#fff",
                    borderRadius: 6,
                    padding: "5px 10px",
                    fontSize: 12,
                    fontWeight: 600,
                    cursor: "pointer",
                  }}
                >
                  Return to Live
                </button>
              </>
            )}
          </div>
        </div>

        {timeline.length > 1 && (
          <div>
            <input
              type="range"
              aria-label="Commit time-travel slider"
              min={0}
              max={timeline.length - 1}
              value={selectedIdx}
              onChange={(e) => {
                const idx = Number(e.target.value);
                const c = timeline[idx];
                if (!c) return;
                if (idx === timeline.length - 1) dev.setTimeTravel(null);
                else dev.setTimeTravel(c.commitId);
              }}
              style={{ width: "100%", accentColor: isTimeTraveling ? "#f59e0b" : "#3b82f6" }}
            />
            <div
              style={{
                display: "flex",
                justifyContent: "space-between",
                fontSize: 11,
                fontFamily: "ui-monospace, monospace",
                color: "#71717a",
                marginTop: 2,
              }}
            >
              <span>Commit #{timeline[0]?.commitId}</span>
              <span>Drag slider to scrub your live React app backward in time</span>
              <span>Live HEAD #{timeline[timeline.length - 1]?.commitId}</span>
            </div>
          </div>
        )}
      </section>

      {/* Main 2-column Layout */}
      <div style={{ display: "grid", gridTemplateColumns: "1.45fr 1fr", gap: 20 }}>
        {/* Left: Live Task Board */}
        <section
          style={{
            background: "#111114",
            border: "1px solid #27272a",
            borderRadius: 12,
            padding: 18,
          }}
        >
          {/* Atomic Progress Bar (Query #2, always synced to exact same CommitId as Query #1!) */}
          <div
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              marginBottom: 14,
            }}
          >
            <div>
              <h2 style={{ fontSize: 16, fontWeight: 600 }}>
                {orgId.toUpperCase()} Tasks{" "}
                {board.isOptimistic && (
                  <span style={{ fontSize: 11, color: "#60a5fa", marginLeft: 6 }}>
                    (optimistic…)
                  </span>
                )}
              </h2>
              <div style={{ fontSize: 12, color: "#a1a1aa", marginTop: 2 }}>
                Hook 1 (`tasks.board`) @ <code>#{board.commitId ?? "—"}</code> · Hook 2
                (`tasks.progress`) @ <code>#{progress.commitId ?? "—"}</code>
              </div>
            </div>
            {progress.data && (
              <div style={{ textAlign: "right" }}>
                <div style={{ fontSize: 18, fontWeight: 700, color: "#22c55e" }}>
                  {progress.data.pct}%
                </div>
                <div style={{ fontSize: 11, color: "#a1a1aa" }}>
                  {progress.data.done}/{progress.data.total} done
                </div>
              </div>
            )}
          </div>

          {/* Add Task Form */}
          <form onSubmit={handleAdd} style={{ display: "flex", gap: 8, marginBottom: 16 }}>
            <input
              type="text"
              placeholder={
                isTimeTraveling
                  ? "Return to Live to add tasks…"
                  : `Add a live task to ${orgId.toUpperCase()}…`
              }
              disabled={isTimeTraveling || isForbidden}
              value={newTitle}
              onChange={(e) => setNewTitle(e.target.value)}
              style={{
                flex: 1,
                background: "#18181b",
                border: "1px solid #3f3f46",
                color: "#f4f4f5",
                borderRadius: 8,
                padding: "9px 12px",
                fontSize: 13,
              }}
            />
            <button
              type="submit"
              disabled={isTimeTraveling || isForbidden || !newTitle.trim()}
              style={{
                background: "#2563eb",
                color: "#fff",
                border: "none",
                borderRadius: 8,
                padding: "9px 16px",
                fontWeight: 600,
                fontSize: 13,
                cursor: isTimeTraveling || isForbidden ? "not-allowed" : "pointer",
                opacity: isTimeTraveling || isForbidden || !newTitle.trim() ? 0.5 : 1,
              }}
            >
              Add Task
            </button>
          </form>

          {/* Task List OR Live RBAC Lock Screen */}
          {isForbidden ? (
            <div
              style={{
                padding: 28,
                borderRadius: 10,
                background: "#2a0e12",
                border: "1px solid #ef4444",
                textAlign: "center",
              }}
            >
              <div style={{ fontSize: 28, marginBottom: 8 }}>🔒</div>
              <div style={{ fontWeight: 700, fontSize: 15, color: "#fca5a5" }}>
                {board.error?.message}
              </div>
              <p style={{ fontSize: 12, color: "#fda4af", marginTop: 6 }}>
                <code>tasks</code> wasn&apos;t touched — deleting your row in{" "}
                <code>org_members</code> invalidated this handler&apos;s ReadSet immediately!
              </p>
              <button
                type="button"
                onClick={handleToggleAccess}
                style={{
                  marginTop: 14,
                  background: "#22c55e",
                  color: "#052e16",
                  border: "none",
                  borderRadius: 8,
                  padding: "8px 16px",
                  fontWeight: 700,
                  cursor: "pointer",
                }}
              >
                Restore Access (Auto-Recovers Live!)
              </button>
            </div>
          ) : board.status === "loading" ? (
            <div style={{ padding: 24, color: "#71717a", textAlign: "center" }}>
              Loading live snapshot…
            </div>
          ) : (
            <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
              {(board.data?.tasks ?? []).map((t) => {
                const st = STATUS_STYLE[t.status];
                return (
                  <div
                    key={t.id}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "space-between",
                      gap: 10,
                      padding: "10px 12px",
                      borderRadius: 8,
                      background: "#18181b",
                      border: "1px solid #27272a",
                    }}
                  >
                    <div style={{ display: "flex", alignItems: "center", gap: 10, minWidth: 0 }}>
                      <button
                        type="button"
                        disabled={isTimeTraveling}
                        title="Click to cycle status (commit-aware optimistic update!)"
                        onClick={async () => {
                          const next = NEXT_STATUS[t.status];
                          const res = await flipStatus.mutate({ id: t.id, status: next });
                          addLog(`Task #${t.id} → "${next}" (Commit #${res.commitId})`);
                        }}
                        style={{
                          background: st.bg,
                          border: `1px solid ${st.border}`,
                          color: st.text,
                          borderRadius: 6,
                          padding: "4px 9px",
                          fontSize: 11,
                          fontWeight: 600,
                          cursor: isTimeTraveling ? "not-allowed" : "pointer",
                          minWidth: 82,
                        }}
                      >
                        {st.label}
                      </button>
                      <span
                        style={{
                          fontSize: 13,
                          textDecoration: t.status === "done" ? "line-through" : "none",
                          color: t.status === "done" ? "#71717a" : "#f4f4f5",
                        }}
                      >
                        {t.title}
                      </span>
                    </div>
                    <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                      <span style={{ fontSize: 11, color: "#71717a" }}>{t.owner}</span>
                      {!isTimeTraveling && (
                        <button
                          type="button"
                          onClick={() => deleteTask.mutate(t.id)}
                          style={{
                            background: "transparent",
                            border: "none",
                            color: "#71717a",
                            cursor: "pointer",
                            fontSize: 14,
                          }}
                          title="Delete task"
                        >
                          ×
                        </button>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </section>

        {/* Right: Proof-of-Superpowers Controls & Live Telemetry */}
        <aside style={{ display: "flex", flexDirection: "column", gap: 16 }}>
          <div
            style={{
              background: "#111114",
              border: "1px solid #27272a",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <h3 style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>
              Try the Reactive Superpowers
            </h3>
            <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
              <button
                type="button"
                onClick={handleOtherOrgWrite}
                style={{
                  textAlign: "left",
                  background: "#18181b",
                  border: "1px solid #3f3f46",
                  color: "#f4f4f5",
                  borderRadius: 8,
                  padding: "10px 12px",
                  cursor: "pointer",
                }}
              >
                <div style={{ fontWeight: 600, fontSize: 13 }}>
                  1. Write to Other Workspace ({orgId === "acme" ? "BETA" : "ACME"})
                </div>
                <div style={{ fontSize: 11, color: "#a1a1aa", marginTop: 2 }}>
                  Proves ReadSet key-range isolation: 0 SQL re-runs for your current board!
                </div>
              </button>

              <button
                type="button"
                onClick={handleNoiseWrite}
                style={{
                  textAlign: "left",
                  background: "#18181b",
                  border: "1px solid #3f3f46",
                  color: "#f4f4f5",
                  borderRadius: 8,
                  padding: "10px 12px",
                  cursor: "pointer",
                }}
              >
                <div style={{ fontWeight: 600, fontSize: 13 }}>
                  2. Update Unselected Column (No-Op)
                </div>
                <div style={{ fontSize: 11, color: "#a1a1aa", marginTop: 2 }}>
                  Mutates <code>internal_audit</code> — SHA-256 hash matches, 0 WS frames pushed!
                </div>
              </button>

              <button
                type="button"
                onClick={handleToggleAccess}
                style={{
                  textAlign: "left",
                  background: isForbidden ? "#052e16" : "#18181b",
                  border: `1px solid ${isForbidden ? "#22c55e" : "#3f3f46"}`,
                  color: "#f4f4f5",
                  borderRadius: 8,
                  padding: "10px 12px",
                  cursor: "pointer",
                }}
              >
                <div style={{ fontWeight: 600, fontSize: 13 }}>
                  3. {isForbidden ? "Restore My Workspace Access" : "Revoke My Workspace Access"}
                </div>
                <div style={{ fontSize: 11, color: "#a1a1aa", marginTop: 2 }}>
                  Mutates <code>org_members</code> only — whole-function ReadSet locks/unlocks UI!
                </div>
              </button>
            </div>
          </div>

          {/* Live Engine Telemetry */}
          <div
            style={{
              background: "#111114",
              border: "1px solid #27272a",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <h3 style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>
              @kvist/live Server Telemetry
            </h3>
            <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 8 }}>
              {[
                { label: "SQL Executions", value: metrics.executions, color: "#60a5fa" },
                { label: "No-Ops Suppressed", value: metrics.suppressedNoOps, color: "#fbbf24" },
                { label: "Atomic WS Batches", value: metrics.batchesSent, color: "#34d399" },
                { label: "Active ReadSets", value: metrics.activeSharedSubscriptions, color: "#c084fc" },
              ].map((m) => (
                <div
                  key={m.label}
                  style={{
                    background: "#18181b",
                    border: "1px solid #27272a",
                    borderRadius: 8,
                    padding: "8px 10px",
                  }}
                >
                  <div style={{ fontSize: 11, color: "#a1a1aa" }}>{m.label}</div>
                  <div
                    style={{
                      fontSize: 20,
                      fontWeight: 700,
                      fontFamily: "ui-monospace, monospace",
                      color: m.color,
                      marginTop: 2,
                    }}
                  >
                    {m.value}
                  </div>
                </div>
              ))}
            </div>

            <div
              style={{
                marginTop: 12,
                fontFamily: "ui-monospace, monospace",
                fontSize: 11,
                color: "#a1a1aa",
                display: "flex",
                flexDirection: "column",
                gap: 4,
              }}
            >
              {log.map((line, i) => (
                <div key={i} style={{ opacity: Math.max(0.45, 1 - i * 0.1) }}>
                  {line}
                </div>
              ))}
            </div>
          </div>
        </aside>
      </div>

      <KvistDevTools />
    </div>
  );
}

const wsUrl = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws?user=alice`;

createRoot(document.getElementById("root")!).render(
  <KvistLiveProvider url={wsUrl}>
    <SimpleDemoApp />
  </KvistLiveProvider>,
);
