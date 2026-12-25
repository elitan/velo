import { useEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import {
  KvistDevTools,
  KvistLiveProvider,
  useKvistDevState,
  useLiveMutation,
  useLiveQuery,
} from "@kvist/react";

type TaskStatus = "todo" | "doing" | "done";
type OrgId = "acme" | "beta";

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

type ExperimentId = "isolation" | "noop" | "rbac";

interface ExperimentResult {
  commitId: number;
  delta: { executions: number; suppressedNoOps: number; batchesSent: number };
  note: string;
}

const EMPTY_METRICS: Metrics = {
  executions: 0,
  suppressedNoOps: 0,
  batchesSent: 0,
  activeSharedSubscriptions: 0,
};

async function postJson<T>(url: string, body: unknown): Promise<T> {
  const res = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw new Error(await res.text());
  return (await res.json()) as T;
}

async function fetchMetrics(): Promise<Metrics> {
  const res = await fetch("/api/metrics");
  if (!res.ok) throw new Error("metrics unavailable");
  return (await res.json()) as Metrics;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

const COLUMNS: Array<{ status: TaskStatus; label: string; color: string; next: string }> = [
  { status: "todo", label: "To do", color: "#8b968f", next: "Start" },
  { status: "doing", label: "In progress", color: "#60a5fa", next: "Finish" },
  { status: "done", label: "Done", color: "#4ade80", next: "Reopen" },
];

const NEXT_STATUS: Record<TaskStatus, TaskStatus> = { todo: "doing", doing: "done", done: "todo" };

function hueFor(name: string): number {
  let h = 0;
  for (const ch of name) h = (h * 31 + ch.charCodeAt(0)) % 360;
  return h;
}

/** Re-triggers a small "bump" animation whenever `value` changes (but not on first paint). */
function Ticker({ value, style }: { value: ReactNode; style?: CSSProperties }) {
  const prev = useRef(value);
  const [n, setN] = useState(0);
  useEffect(() => {
    if (prev.current !== value) {
      prev.current = value;
      setN((x) => x + 1);
    }
  }, [value]);
  return (
    <span key={n} className={n > 0 ? "stat-value bump" : "stat-value"} style={style}>
      {value}
    </span>
  );
}

function KvistMark() {
  return (
    <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden>
      <path d="M6 21V8" />
      <path d="M6 13c0-3 2-5 6-5" />
      <path d="M6 9c0-3 1.5-5 4-6" />
      <circle cx="15" cy="8" r="2.5" fill="currentColor" stroke="none" />
      <circle cx="11" cy="3" r="1.8" fill="currentColor" stroke="none" />
    </svg>
  );
}

function ProgressRing({ pct }: { pct: number }) {
  const r = 23;
  const c = 2 * Math.PI * r;
  return (
    <div className="ring" title={`${pct}% done`}>
      <svg width="56" height="56" viewBox="0 0 56 56">
        <circle cx="28" cy="28" r={r} fill="none" stroke="var(--surface-3)" strokeWidth="5" />
        <circle
          cx="28"
          cy="28"
          r={r}
          fill="none"
          stroke="var(--mode)"
          strokeWidth="5"
          strokeLinecap="round"
          strokeDasharray={c}
          strokeDashoffset={c * (1 - pct / 100)}
        />
      </svg>
      <div className="ring-label">{pct}%</div>
    </div>
  );
}

function SimpleDemoApp() {
  const [orgId, setOrgId] = useState<OrgId>("acme");
  const [newTitle, setNewTitle] = useState("");
  const [log, setLog] = useState<Array<{ t: string; line: string; id: number }>>([]);
  const logId = useRef(0);
  const [metrics, setMetrics] = useState<Metrics>(EMPTY_METRICS);
  const [running, setRunning] = useState<ExperimentId | null>(null);
  const [results, setResults] = useState<Partial<Record<ExperimentId, ExperimentResult>>>({});

  // Independent React hooks sharing ONE WebSocket — always advancing on the SAME CommitId!
  const board = useLiveQuery<BoardData>("tasks.board", { orgId });
  const progress = useLiveQuery<ProgressData>("tasks.progress", { orgId });
  const clock = useLiveQuery<string>("system.clock", null);
  const dev = useKvistDevState();

  const otherOrg: OrgId = orgId === "acme" ? "beta" : "acme";
  const isTimeTraveling = dev.pinnedCommit !== null;
  const isForbidden = board.status === "error" && board.error?.code === "FORBIDDEN";
  const readOnly = isTimeTraveling || isForbidden;

  function addLog(line: string) {
    const t = new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
    logId.current += 1;
    const id = logId.current;
    setLog((prev) => [{ t, line, id }, ...prev.slice(0, 6)]);
  }

  // Keep the commit timeline fresh
  useEffect(() => {
    dev.refresh(40);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [board.commitId, dev.branch]);

  useEffect(() => {
    let active = true;
    const poll = async () => {
      try {
        const m = await fetchMetrics();
        if (active) setMetrics(m);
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

  // Results describe the workspace they ran against; clear them on switch.
  useEffect(() => setResults({}), [orgId]);

  // Commit-aware optimistic status flip!
  const flipStatus = useLiveMutation(
    (input: { id: number; status: TaskStatus }) =>
      postJson<{ commitId: number }>("/api/tasks/status", { ...input, branch: dev.branch }),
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

  const createTask = useLiveMutation((title: string) =>
    postJson<{ commitId: number }>("/api/tasks", { orgId, title, branch: dev.branch }),
  );

  const deleteTask = useLiveMutation(
    (id: number) => postJson<{ commitId: number }>("/api/tasks/delete", { id, branch: dev.branch }),
    {
      optimisticUpdate(store, id) {
        store.update<BoardData>("tasks.board", { orgId }, (prev) =>
          prev ? { ...prev, tasks: prev.tasks.filter((t) => t.id !== id) } : prev,
        );
      },
    },
  );

  async function handleAdd(e: React.FormEvent) {
    e.preventDefault();
    if (!newTitle.trim() || readOnly) return;
    const title = newTitle.trim();
    setNewTitle("");
    const res = await createTask.mutate(title);
    addLog(`Added "${title}" → commit #${res.commitId}`);
  }

  /** Runs a write and reports exactly what the reactive engine did in response. */
  async function runExperiment(id: ExperimentId, write: () => Promise<{ commitId: number }>, note: string) {
    if (running) return;
    setRunning(id);
    try {
      const before = await fetchMetrics().catch(() => metrics);
      const res = await write();
      await sleep(700);
      const after = await fetchMetrics().catch(() => before);
      setMetrics(after);
      const result: ExperimentResult = {
        commitId: res.commitId,
        note,
        delta: {
          executions: after.executions - before.executions,
          suppressedNoOps: after.suppressedNoOps - before.suppressedNoOps,
          batchesSent: after.batchesSent - before.batchesSent,
        },
      };
      setResults((r) => ({ ...r, [id]: result }));
      addLog(`${note} → commit #${res.commitId}`);
    } catch (err) {
      addLog(`Failed: ${err instanceof Error ? err.message : String(err)}`);
    } finally {
      setRunning(null);
    }
  }

  const runIsolation = () =>
    runExperiment(
      "isolation",
      () =>
        postJson<{ commitId: number }>("/api/tasks", {
          orgId: otherOrg,
          title: `Task in ${otherOrg.toUpperCase()} (${new Date().toLocaleTimeString()})`,
          branch: dev.branch,
        }),
      `Wrote to ${otherOrg.toUpperCase()} — ${orgId.toUpperCase()} board untouched`,
    );

  const runNoop = () =>
    runExperiment(
      "noop",
      () => postJson<{ commitId: number }>("/api/tasks/noise", { orgId, branch: dev.branch }),
      "Changed internal_audit — result hash unchanged",
    );

  const runRbac = () =>
    runExperiment(
      "rbac",
      () => postJson<{ commitId: number }>("/api/access", { orgId, grant: isForbidden, branch: dev.branch }),
      isForbidden ? "Restored membership — board back" : "Removed membership — board locked",
    );

  const timeline = useMemo(() => [...dev.commits].reverse(), [dev.commits]);
  const selectedIdx = useMemo(() => {
    if (timeline.length === 0) return 0;
    if (dev.pinnedCommit === null) return timeline.length - 1;
    const idx = timeline.findIndex((c) => c.commitId === dev.pinnedCommit);
    return idx === -1 ? timeline.length - 1 : idx;
  }, [timeline, dev.pinnedCommit]);
  const pct = timeline.length > 1 ? (selectedIdx / (timeline.length - 1)) * 100 : 100;

  function scrubTo(idx: number) {
    const c = timeline[idx];
    if (!c) return;
    dev.setTimeTravel(idx === timeline.length - 1 ? null : c.commitId);
  }

  async function forkHere() {
    const cid = dev.pinnedCommit;
    if (cid === null) return;
    const name = `fork_c${cid}_${Date.now().toString(36).slice(-3)}`;
    try {
      await dev.forkBranch(name, cid);
      dev.setBranch(name);
      addLog(`Forked branch "${name}" from commit #${cid}`);
    } catch (err) {
      addLog(`Fork failed: ${err instanceof Error ? err.message : String(err)}`);
    }
  }

  const tasks = board.data?.tasks ?? [];
  const hooksInSync = board.commitId !== null && board.commitId === progress.commitId;
  const liveCommit = board.commitId ?? dev.headCommit;

  return (
    <div className="app" data-mode={isTimeTraveling ? "past" : "live"}>
      <div className="wrap">
        {/* Top bar */}
        <header className="topbar">
          <div className="brand">
            <div className="brand-mark">
              <KvistMark />
            </div>
            <div>
              <h1>Kvist Live Tasks</h1>
              <p>Demo 1 · Kysely + @kvist/live + @kvist/react</p>
            </div>
            <span className="conn" title="WebSocket connection">
              <span className={`dot ${dev.connectionState === "open" ? (isTimeTraveling ? "past" : "on") : ""}`} />
              {dev.connectionState}
            </span>
          </div>
          <div className="segmented" role="group" aria-label="Workspace">
            {(["acme", "beta"] as const).map((w) => (
              <button key={w} type="button" aria-pressed={orgId === w} onClick={() => setOrgId(w)}>
                {w === "acme" ? "Acme" : "Beta"}
              </button>
            ))}
          </div>
        </header>

        <section className="hero">
          <h2>
            Every box here is a <em>live SQL query</em>. Change the data any way you like — the UI
            follows, commit by commit.
          </h2>
          <p>
            No cache keys, no invalidation. Plain Kysely on the server; KvistDB tracks what each
            query read and re-runs it only when that data changes.
          </p>
        </section>

        {/* Timeline */}
        <section className="timeline" aria-label="Commit timeline">
          <div className="tl-row">
            <div className="tl-status">
              <span className={`dot ${isTimeTraveling ? "past" : "on"}`} />
              <span className="tl-label">{isTimeTraveling ? "Viewing the past" : "Live"}</span>
              <span className="tl-commit">
                {isTimeTraveling ? `commit #${dev.pinnedCommit} · read-only` : `${dev.branch} · commit #${liveCommit}`}
              </span>
              {clock.data && <span className="tl-clock">NOW() {clock.data.slice(11, 19)} UTC</span>}
            </div>
            <div className="tl-actions">
              <select
                className="select"
                aria-label="Branch"
                value={dev.branch}
                onChange={(e) => {
                  dev.setBranch(e.target.value);
                  addLog(`Switched to branch "${e.target.value}"`);
                }}
              >
                {dev.branches.length === 0 ? (
                  <option value={dev.branch}>{dev.branch}</option>
                ) : (
                  dev.branches.map((b) => (
                    <option key={b.name} value={b.name}>
                      {b.name} · #{b.headCommit}
                    </option>
                  ))
                )}
              </select>
              {isTimeTraveling && (
                <>
                  <button type="button" className="btn btn-past" onClick={forkHere}>
                    Fork branch here
                  </button>
                  <button type="button" className="btn btn-primary" onClick={() => dev.setTimeTravel(null)}>
                    Back to live
                  </button>
                </>
              )}
            </div>
          </div>

          {timeline.length > 1 ? (
            <div className="scrub">
              <input
                type="range"
                className="range"
                aria-label="Commit time-travel slider"
                min={0}
                max={timeline.length - 1}
                value={selectedIdx}
                onChange={(e) => scrubTo(Number(e.target.value))}
                style={{ "--pct": `${pct}%` } as CSSProperties}
              />
              <div className="ticks" aria-hidden>
                {timeline.map((c, i) => (
                  <span key={c.commitId} className={c.isDdl ? "ddl" : i <= selectedIdx ? "on" : ""} />
                ))}
              </div>
              <div className="scrub-legend">
                <span>#{timeline[0]?.commitId}</span>
                <span className="hint">Drag to rewind the whole app to any commit</span>
                <span>#{timeline[timeline.length - 1]?.commitId} now</span>
              </div>
            </div>
          ) : (
            <div className="scrub-legend" style={{ marginTop: 8 }}>
              <span className="hint">Make a change below — each commit lands on this timeline.</span>
            </div>
          )}
        </section>

        <div className="grid">
          {/* Board */}
          <section className="panel" aria-label="Task board">
            <div className="panel-head">
              <div>
                <div className="panel-title">
                  {orgId === "acme" ? "Acme" : "Beta"} board
                  {board.data?.role && <span className="chip">{board.data.role}</span>}
                </div>
                <div className="hooks">
                  <span className="chip" title="useLiveQuery('tasks.board')">board #{board.commitId ?? "—"}</span>
                  <span className="chip" title="useLiveQuery('tasks.progress')">progress #{progress.commitId ?? "—"}</span>
                  {hooksInSync && (
                    <span className="chip ok" title="Two independent hooks always land on the same commit — no tearing">
                      ✓ same commit
                    </span>
                  )}
                  {board.isOptimistic && <span className="chip info">optimistic</span>}
                </div>
              </div>
              {progress.data && <ProgressRing pct={progress.data.pct} />}
            </div>

            <form onSubmit={handleAdd} className="add">
              <input
                type="text"
                className="input"
                placeholder={
                  isTimeTraveling
                    ? "Go back to live to add tasks"
                    : isForbidden
                      ? "No access to this workspace"
                      : `Add a task to ${orgId === "acme" ? "Acme" : "Beta"}…`
                }
                disabled={readOnly}
                value={newTitle}
                onChange={(e) => setNewTitle(e.target.value)}
              />
              <button type="submit" className="btn btn-primary" disabled={readOnly || !newTitle.trim()}>
                Add
              </button>
            </form>

            {isForbidden ? (
              <div className="lock" role="status">
                <div className="lock-icon">
                  <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden>
                    <rect x="4" y="11" width="16" height="10" rx="2" />
                    <path d="M8 11V7a4 4 0 0 1 8 0v4" />
                  </svg>
                </div>
                <h3>{board.error?.message ?? "Access revoked"}</h3>
                <p>
                  Nothing in <code>tasks</code> changed. Your row in <code>org_members</code> was
                  deleted — the query read it, so it re-ran and locked instantly.
                </p>
                <button type="button" className="btn btn-primary" disabled={running !== null} onClick={runRbac}>
                  Restore access
                </button>
              </div>
            ) : board.status === "loading" ? (
              <div className="board">
                {COLUMNS.map((c) => (
                  <div key={c.status} className="col">
                    <div className="skeleton" />
                  </div>
                ))}
              </div>
            ) : (
              <div className="board">
                {isTimeTraveling && <div className="past-veil" aria-hidden />}
                {COLUMNS.map((col) => {
                  const list = tasks.filter((t) => t.status === col.status);
                  return (
                    <div key={col.status} className="col">
                      <div className="col-head">
                        <span>
                          <span className="swatch" style={{ background: col.color }} />
                          {col.label}
                        </span>
                        <span className="count">{list.length}</span>
                      </div>
                      <div className="col-list">
                        {list.length === 0 && <div className="empty">Nothing here</div>}
                        {list.map((t) => (
                          <article key={t.id} className="card" data-status={t.status}>
                            <div className="card-title">{t.title}</div>
                            <div className="card-foot">
                              <span className="who">
                                <span className="avatar" style={{ background: `hsl(${hueFor(t.owner)} 65% 68%)` }}>
                                  {t.owner.slice(0, 1).toUpperCase()}
                                </span>
                                {t.owner}
                              </span>
                              <span className="card-actions">
                                <button
                                  type="button"
                                  className="icon-btn advance"
                                  disabled={readOnly}
                                  title={`${col.next} (optimistic, confirmed by commit)`}
                                  aria-label={`${col.next} "${t.title}"`}
                                  onClick={async () => {
                                    const next = NEXT_STATUS[t.status];
                                    try {
                                      const res = await flipStatus.mutate({ id: t.id, status: next });
                                      addLog(`#${t.id} → ${next} · commit #${res.commitId}`);
                                    } catch (err) {
                                      addLog(`Update failed: ${err instanceof Error ? err.message : String(err)}`);
                                    }
                                  }}
                                >
                                  {t.status === "done" ? "↺" : "→"}
                                </button>
                                <button
                                  type="button"
                                  className="icon-btn del"
                                  disabled={readOnly}
                                  title="Delete task"
                                  aria-label={`Delete "${t.title}"`}
                                  onClick={async () => {
                                    try {
                                      const res = await deleteTask.mutate(t.id);
                                      addLog(`Deleted #${t.id} · commit #${res.commitId}`);
                                    } catch (err) {
                                      addLog(`Delete failed: ${err instanceof Error ? err.message : String(err)}`);
                                    }
                                  }}
                                >
                                  ×
                                </button>
                              </span>
                            </div>
                          </article>
                        ))}
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </section>

          {/* Experiments + telemetry */}
          <aside style={{ display: "flex", flexDirection: "column", gap: 20 }}>
            <section className="panel" aria-label="Experiments">
              <div className="eyebrow">Try it · see what the engine did</div>
              <div className="experiments">
                <Experiment
                  num={1}
                  title={`Write to ${otherOrg === "acme" ? "Acme" : "Beta"} instead`}
                  desc="Inserts a task in the other workspace. Your board read a different key range, so it should not move."
                  disabled={running !== null || isTimeTraveling}
                  running={running === "isolation"}
                  result={results.isolation}
                  highlight="executions"
                  onClick={runIsolation}
                />
                <Experiment
                  num={2}
                  title="Change a column nobody shows"
                  desc="Updates internal_audit on every task here. The query re-runs, but the result is identical — nothing is pushed."
                  disabled={running !== null || isTimeTraveling || isForbidden}
                  running={running === "noop"}
                  result={results.noop}
                  highlight="suppressedNoOps"
                  onClick={runNoop}
                />
                <Experiment
                  num={3}
                  title={isForbidden ? "Restore my access" : "Revoke my access"}
                  desc="Touches only org_members. The board's permission check read that row, so the whole board locks or unlocks live."
                  tone={isForbidden ? "restore" : "danger"}
                  disabled={running !== null || isTimeTraveling}
                  running={running === "rbac"}
                  result={results.rbac}
                  onClick={runRbac}
                />
              </div>
            </section>

            <section className="panel" aria-label="Server telemetry">
              <div className="eyebrow">@kvist/live server</div>
              <div className="stats">
                {[
                  { label: "SQL runs", value: metrics.executions, color: "#93c5fd" },
                  { label: "No-ops suppressed", value: metrics.suppressedNoOps, color: "#fcd34d" },
                  { label: "Atomic batches", value: metrics.batchesSent, color: "#86efac" },
                  { label: "Shared queries", value: metrics.activeSharedSubscriptions, color: "#d8b4fe" },
                ].map((m) => (
                  <div key={m.label} className="stat">
                    <div className="stat-label">{m.label}</div>
                    <Ticker value={m.value} style={{ color: m.color }} />
                  </div>
                ))}
              </div>
              <div className="log" aria-live="polite">
                {log.length === 0 ? (
                  <div className="log-line">
                    <time>—</time>
                    <span>Connected. Changes you make show up here.</span>
                  </div>
                ) : (
                  log.map((l) => (
                    <div key={l.id} className="log-line">
                      <time>{l.t}</time>
                      <span>{l.line}</span>
                    </div>
                  ))
                )}
              </div>
            </section>
          </aside>
        </div>

        <p className="footer-note">
          Open this page in a second tab — every change shows up in both, on the same commit.
        </p>
      </div>

      <KvistDevTools />
    </div>
  );
}

function Experiment(props: {
  num: number;
  title: string;
  desc: string;
  disabled: boolean;
  running: boolean;
  result?: ExperimentResult;
  highlight?: keyof ExperimentResult["delta"];
  tone?: "danger" | "restore";
  onClick: () => void;
}) {
  const { result } = props;
  const fmt = (n: number) => (n > 0 ? `+${n}` : String(n));
  return (
    <button type="button" className={`exp ${props.tone ?? ""}`} disabled={props.disabled} onClick={props.onClick}>
      <span className="exp-num">{props.num}</span>
      <span>
        <span className="exp-title">{props.title}</span>
        <span className="exp-desc">{props.desc}</span>
        {props.running ? (
          <span className="exp-running">committing · measuring…</span>
        ) : result ? (
          <span className="exp-result">
            <span className="chip">commit #{result.commitId}</span>
            <span className={`chip ${props.highlight === "executions" ? "ok" : ""}`}>
              SQL runs {fmt(result.delta.executions)}
            </span>
            <span className={`chip ${props.highlight === "suppressedNoOps" ? "ok" : ""}`}>
              no-ops {fmt(result.delta.suppressedNoOps)}
            </span>
            <span className="chip">batches {fmt(result.delta.batchesSent)}</span>
          </span>
        ) : null}
      </span>
    </button>
  );
}

const wsUrl = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws?user=alice`;

createRoot(document.getElementById("root")!).render(
  <KvistLiveProvider url={wsUrl}>
    <SimpleDemoApp />
  </KvistLiveProvider>,
);
