/**
 * `<KvistDevTools />` — Floating DevTools bar for Live UI Time-Travel & CoW Branch Preview!
 *
 * Features:
 * - Scrub a slider across KvistDB `CommitId`s and watch your real React app rewind live.
 * - Highlights DDL commits (`ALTER TABLE` / `CREATE TABLE`) so schema boundaries are visible.
 * - 1-click "Branch from #<commit>" forks a zero-copy CoW branch and switches live to it.
 * - Branch dropdown switches all active live queries to any PR / AI-agent branch instantly.
 *
 * Styling is self-contained (scoped `kvdt-` classes). If the host app defines a `--mode`
 * CSS custom property, the accent follows it; time-travel always shows amber.
 */

import { useEffect, useMemo, useState } from "react";
import { useKvistDevState } from "./hooks";

const CSS = `
.kvdt { position: fixed; right: 16px; bottom: 16px; z-index: 99999; color: #e8ecf2;
  font: 12px/1.45 "JetBrains Mono", ui-monospace, SFMono-Regular, Menlo, monospace;
  --kvdt-accent: var(--mode, #4ade80); }
.kvdt.past { --kvdt-accent: #ffb547; }
.kvdt * { box-sizing: border-box; }
.kvdt button, .kvdt select, .kvdt input { font: inherit; color: inherit; }
.kvdt button { cursor: pointer; }
.kvdt button:disabled { cursor: not-allowed; opacity: .45; }
.kvdt :focus-visible { outline: 2px solid var(--kvdt-accent); outline-offset: 2px; }
.kvdt-pill { display: inline-flex; align-items: center; gap: 8px; padding: 7px 12px 7px 10px; border-radius: 999px;
  background: rgba(14,17,22,.92); backdrop-filter: blur(10px); border: 1px solid rgba(255,255,255,.1);
  box-shadow: 0 8px 28px rgba(0,0,0,.45); transition: border-color .2s, transform .1s; }
.kvdt-pill:hover { border-color: var(--kvdt-accent); }
.kvdt-pill:active { transform: translateY(1px); }
.kvdt-dot { width: 7px; height: 7px; border-radius: 99px; background: var(--kvdt-accent); box-shadow: 0 0 8px var(--kvdt-accent); flex: none; }
.kvdt-dot.off { background: #6b7280; box-shadow: none; }
.kvdt-brand { font-weight: 700; letter-spacing: .02em; }
.kvdt-muted { color: #8a94a6; }
.kvdt-panel { width: 400px; max-width: calc(100vw - 32px); border-radius: 14px; padding: 12px;
  background: rgba(14,17,22,.96); backdrop-filter: blur(14px); border: 1px solid rgba(255,255,255,.1);
  box-shadow: 0 18px 48px rgba(0,0,0,.55); animation: kvdt-in .18s ease both; }
.kvdt.past .kvdt-panel { border-color: rgba(255,181,71,.45); }
.kvdt-head { display: flex; align-items: center; justify-content: space-between; margin-bottom: 12px; }
.kvdt-title { display: flex; align-items: center; gap: 8px; font-weight: 700; }
.kvdt-icon { width: 26px; height: 26px; border-radius: 7px; display: grid; place-items: center; border: 1px solid transparent;
  background: transparent; color: #8a94a6; }
.kvdt-icon:hover { background: rgba(255,255,255,.06); color: #e8ecf2; border-color: rgba(255,255,255,.08); }
.kvdt-row { display: flex; align-items: center; gap: 8px; margin-bottom: 12px; }
.kvdt-select { flex: 1; min-width: 0; appearance: none; background: rgba(255,255,255,.04); border: 1px solid rgba(255,255,255,.1);
  border-radius: 7px; padding: 5px 9px; }
.kvdt-label { font-size: 10px; letter-spacing: .1em; text-transform: uppercase; color: #6b7588; }
.kvdt-tape { display: flex; align-items: flex-end; gap: 2px; height: 26px; }
.kvdt-tape button { flex: 1; min-width: 2px; height: 40%; padding: 0; border: 0; border-radius: 2px 2px 1px 1px; background: rgba(255,255,255,.12);
  transition: height .12s, background .12s; }
.kvdt-tape button.seen { background: color-mix(in srgb, var(--kvdt-accent) 45%, transparent); }
.kvdt-tape button.ddl { background: #ffb547; height: 100%; }
.kvdt-tape button.sel { background: #fff; height: 100%; box-shadow: 0 0 8px var(--kvdt-accent); }
.kvdt-tape button:hover { height: 85%; background: var(--kvdt-accent); }
.kvdt-range { width: 100%; margin: 6px 0 2px; accent-color: var(--kvdt-accent); }
.kvdt-ends { display: flex; justify-content: space-between; font-size: 10.5px; color: #6b7588; }
.kvdt-card { margin-top: 10px; padding: 9px 10px; border-radius: 9px; background: rgba(255,255,255,.035); border: 1px solid rgba(255,255,255,.07); }
.kvdt-card-top { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.kvdt-cid { font-weight: 700; font-size: 13px; }
.kvdt-ddl { font-size: 10px; font-weight: 700; color: #ffb547; border: 1px solid rgba(255,181,71,.45); border-radius: 4px; padding: 1px 5px; }
.kvdt-msg { margin-top: 3px; color: #c3cad6; overflow-wrap: anywhere; }
.kvdt-actions { display: flex; align-items: center; gap: 6px; margin-top: 12px; }
.kvdt-btn { border-radius: 7px; padding: 5px 10px; font-weight: 600; border: 1px solid rgba(255,255,255,.12); background: rgba(255,255,255,.05); }
.kvdt-btn:hover:not(:disabled) { background: rgba(255,255,255,.09); }
.kvdt-btn.go { background: #4ade80; border-color: #4ade80; color: #04220f; }
.kvdt-btn.accent { color: var(--kvdt-accent); border-color: color-mix(in srgb, var(--kvdt-accent) 50%, transparent); }
.kvdt-spacer { flex: 1; }
.kvdt-err { margin-top: 8px; color: #ff8a8a; }
.kvdt-empty { color: #6b7588; padding: 10px 0; text-align: center; }
@keyframes kvdt-in { from { opacity: 0; transform: translateY(6px) scale(.98); } to { opacity: 1; transform: none; } }
@media (prefers-reduced-motion: reduce) { .kvdt * { animation: none !important; transition: none !important; } }
`;

