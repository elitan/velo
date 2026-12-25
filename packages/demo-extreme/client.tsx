import { useEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import {
  KvistDevTools,
  KvistLiveProvider,
  useKvistDevState,
  useLiveMutation,
  useLiveQuery,
} from "@kvist/react";

type Sector = "compute" | "energy" | "orbital";

interface Position {
  id: number;
  asset: string;
  allocationUsd: number;
  pnlUsd: number;
  healthPct: number;
  status: "nominal" | "warning" | "critical" | "optimized";
}

interface PositionsPayload {
  clearance: string;
  snapshotTime: string;
  positions: Position[];
}

interface KpisPayload {
  totalAllocation: number;
  totalPnl: number;
  avgHealth: number;
  openIncidents: number;
  criticalCount: number;
  assetCount: number;
}

interface Tick {
  seq: number;
  valueUsd: number;
  latencyMs: number;
}

interface Incident {
  id: number;
  severity: "info" | "warn" | "crit";
  message: string;
  resolved: boolean;
}

interface AgentRun {
  branch: string;
  sector: Sector;
  stepsDone: number;
  maxSteps: number;
  status: "running" | "ready_to_merge" | "merged" | "discarded";
  log: string[];
}

interface StatusPayload {
  metrics: {
    executions: number;
    suppressedNoOps: number;
    batchesSent: number;
    activeSharedSubscriptions: number;
    resyncs: number;
  };
  stormActive: boolean;
  stormCommits: number;
  stormNoiseCommits: number;
  fullScanAlerts: Array<{ queryName: string; tables: string[]; at: number }>;
  agents: AgentRun[];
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

function fmtMoney(n: number): string {
  const sign = n < 0 ? "-" : "";
  return `${sign}$${Math.abs(Math.round(n)).toLocaleString()}`;
}

function fmtCompact(n: number): string {
  const sign = n < 0 ? "-" : "";
  const a = Math.abs(n);
  if (a >= 1e9) return `${sign}$${(a / 1e9).toFixed(2)}B`;
  if (a >= 1e6) return `${sign}$${(a / 1e6).toFixed(2)}M`;
  if (a >= 1e3) return `${sign}$${(a / 1e3).toFixed(1)}K`;
  return `${sign}$${Math.round(a)}`;
}

const signed = (n: number, f: (n: number) => string) => `${n >= 0 ? "+" : ""}${f(n)}`;

const STATUS_COLOR: Record<Position["status"], string> = {
  nominal: "#4ade80",
  warning: "#fbbf24",
  critical: "#ff6b6b",
  optimized: "#b48cff",
};

/** Re-plays a short flash whenever `value` changes (skips first paint). */
function Flash({ value, className, style }: { value: ReactNode; className: string; style?: CSSProperties }) {
  const prev = useRef(value);
  const [n, setN] = useState(0);
  useEffect(() => {
    if (prev.current !== value) {
      prev.current = value;
      setN((x) => x + 1);
    }
  }, [value]);
  return (
    <span key={n} className={n > 0 ? `${className} flash` : className} style={style}>
      {value}
    </span>
  );
}

function Mark() {
  return (
    <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden>
      <path d="M5 21V9" />
      <path d="M5 14c0-3 2.5-5 7-5" />
      <path d="M5 10c0-3.5 2-6 6-7" />
      <circle cx="15" cy="9" r="2.6" fill="currentColor" stroke="none" />
      <circle cx="19" cy="15" r="1.8" fill="currentColor" stroke="none" />
      <path d="M12 9c3 0 6 2 7 6" strokeDasharray="2 3" />
    </svg>
  );
}

function ValuationChart({ ticks }: { ticks: Tick[] }) {
  if (ticks.length < 2) return <div className="chart-empty">Waiting for ticks…</div>;
  const w = 640;
  const h = 150;
  const padY = 14;
  const vals = ticks.map((t) => t.valueUsd);
  const min = Math.min(...vals);
  const max = Math.max(...vals);
  const span = Math.max(1, max - min);
  const pts = ticks.map((t, i) => {
    const x = (i / (ticks.length - 1)) * w;
    const y = h - padY - ((t.valueUsd - min) / span) * (h - padY * 2);
    return [x, y] as const;
  });
  const line = pts.map(([x, y], i) => `${i ? "L" : "M"}${x.toFixed(1)},${y.toFixed(1)}`).join(" ");
  const area = `${line} L${w},${h} L0,${h} Z`;
  const last = pts[pts.length - 1]!;
  return (
    <div className="chart">
      <svg viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none" role="img" aria-label="Valuation stream">
        <defs>
          <linearGradient id="kvChartFill" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--mode)" stopOpacity="0.32" />
            <stop offset="100%" stopColor="var(--mode)" stopOpacity="0" />
          </linearGradient>
        </defs>
        {[0.25, 0.5, 0.75].map((f) => (
          <line key={f} x1="0" x2={w} y1={h * f} y2={h * f} stroke="var(--line)" strokeDasharray="3 5" vectorEffect="non-scaling-stroke" />
        ))}
        <path d={area} fill="url(#kvChartFill)" />
        <path d={line} fill="none" stroke="var(--mode)" strokeWidth="2" strokeLinejoin="round" vectorEffect="non-scaling-stroke" />
        <line x1={last[0]} x2={last[0]} y1={0} y2={h} stroke="var(--mode)" strokeOpacity="0.25" vectorEffect="non-scaling-stroke" />
      </svg>
      <span className="chart-axis" style={{ top: 2 }}>{fmtCompact(max)}</span>
      <span className="chart-axis" style={{ bottom: 2 }}>{fmtCompact(min)}</span>
    </div>
  );
}

/** Deliberately unindexed subscriber that trips KvistDB's real-time full-scan guardrail. */
function UnindexedAuditTrap() {
  const audit = useLiveQuery<{ atRiskAssets: Array<{ id: number; asset: string; healthPct: number }> }>(
    "ops.unindexedAudit",
    null,
  );
  const scans = audit.fullTableScans.length > 0 ? audit.fullTableScans : ["positions"];
  return (
    <div className="guard" role="status">
      <strong>⚠ Full-table-scan guardrail · ops.unindexedAudit</strong>
      <p>
        KvistDB flagged <code>fullTableScans: {JSON.stringify(scans)}</code>. This query reads every
        sector, so any write anywhere re-runs it · {audit.data?.atRiskAssets.length ?? 0} assets
        under 80% health.
      </p>
    </div>
  );
}

function MissionControlApp() {
  const [sector, setSector] = useState<Sector>("compute");
  const [enableFullScanTrap, setEnableFullScanTrap] = useState(false);
  const [replaying, setReplaying] = useState(false);
  const [status, setStatus] = useState<StatusPayload | null>(null);
  const [stormRate, setStormRate] = useState(0);
  const [busy, setBusy] = useState<string | null>(null);
  const replayTimer = useRef<ReturnType<typeof setInterval> | null>(null);
  const rateSample = useRef<{ t: number; n: number } | null>(null);

  // 4 independent hooks on ONE WebSocket — advancing atomically on the exact same CommitId.
  const positions = useLiveQuery<PositionsPayload>("ops.positions", { sector });
  const kpis = useLiveQuery<KpisPayload>("ops.kpis", { sector });
  const sparkline = useLiveQuery<Tick[]>("ops.sparkline", { sector });
  const incidents = useLiveQuery<Incident[]>("ops.incidents", { sector });
  const clock = useLiveQuery<string>("ops.clock", null);
  const dev = useKvistDevState();

  useEffect(() => {
    dev.refresh(80);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [positions.commitId, dev.branch]);

  useEffect(() => {
    let alive = true;
    const poll = async () => {
      try {
        const res = await fetch("/api/status");
        if (!alive || !res.ok) return;
        const s = (await res.json()) as StatusPayload;
        const now = performance.now();
        const prev = rateSample.current;
        if (prev && now > prev.t) {
          const inst = ((s.stormCommits - prev.n) * 1000) / (now - prev.t);
          setStormRate((r) => (s.stormActive ? r * 0.6 + inst * 0.4 : 0));
        }
        rateSample.current = { t: now, n: s.stormCommits };
        setStatus(s);
      } catch {
        // ignore
      }
    };
    void poll();
    const id = setInterval(poll, 450);
    return () => {
      alive = false;
      clearInterval(id);
    };
  }, []);

  // Commit-aware optimistic boost.
  const boostAsset = useLiveMutation(
    (id: number) => postJson<{ commitId: number }>("/api/boost", { id, sector, branch: dev.branch }),
    {
      optimisticUpdate(store, id) {
        store.update<PositionsPayload>("ops.positions", { sector }, (prev) => {
          if (!prev) return prev;
          return {
            ...prev,
            positions: prev.positions.map((p) =>
              p.id === id
                ? { ...p, healthPct: Math.min(99, p.healthPct + 12), pnlUsd: p.pnlUsd + 4500, status: "optimized" }
                : p,
            ),
          };
        });
      },
    },
  );

  const timeline = useMemo(() => [...dev.commits].reverse(), [dev.commits]);
  const selectedIdx = useMemo(() => {
    if (timeline.length === 0) return 0;
    if (dev.pinnedCommit === null) return timeline.length - 1;
    const idx = timeline.findIndex((c) => c.commitId === dev.pinnedCommit);
    return idx === -1 ? timeline.length - 1 : idx;
  }, [timeline, dev.pinnedCommit]);

  // DVR replay — scrubs CommitIds automatically like a video.
  useEffect(() => {
    if (!replaying) {
      if (replayTimer.current) {
        clearInterval(replayTimer.current);
        replayTimer.current = null;
      }
      return;
    }
    if (timeline.length < 2) {
      setReplaying(false);
      return;
    }
    let idx = selectedIdx >= timeline.length - 1 ? 0 : selectedIdx;
    dev.setTimeTravel(timeline[idx]!.commitId);
    replayTimer.current = setInterval(() => {
      idx += 1;
      if (idx >= timeline.length - 1) {
        dev.setTimeTravel(null);
        setReplaying(false);
        return;
      }
      dev.setTimeTravel(timeline[idx]!.commitId);
    }, 240);
    return () => {
      if (replayTimer.current) clearInterval(replayTimer.current);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [replaying]);

  function jumpTo(idx: number) {
    setReplaying(false);
    const c = timeline[idx];
    if (!c) return;
    dev.setTimeTravel(idx === timeline.length - 1 ? null : c.commitId);
  }

  async function act(key: string, fn: () => Promise<unknown>) {
    setBusy(key);
    try {
      await fn();
    } catch (err) {
      console.error(err);
    } finally {
      setBusy(null);
    }
  }

  const isTimeTraveling = dev.pinnedCommit !== null;
  const isAgentBranch = dev.branch.startsWith("agent_");
  const mode = isTimeTraveling ? "past" : isAgentBranch ? "agent" : "live";
  const isForbidden = positions.status === "error" && positions.error?.code === "FORBIDDEN";
  const hookCommits = [positions.commitId, kpis.commitId, sparkline.commitId, incidents.commitId];
  const allSynced = hookCommits[0] !== null && hookCommits.every((c) => c === hookCommits[0]);
  const activeCommit = timeline[selectedIdx];
  const agents = status?.agents ?? [];
  const lastTick = sparkline.data?.[sparkline.data.length - 1];

  const kpiTiles = [
    { label: "Sector exposure", val: kpis.data ? fmtMoney(kpis.data.totalAllocation) : "—", color: "var(--text)" },
    {
      label: "Unrealized PnL",
      val: kpis.data ? signed(kpis.data.totalPnl, fmtMoney) : "—",
      color: (kpis.data?.totalPnl ?? 0) >= 0 ? "var(--good)" : "var(--bad)",
    },
    {
      label: "Fleet health",
      val: kpis.data ? `${kpis.data.avgHealth}%` : "—",
      color: (kpis.data?.avgHealth ?? 100) >= 85 ? "var(--good)" : "var(--warn)",
    },
    {
      label: "Open alerts",
      val: kpis.data ? String(kpis.data.openIncidents) : "—",
      color: (kpis.data?.openIncidents ?? 0) > 0 ? "var(--bad)" : "var(--good)",
    },
    { label: "No-ops suppressed", val: String(status?.metrics.suppressedNoOps ?? 0), color: "var(--warn)" },
  ];

  return (
    <div className="app" data-mode={mode}>
      <div className="wrap">
        {/* Top bar */}
        <header className="topbar">
          <div className="brand">
            <div className="brand-mark">
              <Mark />
            </div>
            <div>
              <h1>Kvist Mission Control</h1>
              <p>Demo 2 · 4 live queries · write storms · AI agents on CoW branches · commit DVR</p>
            </div>
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
            <span
              className={`sync ${allSynced ? "ok" : ""}`}
              title="positions · kpis · sparkline · incidents — four separate hooks, one commit"
            >
              <span className="sync-dots">
                {hookCommits.map((c, i) => (
                  <i key={i} style={c === null ? { background: "var(--line)" } : undefined} />
                ))}
              </span>
              {allSynced ? `4/4 hooks @ #${positions.commitId}` : "syncing…"}
            </span>
            <div className="segmented" role="group" aria-label="Sector">
              {(["compute", "energy", "orbital"] as const).map((s) => (
                <button key={s} type="button" aria-pressed={sector === s} onClick={() => setSector(s)}>
                  {s}
                </button>
              ))}
            </div>
          </div>
        </header>

        {/* Mode deck — DVR + branch */}
        <section className="deck" aria-label="Commit DVR">
          <div className="deck-row">
            <div className="mode">
              <span className="mode-badge">
                <span className="pulse" />
                {isTimeTraveling ? (replaying ? "Replaying" : "Time travel") : isAgentBranch ? "Agent preview" : "Live"}
              </span>
              <span className="commit-big">
                <small>{isTimeTraveling ? "at" : dev.branch}</small>#
                {isTimeTraveling ? dev.pinnedCommit : (positions.commitId ?? dev.headCommit)}
              </span>
              {clock.data && <span className="meta">NOW() {clock.data.slice(11, 19)} UTC</span>}
              {activeCommit?.isDdl && <span className="ddl-flag">DDL · SCHEMA BOUNDARY</span>}
            </div>
            <div className="deck-actions">
              <button
                type="button"
                className={`btn ${replaying ? "btn-rec" : ""}`}
                disabled={timeline.length < 2}
                onClick={() => setReplaying((r) => !r)}
              >
                {replaying ? "■ Stop" : "▶ Replay history"}
              </button>
              <select
                className="select"
                aria-label="Active branch"
                value={dev.branch}
                onChange={(e) => {
                  setReplaying(false);
                  dev.setBranch(e.target.value);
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
                  <button
                    type="button"
                    className="btn btn-mode"
                    disabled={busy === "fork"}
                    onClick={() =>
                      act("fork", async () => {
                        const cid = dev.pinnedCommit!;
                        setReplaying(false);
                        const name = `fork_c${cid}_${Date.now().toString(36).slice(-3)}`;
                        await dev.forkBranch(name, cid);
                        dev.setBranch(name);
                      })
                    }
                  >
                    Fork from #{dev.pinnedCommit}
                  </button>
                  <button
                    type="button"
                    className="btn btn-go"
                    onClick={() => {
                      setReplaying(false);
                      dev.setTimeTravel(null);
                    }}
                  >
                    Go live
                  </button>
                </>
              )}
              {!isTimeTraveling && isAgentBranch && (
                <button type="button" className="btn" onClick={() => dev.setBranch("main")}>
                  Back to main
                </button>
              )}
            </div>
          </div>

          {timeline.length > 1 && (
            <div className="tape-wrap">
              <div
                className="tape"
                role="slider"
                tabIndex={0}
                aria-label="Commit DVR scrubber"
                aria-valuemin={0}
                aria-valuemax={timeline.length - 1}
                aria-valuenow={selectedIdx}
                aria-valuetext={activeCommit ? `Commit ${activeCommit.commitId}` : undefined}
                onKeyDown={(e) => {
                  if (e.key === "ArrowLeft") jumpTo(Math.max(0, selectedIdx - 1));
                  else if (e.key === "ArrowRight") jumpTo(Math.min(timeline.length - 1, selectedIdx + 1));
                  else if (e.key === "End") jumpTo(timeline.length - 1);
                  else if (e.key === "Home") jumpTo(0);
                  else return;
                  e.preventDefault();
                }}
              >
                {timeline.map((c, idx) => (
                  <button
                    key={c.commitId}
                    type="button"
                    tabIndex={-1}
                    title={`#${c.commitId}${c.isDdl ? " · DDL" : ""} — ${c.message}`}
                    className={idx === selectedIdx ? "sel" : c.isDdl ? "ddl" : idx < selectedIdx ? "seen" : ""}
                    onClick={() => jumpTo(idx)}
                  />
                ))}
              </div>
              <div className="tape-legend">
                <span>#{timeline[0]?.commitId}</span>
                <span className="msg">
                  {activeCommit
                    ? `#${activeCommit.commitId} · ${new Date(activeCommit.timestampMs).toLocaleTimeString()} · ${activeCommit.message || "commit"}`
                    : ""}
                </span>
                <span>#{timeline[timeline.length - 1]?.commitId} head</span>
              </div>
            </div>
          )}
        </section>

        {/* KPIs (query #2) */}
        <div className="kpis">
          {kpiTiles.map((k) => (
            <div key={k.label} className="kpi">
              <div className="kpi-label">{k.label}</div>
              <Flash value={k.val} className="kpi-value" style={{ color: k.color }} />
            </div>
          ))}
        </div>

        <div className="grid">
          <div className="col">
            {/* Chart (query #3) */}
            <section className="panel">
              <div className="panel-head">
                <div className="panel-title">
                  {sector[0]!.toUpperCase() + sector.slice(1)} valuation stream
                  {lastTick && <span className="chart-last">{fmtCompact(lastTick.valueUsd)}</span>}
                </div>
                <span className="tag">
                  ops.sparkline #{sparkline.commitId ?? "—"} · {sparkline.data?.length ?? 0} ticks
                </span>
              </div>
              <ValuationChart ticks={sparkline.data ?? []} />
            </section>

            {/* Positions (query #1) */}
            <section className="panel">
              <div className="panel-head">
                <div className="panel-title">
                  Live positions
                  {positions.isOptimistic && <span className="tag mode">optimistic</span>}
                </div>
                <span className="tag">
                  clearance {positions.data?.clearance ?? "locked"} · ops.positions #{positions.commitId ?? "—"}
                </span>
              </div>

              {isForbidden ? (
                <div className="lock" role="status">
                  <h3>Access revoked live</h3>
                  <p>{positions.error?.message}</p>
                  <button
                    type="button"
                    className="btn btn-go"
                    disabled={busy === "clearance"}
                    onClick={() =>
                      act("clearance", () => postJson("/api/clearance", { sector, grant: true, branch: dev.branch }))
                    }
                  >
                    Restore L5 clearance
                  </button>
                </div>
              ) : (
                <div className="rows">
                  <div className="row row-head" aria-hidden>
                    <span>Asset</span>
                    <span className="hide-sm">Allocation</span>
                    <span className="hide-sm">PnL</span>
                    <span className="hide-sm">Health</span>
                    <span />
                  </div>
                  {(positions.data?.positions ?? []).map((p) => {
                    const c = STATUS_COLOR[p.status];
                    return (
                      <div key={p.id} className="row">
                        <div style={{ minWidth: 0 }}>
                          <div className="asset">{p.asset}</div>
                          <span className="status" style={{ color: c }}>
                            <i /> {p.status}
                          </span>
                        </div>
                        <Flash value={fmtMoney(p.allocationUsd)} className="num hide-sm" style={{ color: "var(--muted)" }} />
                        <Flash
                          value={signed(p.pnlUsd, fmtMoney)}
                          className="num hide-sm"
                          style={{ color: p.pnlUsd >= 0 ? "var(--good)" : "var(--bad)", fontWeight: 600 }}
                        />
                        <div className="health hide-sm">
                          <span className="num" style={{ fontSize: 11 }}>{p.healthPct}%</span>
                          <div className="bar">
                            <div style={{ width: `${p.healthPct}%`, background: c }} />
                          </div>
                        </div>
                        <button
                          type="button"
                          className="btn btn-mode"
                          disabled={isTimeTraveling}
                          title="Optimistic: updates instantly, confirmed when the commit lands"
                          onClick={() => boostAsset.mutate(p.id).catch(() => {})}
                        >
                          Boost
                        </button>
                      </div>
                    );
                  })}
                </div>
              )}
              {enableFullScanTrap && <UnindexedAuditTrap />}
            </section>

            {/* Alerts (query #4) */}
            <section className="panel">
              <div className="panel-head">
                <div className="panel-title">Sector alerts</div>
                <span className="tag">ops.incidents #{incidents.commitId ?? "—"}</span>
              </div>
              <div className="alerts">
                {(incidents.data ?? []).length === 0 && <div className="hint">All quiet.</div>}
                {(incidents.data ?? []).map((inc) => (
                  <div key={inc.id} className={`alert ${inc.resolved ? "ok" : inc.severity}`}>
                    <span className="sev">{inc.resolved ? "✓ OK" : inc.severity.toUpperCase()}</span>
                    <span>{inc.message}</span>
                  </div>
                ))}
              </div>
            </section>
          </div>

          <aside className="col">
            {/* Controls */}
            <section className="panel">
              <div className="panel-head">
                <div className="panel-title">Push it to the limit</div>
              </div>
              <div className="controls">
                <button
                  type="button"
                  className={`big storm ${status?.stormActive ? "on" : ""}`}
                  aria-pressed={!!status?.stormActive}
                  onClick={() => act("storm", () => postJson("/api/storm", { active: !status?.stormActive }))}
                >
                  <span className="ico">{status?.stormActive ? "■" : "⚡"}</span>
                  <span>
                    <strong>{status?.stormActive ? "Stop the write storm" : "Start a write storm"}</strong>
                    <span className="sub">Commits across all 3 sectors + noise on unread columns</span>
                  </span>
                  <span className="rate">
                    <b>{status?.stormActive ? stormRate.toFixed(0) : "—"}</b>
                    commits/s
                  </span>
                </button>

                <button
                  type="button"
                  className="big agent"
                  disabled={busy === "spawn"}
                  onClick={() =>
                    act("spawn", async () => {
                      const run = await postJson<AgentRun>("/api/agent/spawn", { sector });
                      dev.refresh(80);
                      dev.setBranch(run.branch);
                    })
                  }
                >
                  <span className="ico">✦</span>
                  <span>
                    <strong>Spawn an AI optimizer agent</strong>
                    <span className="sub">Forks a CoW branch in µs and switches this UI to watch it work</span>
                  </span>
                  <span />
                </button>

                <div className="pair">
                  <button
                    type="button"
                    className="btn"
                    style={{ padding: "8px 10px" }}
                    disabled={busy === "clearance"}
                    onClick={() =>
                      act("clearance", () =>
                        postJson("/api/clearance", { sector, grant: isForbidden, branch: dev.branch }),
                      )
                    }
                  >
                    {isForbidden ? "Restore clearance" : "Revoke clearance"}
                  </button>
                  <button
                    type="button"
                    className="btn"
                    style={{ padding: "8px 10px", color: "var(--past)", borderColor: "rgba(255,181,71,0.4)" }}
                    disabled={busy === "ddl"}
                    onClick={() =>
                      act("ddl", async () => {
                        await postJson("/api/ddl", {});
                        dev.refresh(80);
                      })
                    }
                  >
                    Run live DDL
                  </button>
                </div>

                <button
                  type="button"
                  className="toggle"
                  aria-pressed={enableFullScanTrap}
                  onClick={() => setEnableFullScanTrap((v) => !v)}
                >
                  <span>
                    <strong style={{ fontSize: 12 }}>Unindexed query</strong>
                    <span className="sub">Subscribe a full-table scan and watch the guardrail fire</span>
                  </span>
                  <span className="sw" aria-hidden />
                </button>
              </div>
            </section>

            {/* Agents */}
            <section className="panel">
              <div className="panel-head">
                <div className="panel-title">Agent branches</div>
                {agents.length > 0 && <span className="tag">{agents.length}</span>}
              </div>
              {agents.length === 0 ? (
                <div className="hint">
                  Spawn an agent to watch it edit a zero-copy branch live — then merge it into{" "}
                  <code>main</code> in one commit.
                </div>
              ) : (
                <div className="agents">
                  {agents.map((a) => {
                    const viewing = dev.branch === a.branch;
                    return (
                      <div key={a.branch} className={`agent-card ${a.status} ${viewing ? "viewing" : ""}`}>
                        <div className="agent-top">
                          <span className="agent-name" title={a.branch}>{a.branch}</span>
                          <span className={`pill ${a.status}`}>{a.status.replace(/_/g, " ")}</span>
                        </div>
                        <div className="steps" aria-label={`${a.stepsDone} of ${a.maxSteps} steps`}>
                          {Array.from({ length: a.maxSteps }, (_, i) => (
                            <i key={i} className={i < a.stepsDone ? "done" : ""} />
                          ))}
                        </div>
                        <div className="agent-actions">
                          <button
                            type="button"
                            className={`btn ${viewing ? "btn-mode" : ""}`}
                            onClick={() => dev.setBranch(viewing ? "main" : a.branch)}
                          >
                            {viewing ? "Back to main" : "Preview live"}
                          </button>
                          {a.status !== "merged" && a.status !== "discarded" && (
                            <button
                              type="button"
                              className="btn btn-go"
                              disabled={busy === `merge:${a.branch}`}
                              onClick={() =>
                                act(`merge:${a.branch}`, async () => {
                                  await postJson("/api/agent/merge", { branch: a.branch });
                                  dev.setBranch("main");
                                  dev.refresh(80);
                                })
                              }
                            >
                              Merge → main
                            </button>
                          )}
                        </div>
                        <div className="agent-log">
                          {a.log.slice(0, 3).map((line, i) => (
                            <div key={i} title={line}>{line}</div>
                          ))}
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
            </section>

            {/* Engine metrics */}
            <section className="panel">
              <div className="panel-head">
                <div className="panel-title">Engine proof</div>
                <span className="tag">@kvist/live</span>
              </div>
              <div className="metrics">
                {[
                  { label: "Storm commits", val: status?.stormCommits ?? 0, color: "var(--live)" },
                  { label: "SQL runs", val: status?.metrics.executions ?? 0, color: "#a5b4fc" },
                  { label: "No-ops", val: status?.metrics.suppressedNoOps ?? 0, color: "var(--warn)" },
                  { label: "Atomic batches", val: status?.metrics.batchesSent ?? 0, color: "var(--good)" },
                  { label: "Shared queries", val: status?.metrics.activeSharedSubscriptions ?? 0, color: "var(--agent)" },
                  { label: "Noise writes", val: status?.stormNoiseCommits ?? 0, color: "var(--muted)" },
                ].map((m) => (
                  <div key={m.label} className="metric">
                    <div className="metric-label">{m.label}</div>
                    <Flash value={m.val} className="metric-value" style={{ color: m.color }} />
                  </div>
                ))}
              </div>
            </section>
          </aside>
        </div>
      </div>

      <KvistDevTools />
    </div>
  );
}

const wsUrl = `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws`;

createRoot(document.getElementById("root")!).render(
  <KvistLiveProvider url={wsUrl}>
    <MissionControlApp />
  </KvistLiveProvider>,
);
