/**
 * `<KvistDevTools />` — Floating DevTools bar for Live UI Time-Travel & CoW Branch Preview!
 *
 * Features:
 * - Scrub a slider across KvistDB `CommitId`s and watch your real React app rewind live.
 * - Highlights DDL commits (`ALTER TABLE` / `CREATE TABLE`) so schema boundaries are visible.
 * - 1-click "Branch from #<commit>" forks a zero-copy CoW branch and switches live to it.
 * - Branch dropdown switches all active live queries to any PR / AI-agent branch instantly.
 */

import { useEffect, useMemo, useState } from "react";
import { useKvistDevState } from "./hooks";

export function KvistDevTools() {
  const dev = useKvistDevState();
  const [open, setOpen] = useState(false);
  const [forking, setForking] = useState(false);
  const [forkError, setForkError] = useState<string | null>(null);

  useEffect(() => {
    if (open) dev.refresh(60);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, dev.branch]);

  // Oldest -> newest for intuitive left-to-right scrubbing
  const timeline = useMemo(() => [...dev.commits].reverse(), [dev.commits]);
  const selectedIndex = useMemo(() => {
    if (timeline.length === 0) return 0;
    if (dev.pinnedCommit === null) return timeline.length - 1;
    const idx = timeline.findIndex((c) => c.commitId === dev.pinnedCommit);
    return idx === -1 ? timeline.length - 1 : idx;
  }, [timeline, dev.pinnedCommit]);

  const currentCommit = timeline[selectedIndex];
  const isTimeTraveling = dev.pinnedCommit !== null;

  async function handleFork() {
    if (!currentCommit) return;
    setForking(true);
    setForkError(null);
    try {
      const name = `debug_c${currentCommit.commitId}_${Date.now().toString(36).slice(-4)}`;
      await dev.forkBranch(name, currentCommit.commitId);
      dev.setBranch(name);
    } catch (err) {
      setForkError(err instanceof Error ? err.message : String(err));
    } finally {
      setForking(false);
    }
  }

  return (
    <div
      style={{
        position: "fixed",
        right: 16,
        bottom: 16,
        zIndex: 99999,
        fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
        fontSize: 12,
        color: "#f4f4f5",
      }}
    >
      {!open ? (
        <button
          type="button"
          onClick={() => setOpen(true)}
          style={{
            background: isTimeTraveling ? "#7c2d12" : "#18181b",
            border: `1px solid ${isTimeTraveling ? "#fb923c" : "#3f3f46"}`,
            color: "#fafafa",
            borderRadius: 999,
            padding: "6px 12px",
            cursor: "pointer",
            boxShadow: "0 6px 20px rgba(0,0,0,0.35)",
          }}
        >
          {isTimeTraveling
            ? `Kvist ⏪ #${dev.pinnedCommit} (${dev.branch})`
            : `Kvist ● ${dev.branch} #${dev.serverCommitId || dev.headCommit}`}
        </button>
      ) : (
        <div
          style={{
            width: 420,
            background: "#18181b",
            border: "1px solid #3f3f46",
            borderRadius: 10,
            padding: 12,
            boxShadow: "0 12px 32px rgba(0,0,0,0.45)",
          }}
        >
          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", marginBottom: 10 }}>
            <strong>Kvist Reactive DevTools</strong>
            <div style={{ display: "flex", gap: 6 }}>
              <button
                type="button"
                onClick={() => dev.refresh(60)}
                style={{ background: "#27272a", border: "1px solid #3f3f46", color: "#e4e4e7", borderRadius: 4, padding: "2px 6px", cursor: "pointer" }}
              >
                ↻
              </button>
              <button
                type="button"
                onClick={() => setOpen(false)}
                style={{ background: "#27272a", border: "1px solid #3f3f46", color: "#e4e4e7", borderRadius: 4, padding: "2px 6px", cursor: "pointer" }}
              >
                ✕
              </button>
            </div>
          </div>

          <div style={{ display: "flex", alignItems: "center", gap: 8, marginBottom: 10 }}>
            <label htmlFor="kvist-dt-branch" style={{ color: "#a1a1aa" }}>
              Branch:
            </label>
            <select
              id="kvist-dt-branch"
              value={dev.branch}
              onChange={(e) => dev.setBranch(e.target.value)}
              style={{
                flex: 1,
                background: "#27272a",
                border: "1px solid #3f3f46",
                color: "#fafafa",
                borderRadius: 4,
                padding: "3px 6px",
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
              <button
                type="button"
                onClick={() => dev.setTimeTravel(null)}
                style={{
                  background: "#16a34a",
                  border: "none",
                  color: "#fff",
                  borderRadius: 4,
                  padding: "4px 8px",
                  cursor: "pointer",
                  fontWeight: 600,
                }}
              >
                Go Live
              </button>
            )}
          </div>

          {timeline.length > 0 && (
            <div style={{ marginBottom: 8 }}>
              <input
                type="range"
                min={0}
                max={Math.max(0, timeline.length - 1)}
                value={selectedIndex}
                onChange={(e) => {
                  const idx = Number(e.target.value);
                  const chosen = timeline[idx];
                  if (!chosen) return;
                  if (idx === timeline.length - 1) {
                    dev.setTimeTravel(null);
                  } else {
                    dev.setTimeTravel(chosen.commitId);
                  }
                }}
                style={{ width: "100%" }}
              />
              <div style={{ display: "flex", justifyContent: "space-between", color: "#a1a1aa", fontSize: 11 }}>
                <span>#{timeline[0]?.commitId}</span>
                <span>
                  {currentCommit
                    ? `#${currentCommit.commitId} · ${new Date(currentCommit.timestampMs).toLocaleTimeString()}${currentCommit.isDdl ? " · ⚠ DDL" : ""}`
                    : ""}
                </span>
                <span>Live #{timeline[timeline.length - 1]?.commitId}</span>
              </div>
              {currentCommit && (
                <div style={{ marginTop: 4, color: "#d4d4d8", fontSize: 11 }}>
                  {currentCommit.message || "(commit)"}
                  {currentCommit.isDdl ? " — Schema changed at this commit" : ""}
                </div>
              )}
            </div>
          )}

          {currentCommit && (
            <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
              <button
                type="button"
                disabled={forking}
                onClick={handleFork}
                style={{
                  background: "#27272a",
                  border: "1px solid #52525b",
                  color: "#fafafa",
                  borderRadius: 4,
                  padding: "4px 8px",
                  cursor: "pointer",
                }}
              >
                {forking ? "Forking..." : `Branch from #${currentCommit.commitId}`}
              </button>
              <span style={{ color: "#71717a", fontSize: 11 }}>{dev.connectionState}</span>
            </div>
          )}
          {forkError && <div style={{ color: "#f87171", marginTop: 6 }}>{forkError}</div>}
        </div>
      )}
    </div>
  );
}