export function KvistDevTools() {
  const dev = useKvistDevState();
  const [open, setOpen] = useState(false);
  const [forking, setForking] = useState(false);
  const [forkError, setForkError] = useState<string | null>(null);

  useEffect(() => {
    if (open) dev.refresh(60);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, dev.branch]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open]);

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
  const isOpen = dev.connectionState === "open";

  function select(idx: number) {
    const chosen = timeline[idx];
    if (!chosen) return;
    dev.setTimeTravel(idx === timeline.length - 1 ? null : chosen.commitId);
  }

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
    <div className={`kvdt${isTimeTraveling ? " past" : ""}`}>
      <style>{CSS}</style>
      {!open ? (
        <button
          type="button"
          className="kvdt-pill"
          onClick={() => setOpen(true)}
          aria-label="Open Kvist DevTools"
        >
          <span className={`kvdt-dot${isOpen ? "" : " off"}`} />
          <span className="kvdt-brand">Kvist</span>
          <span className="kvdt-muted">{dev.branch}</span>
          <span>
            {isTimeTraveling ? `⏪ #${dev.pinnedCommit}` : `#${dev.serverCommitId || dev.headCommit}`}
          </span>
        </button>
      ) : (
        <div className="kvdt-panel" role="dialog" aria-label="Kvist DevTools">
          <div className="kvdt-head">
            <div className="kvdt-title">
              <span className={`kvdt-dot${isOpen ? "" : " off"}`} />
              Kvist DevTools
              <span className="kvdt-muted" style={{ fontWeight: 400 }}>
                {dev.connectionState}
              </span>
            </div>
            <div style={{ display: "flex", gap: 2 }}>
              <button type="button" className="kvdt-icon" title="Refresh commits" onClick={() => dev.refresh(60)}>
                ↻
              </button>
              <button type="button" className="kvdt-icon" title="Close (Esc)" onClick={() => setOpen(false)}>
                ✕
              </button>
            </div>
          </div>

          <div className="kvdt-row">
            <label htmlFor="kvist-dt-branch" className="kvdt-label">
              Branch
            </label>
            <select
              id="kvist-dt-branch"
              className="kvdt-select"
              value={dev.branch}
              onChange={(e) => dev.setBranch(e.target.value)}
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
          </div>

          {timeline.length === 0 ? (
            <div className="kvdt-empty">No commits yet.</div>
          ) : (
            <>
              <div className="kvdt-tape" aria-hidden>
                {timeline.map((c, idx) => (
                  <button
                    key={c.commitId}
                    type="button"
                    tabIndex={-1}
                    title={`#${c.commitId}${c.isDdl ? " · DDL" : ""} — ${c.message}`}
                    className={idx === selectedIndex ? "sel" : c.isDdl ? "ddl" : idx < selectedIndex ? "seen" : ""}
                    onClick={() => select(idx)}
                  />
                ))}
              </div>
              <input
                type="range"
                className="kvdt-range"
                aria-label="Time-travel to commit"
                min={0}
                max={Math.max(0, timeline.length - 1)}
                value={selectedIndex}
                onChange={(e) => select(Number(e.target.value))}
              />
              <div className="kvdt-ends">
                <span>#{timeline[0]?.commitId}</span>
                <span>#{timeline[timeline.length - 1]?.commitId} live</span>
              </div>

              {currentCommit && (
                <div className="kvdt-card">
                  <div className="kvdt-card-top">
                    <span className="kvdt-cid">
                      #{currentCommit.commitId}{" "}
                      <span className="kvdt-muted" style={{ fontWeight: 400, fontSize: 11 }}>
                        {new Date(currentCommit.timestampMs).toLocaleTimeString()}
                      </span>
                    </span>
                    {currentCommit.isDdl && <span className="kvdt-ddl">DDL · schema changed</span>}
                  </div>
                  <div className="kvdt-msg">{currentCommit.message || "(commit)"}</div>
                </div>
              )}

              {currentCommit && (
                <div className="kvdt-actions">
                  <button type="button" className="kvdt-btn accent" disabled={forking} onClick={handleFork}>
                    {forking ? "Forking…" : `Branch from #${currentCommit.commitId}`}
                  </button>
                  <span className="kvdt-spacer" />
                  {isTimeTraveling && (
                    <button type="button" className="kvdt-btn go" onClick={() => dev.setTimeTravel(null)}>
                      Go live
                    </button>
                  )}
                </div>
              )}
            </>
          )}
          {forkError && <div className="kvdt-err">{forkError}</div>}
        </div>
      )}
    </div>
  );
}
