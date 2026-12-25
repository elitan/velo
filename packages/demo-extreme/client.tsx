import { useEffect, useMemo, useRef, useState } from "react";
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
  return `${sign}$${Math.abs(n).toLocaleString()}`;
}

function SparklineChart({ ticks, color }: { ticks: Tick[]; color: string }) {
  if (ticks.length < 2) {
    return (
      <div style={{ height: 132, display: "flex", alignItems: "center", justifyContent: "center", color: "#52525b" }}>
        Waiting for ticks…
      </div>
    );
  }
  const w = 540;
  const h = 132;
  const pad = 10;
  const vals = ticks.map((t) => t.valueUsd);
  const min = Math.min(...vals);
  const max = Math.max(...vals);
  const span = Math.max(1, max - min);

  const pts = ticks.map((t, i) => {
    const x = pad + (i / (ticks.length - 1)) * (w - pad * 2);
    const y = h - pad - ((t.valueUsd - min) / span) * (h - pad * 2);
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  });

  const line = `M ${pts.join(" L ")}`;
  const area = `${line} L ${(w - pad).toFixed(1)},${(h - pad).toFixed(1)} L ${pad},${(h - pad).toFixed(1)} Z`;

  return (
    <svg viewBox={`0 0 ${w} ${h}`} style={{ width: "100%", height: 132, display: "block" }}>
      <defs>
        <linearGradient id="kvistSparkGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor={color} stopOpacity="0.35" />
          <stop offset="100%" stopColor={color} stopOpacity="0.0" />
        </linearGradient>
      </defs>
      <path d={area} fill="url(#kvistSparkGrad)" />
      <path d={line} fill="none" stroke={color} strokeWidth="2.5" strokeLinejoin="round" />
      <circle
        cx={pts[pts.length - 1]!.split(",")[0]}
        cy={pts[pts.length - 1]!.split(",")[1]}
        r="4"
        fill={color}
      />
    </svg>
  );
}

/** Optional deliberately unindexed subscriber to trigger KvistDB's real-time full-scan guardrail! */
function UnindexedAuditTrap() {
  const audit = useLiveQuery<{ atRiskAssets: Array<{ id: number; asset: string; healthPct: number }> }>(
    "ops.unindexedAudit",
    null,
  );
  return (
    <div
      style={{
        marginTop: 10,
        padding: "10px 12px",
        borderRadius: 8,
        background: "#2a1b05",
        border: "1px solid #f59e0b",
        fontSize: 12,
      }}
    >
      <div style={{ fontWeight: 700, color: "#fbbf24" }}>
        ⚠ Full-Table-Scan Guardrail Triggered on <code>ops.unindexedAudit</code>
      </div>
      <div style={{ color: "#fde68a", marginTop: 3 }}>
        KvistDB flagged <code>fullTableScans: [&quot;positions&quot;]</code> —{" "}
        {audit.data?.atRiskAssets.length ?? 0} assets below 80% health (scans all sectors on every
        write!).
      </div>
    </div>
  );
}

function MissionControlApp() {
  const [sector, setSector] = useState<Sector>("compute");
  const [enableFullScanTrap, setEnableFullScanTrap] = useState(false);
  const [replaying, setReplaying] = useState(false);
  const [status, setStatus] = useState<StatusPayload | null>(null);
  const replayTimer = useRef<ReturnType<typeof setInterval> | null>(null);

  // 4 independent React hooks sharing ONE WebSocket — advancing atomically on the EXACT same CommitId!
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
        if (alive && res.ok) setStatus((await res.json()) as StatusPayload);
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

  // Commit-aware optimistic boost mutation!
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
                ? {
                    ...p,
                    healthPct: Math.min(99, p.healthPct + 12),
                    pnlUsd: p.pnlUsd + 4500,
                    status: "optimized",
                  }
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

  // DVR Replay History Player — scrubs KvistDB CommitIds automatically like a video!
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

  const isTimeTraveling = dev.pinnedCommit !== null;
  const isAgentBranch = dev.branch.startsWith("agent_");
  const isForbidden = positions.status === "error" && positions.error?.code === "FORBIDDEN";
  const allSynced =
    positions.commitId !== null &&
    positions.commitId === kpis.commitId &&
    kpis.commitId === sparkline.commitId &&
    sparkline.commitId === incidents.commitId;

  const activeCommitObj = timeline[selectedIdx];
  const latestAgents = status?.agents ?? [];

  return (
    <div style={{ maxWidth: 1320, margin: "0 auto", padding: "22px 20px 96px" }}>
      {/* Top Command Header */}
      <header
        style={{
          display: "flex",
          flexWrap: "wrap",
          alignItems: "center",
          justifyContent: "space-between",
          gap: 12,
          marginBottom: 16,
        }}
      >
        <div>
          <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
            <span
              style={{
                width: 10,
                height: 10,
                borderRadius: 99,
                background: isTimeTraveling ? "#f59e0b" : isAgentBranch ? "#a855f7" : "#22c55e",
                boxShadow: `0 0 14px ${
                  isTimeTraveling ? "#f59e0b" : isAgentBranch ? "#a855f7" : "#22c55e"
                }`,
              }}
            />
            <h1 style={{ fontSize: 22, fontWeight: 700, letterSpacing: "-0.02em" }}>
              Kvist Mission Control
            </h1>
            <span
              style={{
                fontSize: 11,
                fontFamily: "ui-monospace, monospace",
                background: "#18181b",
                border: "1px solid #3f3f46",
                color: "#c084fc",
                padding: "3px 9px",
                borderRadius: 99,
              }}
            >
              Demo 2 · Extreme Multi-Agent War Room
            </span>
            {allSynced && (
              <span
                style={{
                  fontSize: 11,
                  fontFamily: "ui-monospace, monospace",
                  background: "#052e16",
                  border: "1px solid #16a34a",
                  color: "#86efac",
                  padding: "3px 8px",
                  borderRadius: 99,
                }}
              >
                4/4 Hooks Atomic @ #{positions.commitId}
              </span>
            )}
          </div>
          <p style={{ color: "#a1a1aa", fontSize: 12, marginTop: 4 }}>
            4 live Kysely queries on 1 WebSocket · Write-Storm ReadSet Isolation · SHA-256 No-Op
            Suppression · Autonomous AI Agent CoW Branches · Live Commit DVR Replay
          </p>
        </div>

        {/* Sector Switcher */}
        <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
          {(["compute", "energy", "orbital"] as const).map((s) => (
            <button
              key={s}
              type="button"
              onClick={() => setSector(s)}
              style={{
                padding: "7px 14px",
                borderRadius: 8,
                border: `1px solid ${sector === s ? "#38bdf8" : "#27272a"}`,
                background: sector === s ? "#0c2438" : "#111218",
                color: sector === s ? "#7dd3fc" : "#a1a1aa",
                fontWeight: 600,
                fontSize: 12,
                textTransform: "uppercase",
                letterSpacing: "0.05em",
                cursor: "pointer",
              }}
            >
              {s}
            </button>
          ))}
        </div>
      </header>

      {/* Live DVR Time-Travel & Branch Control Deck */}
      <section
        style={{
          background: isTimeTraveling ? "#251506" : isAgentBranch ? "#1d102c" : "#0e1016",
          border: `1px solid ${
            isTimeTraveling ? "#f59e0b" : isAgentBranch ? "#a855f7" : "#232634"
          }`,
          borderRadius: 12,
          padding: "12px 16px",
          marginBottom: 16,
        }}
      >
        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 10,
            marginBottom: 8,
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
            <strong style={{ fontSize: 13 }}>
              {isTimeTraveling
                ? `⏪ DVR TIME-TRAVEL · Commit #${dev.pinnedCommit}`
                : isAgentBranch
                  ? `🤖 LIVE PREVIEW ON AI AGENT BRANCH "${dev.branch}"`
                  : `● LIVE STREAM · Branch "${dev.branch}" · Commit #${positions.commitId ?? dev.headCommit}`}
            </strong>
            {clock.data && (
              <code style={{ fontSize: 11, color: "#94a3b8" }}>
                NOW()={clock.data.slice(0, 19).replace("T", " ")} UTC
              </code>
            )}
            {activeCommitObj?.isDdl && (
              <span
                style={{
                  fontSize: 11,
                  background: "#451a03",
                  border: "1px solid #f59e0b",
                  color: "#fde68a",
                  padding: "2px 7px",
                  borderRadius: 6,
                  fontWeight: 600,
                }}
              >
                ⚠ DDL SCHEMA BOUNDARY
              </span>
            )}
          </div>

          <div style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
            <button
              type="button"
              onClick={() => setReplaying((r) => !r)}
              style={{
                background: replaying ? "#dc2626" : "#1e293b",
                border: "1px solid #475569",
                color: "#f8fafc",
                borderRadius: 6,
                padding: "4px 10px",
                fontSize: 12,
                fontWeight: 600,
                cursor: "pointer",
              }}
            >
              {replaying ? "⏹ Stop Replay" : "▶ Replay History"}
            </button>

            <select
              aria-label="Active branch"
              value={dev.branch}
              onChange={(e) => {
                setReplaying(false);
                dev.setBranch(e.target.value);
              }}
              style={{
                background: "#111218",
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
                    {b.name} (#{b.headCommit})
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
                  }}
                  style={{
                    background: "#27272a",
                    border: "1px solid #f59e0b",
                    color: "#fde68a",
                    borderRadius: 6,
                    padding: "4px 9px",
                    fontSize: 12,
                    fontWeight: 600,
                    cursor: "pointer",
                  }}
                >
                  Fork from #{dev.pinnedCommit}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setReplaying(false);
                    dev.setTimeTravel(null);
                  }}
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
                  Go Live
                </button>
              </>
            )}
          </div>
        </div>

        {/* Interactive Commit Timeline with DDL Markers */}
        {timeline.length > 1 && (
          <div>
            <input
              type="range"
              aria-label="Commit DVR scrubber"
              min={0}
              max={timeline.length - 1}
              value={selectedIdx}
              onChange={(e) => {
                setReplaying(false);
                const idx = Number(e.target.value);
                const c = timeline[idx];
                if (!c) return;
                if (idx === timeline.length - 1) dev.setTimeTravel(null);
                else dev.setTimeTravel(c.commitId);
              }}
              style={{ width: "100%", accentColor: isTimeTraveling ? "#f59e0b" : "#38bdf8" }}
            />
            <div style={{ display: "flex", gap: 3, marginTop: 3, overflow: "hidden" }}>
              {timeline.map((c, idx) => (
                <button
                  key={c.commitId}
                  type="button"
                  title={`#${c.commitId}${c.isDdl ? " (DDL)" : ""} — ${c.message}`}
                  onClick={() => {
                    setReplaying(false);
                    if (idx === timeline.length - 1) dev.setTimeTravel(null);
                    else dev.setTimeTravel(c.commitId);
                  }}
                  style={{
                    flex: 1,
                    height: 6,
                    border: "none",
                    borderRadius: 2,
                    cursor: "pointer",
                    background:
                      idx === selectedIdx
                        ? "#38bdf8"
                        : c.isDdl
                          ? "#f59e0b"
                          : "#27272a",
                  }}
                />
              ))}
            </div>
          </div>
        )}
      </section>

      {/* Atomic KPI Strip (Query #2) */}
      <div
        style={{
          display: "grid",
          gridTemplateColumns: "repeat(5, minmax(0, 1fr))",
          gap: 10,
          marginBottom: 16,
        }}
      >
        {[
          {
            label: "Sector Exposure",
            val: kpis.data ? fmtMoney(kpis.data.totalAllocation) : "—",
            color: "#f8fafc",
          },
          {
            label: "Unrealized PnL",
            val: kpis.data
              ? `${kpis.data.totalPnl >= 0 ? "+" : ""}${fmtMoney(kpis.data.totalPnl)}`
              : "—",
            color: (kpis.data?.totalPnl ?? 0) >= 0 ? "#4ade80" : "#f87171",
          },
          {
            label: "Fleet Health",
            val: kpis.data ? `${kpis.data.avgHealth}%` : "—",
            color: (kpis.data?.avgHealth ?? 100) >= 85 ? "#4ade80" : "#fbbf24",
          },
          {
            label: "Open Alerts",
            val: kpis.data ? String(kpis.data.openIncidents) : "—",
            color: (kpis.data?.openIncidents ?? 0) > 0 ? "#f87171" : "#4ade80",
          },
          {
            label: "No-Ops Suppressed",
            val: String(status?.metrics.suppressedNoOps ?? 0),
            color: "#fbbf24",
          },
        ].map((k) => (
          <div
            key={k.label}
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 10,
              padding: "12px 14px",
            }}
          >
            <div style={{ fontSize: 11, color: "#94a3b8", textTransform: "uppercase" }}>
              {k.label}
            </div>
            <div
              style={{
                fontSize: 21,
                fontWeight: 700,
                fontFamily: "ui-monospace, monospace",
                color: k.color,
                marginTop: 4,
              }}
            >
              {k.val}
            </div>
          </div>
        ))}
      </div>

      {/* Main 3-Panel Grid */}
      <div style={{ display: "grid", gridTemplateColumns: "1.45fr 1fr", gap: 16 }}>
        {/* Left Column: Sparkline + Live Position Grid + Incidents */}
        <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
          {/* Live SVG Sparkline (Query #3) */}
          <section
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <div
              style={{
                display: "flex",
                justifyContent: "space-between",
                alignItems: "center",
                marginBottom: 6,
              }}
            >
              <strong style={{ fontSize: 14 }}>
                {sector.toUpperCase()} Real-Time Valuation Stream
              </strong>
              <code style={{ fontSize: 11, color: "#94a3b8" }}>
                ops.sparkline @ #{sparkline.commitId ?? "—"} · {sparkline.data?.length ?? 0} ticks
              </code>
            </div>
            <SparklineChart
              ticks={sparkline.data ?? []}
              color={isTimeTraveling ? "#f59e0b" : isAgentBranch ? "#c084fc" : "#38bdf8"}
            />
          </section>

          {/* Live Positions Table (Query #1) */}
          <section
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <div
              style={{
                display: "flex",
                justifyContent: "space-between",
                alignItems: "center",
                marginBottom: 12,
              }}
            >
              <strong style={{ fontSize: 14 }}>
                Live Positions {positions.isOptimistic && <span style={{ color: "#38bdf8", fontSize: 11 }}>(optimistic…)</span>}
              </strong>
              <code style={{ fontSize: 11, color: "#94a3b8" }}>
                clearance={positions.data?.clearance ?? "LOCKED"} · ops.positions @ #
                {positions.commitId ?? "—"}
              </code>
            </div>

            {isForbidden ? (
              <div
                style={{
                  padding: 26,
                  borderRadius: 10,
                  background: "#2a0e12",
                  border: "1px solid #ef4444",
                  textAlign: "center",
                }}
              >
                <div style={{ fontSize: 24, marginBottom: 6 }}>🛡️ ACCESS REVOKED LIVE</div>
                <div style={{ color: "#fca5a5", fontWeight: 600 }}>{positions.error?.message}</div>
                <button
                  type="button"
                  onClick={() => postJson("/api/clearance", { sector, grant: true, branch: dev.branch })}
                  style={{
                    marginTop: 12,
                    background: "#22c55e",
                    color: "#052e16",
                    border: "none",
                    borderRadius: 8,
                    padding: "8px 14px",
                    fontWeight: 700,
                    cursor: "pointer",
                  }}
                >
                  Restore L5 Clearance
                </button>
              </div>
            ) : (
              <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
                {(positions.data?.positions ?? []).map((p) => {
                  const statusColor =
                    p.status === "critical"
                      ? "#ef4444"
                      : p.status === "warning"
                        ? "#f59e0b"
                        : p.status === "optimized"
                          ? "#a855f7"
                          : "#22c55e";
                  return (
                    <div
                      key={p.id}
                      style={{
                        display: "grid",
                        gridTemplateColumns: "1.6fr 1fr 1fr 0.9fr auto",
                        alignItems: "center",
                        gap: 10,
                        padding: "10px 12px",
                        borderRadius: 8,
                        background: "#141720",
                        border: "1px solid #232634",
                        fontSize: 13,
                      }}
                    >
                      <div>
                        <div style={{ fontWeight: 600 }}>{p.asset}</div>
                        <span
                          style={{
                            fontSize: 10,
                            fontWeight: 700,
                            textTransform: "uppercase",
                            color: statusColor,
                          }}
                        >
                          ● {p.status}
                        </span>
                      </div>
                      <code style={{ color: "#cbd5e1" }}>{fmtMoney(p.allocationUsd)}</code>
                      <code style={{ color: p.pnlUsd >= 0 ? "#4ade80" : "#f87171", fontWeight: 600 }}>
                        {p.pnlUsd >= 0 ? "+" : ""}
                        {fmtMoney(p.pnlUsd)}
                      </code>
                      <div>
                        <div style={{ fontSize: 11, fontFamily: "ui-monospace, monospace" }}>
                          {p.healthPct}%
                        </div>
                        <div style={{ height: 4, background: "#27272a", borderRadius: 99, marginTop: 3 }}>
                          <div
                            style={{
                              width: `${p.healthPct}%`,
                              height: "100%",
                              borderRadius: 99,
                              background: statusColor,
                            }}
                          />
                        </div>
                      </div>
                      <button
                        type="button"
                        disabled={isTimeTraveling}
                        onClick={() => boostAsset.mutate(p.id)}
                        style={{
                          background: "#1e293b",
                          border: "1px solid #334155",
                          color: "#e2e8f0",
                          borderRadius: 6,
                          padding: "5px 9px",
                          fontSize: 11,
                          fontWeight: 600,
                          cursor: isTimeTraveling ? "not-allowed" : "pointer",
                        }}
                      >
                        +Boost
                      </button>
                    </div>
                  );
                })}
              </div>
            )}

            {enableFullScanTrap && <UnindexedAuditTrap />}
          </section>

          {/* Live Incidents (Query #4) */}
          <section
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <div style={{ display: "flex", justifyContent: "space-between", marginBottom: 8 }}>
              <strong style={{ fontSize: 14 }}>Live Sector Alerts</strong>
              <code style={{ fontSize: 11, color: "#94a3b8" }}>
                ops.incidents @ #{incidents.commitId ?? "—"}
              </code>
            </div>
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              {(incidents.data ?? []).map((inc) => (
                <div
                  key={inc.id}
                  style={{
                    fontSize: 12,
                    padding: "7px 10px",
                    borderRadius: 7,
                    background: inc.resolved ? "#0a1c12" : "#1f1215",
                    border: `1px solid ${inc.resolved ? "#166534" : "#7f1d1d"}`,
                    color: inc.resolved ? "#86efac" : "#fca5a5",
                  }}
                >
                  <strong>{inc.resolved ? "✓ RESOLVED" : inc.severity.toUpperCase()}:</strong>{" "}
                  {inc.message}
                </div>
              ))}
            </div>
          </section>
        </div>

        {/* Right Column: Stress Storm, AI Agent CoW Branches, Guardrails & Engine Telemetry */}
        <aside style={{ display: "flex", flexDirection: "column", gap: 16 }}>
          {/* Stress Controls */}
          <section
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <h3 style={{ fontSize: 14, fontWeight: 700, marginBottom: 10 }}>
              Push KvistDB to the Limit
            </h3>
            <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
              <button
                type="button"
                onClick={() => postJson("/api/storm", { active: !status?.stormActive })}
                style={{
                  padding: "11px 14px",
                  borderRadius: 8,
                  border: `1px solid ${status?.stormActive ? "#ef4444" : "#2563eb"}`,
                  background: status?.stormActive ? "#450a0a" : "#172554",
                  color: "#fff",
                  fontWeight: 700,
                  fontSize: 13,
                  cursor: "pointer",
                  textAlign: "left",
                }}
              >
                {status?.stormActive
                  ? "⏹ Stop Multi-Sector Write Storm"
                  : "⚡ Launch Multi-Sector Write Storm + Noise"}
                <div style={{ fontSize: 11, fontWeight: 400, opacity: 0.85, marginTop: 2 }}>
                  Fires continuous commits across all 3 sectors + unselected-column checksums!
                </div>
              </button>

              <button
                type="button"
                onClick={async () => {
                  const run = await postJson<AgentRun>("/api/agent/spawn", { sector });
                  dev.refresh(80);
                  dev.setBranch(run.branch);
                }}
                style={{
                  padding: "11px 14px",
                  borderRadius: 8,
                  border: "1px solid #9333ea",
                  background: "#2e1065",
                  color: "#f3e8ff",
                  fontWeight: 700,
                  fontSize: 13,
                  cursor: "pointer",
                  textAlign: "left",
                }}
              >
                🤖 Spawn AI Optimizer Agent on Instant CoW Branch
                <div style={{ fontSize: 11, fontWeight: 400, opacity: 0.85, marginTop: 2 }}>
                  Forks a 64-byte CoW branch in µs, switches your live UI to it, and optimizes live!
                </div>
              </button>

              <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 8 }}>
                <button
                  type="button"
                  onClick={() =>
                    postJson("/api/clearance", { sector, grant: isForbidden, branch: dev.branch })
                  }
                  style={{
                    padding: "9px 10px",
                    borderRadius: 8,
                    border: "1px solid #3f3f46",
                    background: "#141720",
                    color: "#f4f4f5",
                    fontWeight: 600,
                    fontSize: 12,
                    cursor: "pointer",
                  }}
                >
                  {isForbidden ? "🛡️ Restore Clearance" : "🔒 Revoke Clearance"}
                </button>

                <button
                  type="button"
                  onClick={async () => {
                    await postJson("/api/ddl", {});
                    dev.refresh(80);
                  }}
                  style={{
                    padding: "9px 10px",
                    borderRadius: 8,
                    border: "1px solid #d97706",
                    background: "#291807",
                    color: "#fde68a",
                    fontWeight: 600,
                    fontSize: 12,
                    cursor: "pointer",
                  }}
                >
                  ⚠ Run Live DDL (ALTER)
                </button>
              </div>

              <button
                type="button"
                onClick={() => setEnableFullScanTrap((v) => !v)}
                style={{
                  padding: "8px 10px",
                  borderRadius: 8,
                  border: `1px solid ${enableFullScanTrap ? "#f59e0b" : "#3f3f46"}`,
                  background: "#141720",
                  color: enableFullScanTrap ? "#fbbf24" : "#a1a1aa",
                  fontWeight: 600,
                  fontSize: 12,
                  cursor: "pointer",
                }}
              >
                {enableFullScanTrap
                  ? "Disable Unindexed Full-Scan Query"
                  : "Trigger Unindexed Full-Table-Scan Warning"}
              </button>
            </div>
          </section>

          {/* AI Agent Branches Panel */}
          <section
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <h3 style={{ fontSize: 14, fontWeight: 700, marginBottom: 8 }}>
              Speculative AI Agent CoW Branches
            </h3>
            {latestAgents.length === 0 ? (
              <p style={{ fontSize: 12, color: "#71717a" }}>
                Click &quot;Spawn AI Optimizer Agent&quot; above to watch an autonomous agent edit a
                zero-copy branch live before merging into <code>main</code>.
              </p>
            ) : (
              <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
                {latestAgents.map((a) => (
                  <div
                    key={a.branch}
                    style={{
                      background: "#141720",
                      border: `1px solid ${dev.branch === a.branch ? "#a855f7" : "#27272a"}`,
                      borderRadius: 8,
                      padding: 10,
                    }}
                  >
                    <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 6 }}>
                      <code style={{ fontSize: 12, color: "#e9d5ff", fontWeight: 700 }}>
                        {a.branch}
                      </code>
                      <span style={{ fontSize: 11, color: "#a1a1aa" }}>
                        {a.status} ({a.stepsDone}/{a.maxSteps})
                      </span>
                    </div>
                    <div style={{ display: "flex", gap: 6, marginTop: 8 }}>
                      <button
                        type="button"
                        onClick={() => dev.setBranch(dev.branch === a.branch ? "main" : a.branch)}
                        style={{
                          flex: 1,
                          background: dev.branch === a.branch ? "#581c87" : "#27272a",
                          border: "1px solid #7e22ce",
                          color: "#fff",
                          borderRadius: 6,
                          padding: "5px 8px",
                          fontSize: 11,
                          fontWeight: 600,
                          cursor: "pointer",
                        }}
                      >
                        {dev.branch === a.branch ? "Switch Back to main" : "Preview Branch Live"}
                      </button>
                      {a.status !== "merged" && (
                        <button
                          type="button"
                          onClick={async () => {
                            await postJson("/api/agent/merge", { branch: a.branch });
                            dev.setBranch("main");
                            dev.refresh(80);
                          }}
                          style={{
                            background: "#16a34a",
                            border: "none",
                            color: "#fff",
                            borderRadius: 6,
                            padding: "5px 10px",
                            fontSize: 11,
                            fontWeight: 700,
                            cursor: "pointer",
                          }}
                        >
                          Merge → main
                        </button>
                      )}
                    </div>
                    <div
                      style={{
                        marginTop: 8,
                        fontFamily: "ui-monospace, monospace",
                        fontSize: 10,
                        color: "#94a3b8",
                        maxHeight: 74,
                        overflow: "auto",
                      }}
                    >
                      {a.log.slice(0, 4).map((line, i) => (
                        <div key={i}>{line}</div>
                      ))}
                    </div>
                  </div>
                ))}
              </div>
            )}
          </section>

          {/* Engine Telemetry */}
          <section
            style={{
              background: "#0e1016",
              border: "1px solid #232634",
              borderRadius: 12,
              padding: 16,
            }}
          >
            <h3 style={{ fontSize: 14, fontWeight: 700, marginBottom: 10 }}>
              Reactive Engine Proof Metrics
            </h3>
            <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 8 }}>
              {[
                { label: "Total Storm Commits", val: status?.stormCommits ?? 0, color: "#38bdf8" },
                { label: "SQL Re-Executions", val: status?.metrics.executions ?? 0, color: "#818cf8" },
                { label: "No-Ops Suppressed", val: status?.metrics.suppressedNoOps ?? 0, color: "#fbbf24" },
                { label: "Atomic WS Batches", val: status?.metrics.batchesSent ?? 0, color: "#4ade80" },
                { label: "Shared ReadSets", val: status?.metrics.activeSharedSubscriptions ?? 0, color: "#c084fc" },
                { label: "Noise Writes Sent", val: status?.stormNoiseCommits ?? 0, color: "#94a3b8" },
              ].map((m) => (
                <div
                  key={m.label}
                  style={{
                    background: "#141720",
                    border: "1px solid #232634",
                    borderRadius: 8,
                    padding: "8px 10px",
                  }}
                >
                  <div style={{ fontSize: 10, color: "#94a3b8", textTransform: "uppercase" }}>
                    {m.label}
                  </div>
                  <div
                    style={{
                      fontSize: 18,
                      fontWeight: 700,
                      fontFamily: "ui-monospace, monospace",
                      color: m.color,
                      marginTop: 2,
                    }}
                  >
                    {m.val}
                  </div>
                </div>
              ))}
            </div>
          </section>
        </aside>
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
