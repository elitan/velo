//! What is going on in a branch: storage, live sessions, query statistics, and slow or failed
//! queries.
//!
//! Everything is looked up by project and branch id, so a caller that may use one project can
//! never see or stop the sessions of another one.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use kvist_core::Result;
use kvist_store::PAGE_SIZE;
use kvist_wire::telemetry::{
    BranchTelemetry, CancelOutcome, DEFAULT_SLOW_QUERY, LogInfo, SessionInfo, SessionState,
    StatementInfo,
};

use crate::client::{ActiveSession, BranchObservability, LogEntry, QueryStatRow, QueryStatsResult};
use crate::manager::{KvistDbManager, store_err};

/// `BranchObservability::commit_count` stops here, to keep reading it cheap.
pub const MAX_COUNTED_COMMITS: usize = 10_000;

struct Entry {
    project_id: String,
    telemetry: Arc<BranchTelemetry>,
}

/// Telemetry of all branches that were opened since this process started.
pub struct BranchTelemetryMap {
    slow: Option<Duration>,
    branches: DashMap<String, Entry>,
}

impl Default for BranchTelemetryMap {
    fn default() -> Self {
        Self::new(Some(DEFAULT_SLOW_QUERY))
    }
}

impl BranchTelemetryMap {
    pub(crate) fn new(slow: Option<Duration>) -> Self {
        Self {
            slow,
            branches: DashMap::new(),
        }
    }

    /// Queries at least this slow are logged.
    pub fn slow_threshold(&self) -> Option<Duration> {
        self.slow
    }

    /// For a new listener. Goes on with the numbers of the last one.
    pub(crate) fn open(&self, project_id: &str, branch_id: &str) -> Arc<BranchTelemetry> {
        let entry = (self.branches.entry(branch_id.to_string())).or_insert_with(|| Entry {
            project_id: project_id.to_string(),
            telemetry: Arc::new(BranchTelemetry::new(self.slow)),
        });
        Arc::clone(&entry.telemetry)
    }

    pub(crate) fn remove_branch(&self, branch_id: &str) {
        self.branches.remove(branch_id);
    }

    pub(crate) fn remove_project(&self, project_id: &str) {
        self.branches.retain(|_, e| e.project_id != project_id);
    }

    /// `None` if the branch was not opened yet, or belongs to another project.
    fn get(&self, project_id: &str, branch_id: &str) -> Option<Arc<BranchTelemetry>> {
        let entry = self.branches.get(branch_id)?;
        (entry.project_id == project_id).then(|| Arc::clone(&entry.telemetry))
    }

    pub fn sessions(&self, project_id: &str, branch_id: &str) -> Vec<ActiveSession> {
        self.get(project_id, branch_id)
            .map(|t| t.sessions().into_iter().map(session).collect())
            .unwrap_or_default()
    }

    /// Most total time first.
    pub fn query_stats(&self, project_id: &str, branch_id: &str) -> QueryStatsResult {
        let Some(t) = self.get(project_id, branch_id) else {
            return QueryStatsResult::default();
        };
        let stats = t.statements();
        QueryStatsResult {
            since: Some(time(stats.since_ms)),
            evicted: stats.evicted as i64,
            queries: stats.statements.into_iter().map(query_stat).collect(),
        }
    }

    /// Returns how many queries were forgotten.
    pub fn reset_query_stats(&self, project_id: &str, branch_id: &str) -> usize {
        self.get(project_id, branch_id)
            .map_or(0, |t| t.reset_statements())
    }

    /// Slow and failed queries, newest first.
    pub fn query_log(&self, project_id: &str, branch_id: &str, limit: usize) -> Vec<LogEntry> {
        let log = self.get(project_id, branch_id).map(|t| t.log());
        let entries = log.unwrap_or_default().into_iter().take(limit);
        entries.map(log_entry).collect()
    }

    /// Cancel the query a session is running. With `query_seq`, only if it is still that one.
    pub fn cancel_query(
        &self,
        project_id: &str,
        branch_id: &str,
        pid: i32,
        query_seq: Option<i64>,
    ) -> CancelOutcome {
        match self.get(project_id, branch_id) {
            Some(t) => t.cancel(pid, query_seq.map(|n| n as u64)),
            None => CancelOutcome::NotFound,
        }
    }

    /// Disconnect a session. `false` if the branch has no such session.
    pub fn terminate_session(&self, project_id: &str, branch_id: &str, pid: i32) -> bool {
        self.get(project_id, branch_id)
            .is_some_and(|t| t.terminate(pid))
    }
}

impl KvistDbManager {
    /// Storage and activity of a branch, without connecting to it.
    pub fn branch_observability(
        &self,
        project_id: &str,
        branch_id: &str,
        branch_slug: &str,
        database: &str,
        max_connections: i64,
    ) -> Result<BranchObservability> {
        let store = self.get_or_open_store(project_id)?;
        let st = store.stats();
        let (commits, head) = store
            .commit_count(branch_slug, MAX_COUNTED_COMMITS)
            .map_err(store_err)?;
        let telemetry = self.telemetry().get(project_id, branch_id);
        let totals = telemetry.as_ref().map(|t| t.totals()).unwrap_or_default();
        let sessions = telemetry.as_ref().map(|t| t.sessions()).unwrap_or_default();

        let count = |f: &dyn Fn(&SessionInfo) -> bool| -> i64 {
            sessions.iter().filter(|s| f(s)).count() as i64
        };
        let bytes = |pages: u64| (pages * PAGE_SIZE as u64) as i64;
        let reads = st.cache_hits + st.cache_misses;
        let hit_ratio = st.cache_hits as f64 / reads.max(1) as f64 * 100.0;
        Ok(BranchObservability {
            database: database.to_string(),
            database_size_bytes: bytes(st.next_page_id),
            free_bytes: bytes(st.free_pages as u64),
            wal_bytes: st.wal_bytes as i64,
            wal_lsn: format!("{:X}/{:X}", st.wal_lsn >> 32, st.wal_lsn & 0xFFFF_FFFF),
            commit_count: commits as i64,
            head_commit: head.id.0 as i64,
            last_commit_at: Some(time(head.timestamp_ms as i64)),
            in_recovery: false,
            active_backends: count(&|s| s.state == SessionState::Active),
            idle_backends: count(&|s| s.state == SessionState::Idle),
            idle_in_transaction_backends: count(&|s| {
                matches!(
                    s.state,
                    SessionState::IdleInTransaction | SessionState::IdleInFailedTransaction
                )
            }),
            waiting_backends: count(&|s| s.waiting_for_lock),
            max_connections,
            cache_hit_ratio: (reads > 0).then_some((hit_ratio * 100.0).round() / 100.0),
            counters_since: telemetry.as_ref().map(|t| time(t.since_ms())),
            xact_commit: totals.commits as i64,
            xact_rollback: totals.rollbacks as i64,
            tup_fetched: totals.rows_returned as i64,
            tup_inserted: totals.rows_inserted as i64,
            tup_updated: totals.rows_updated as i64,
            tup_deleted: totals.rows_deleted as i64,
            errors: totals.errors as i64,
            conflicts: totals.conflicts as i64,
            deadlocks: totals.deadlocks as i64,
            temp_bytes: 0,
            sessions: sessions.into_iter().map(session).collect(),
        })
    }
}

fn time(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

fn query_id(id: u64) -> String {
    format!("{id:016x}")
}

fn session(s: SessionInfo) -> ActiveSession {
    ActiveSession {
        pid: s.pid,
        username: s.user,
        database: s.database,
        state: s.state.as_str().into(),
        application_name: s.application_name,
        client_addr: s.client_addr,
        query: s.query.unwrap_or_default(),
        query_seq: s.query_seq as i64,
        waiting_for_lock: s.waiting_for_lock,
        connected_at: time(s.started_at_ms),
        query_started_at: s.query_started_at_ms.map(time),
        duration_ms: s.state_ms,
        transaction_ms: s.transaction_ms,
    }
}

fn query_stat(s: StatementInfo) -> QueryStatRow {
    QueryStatRow {
        id: query_id(s.id),
        query: s.query,
        database: s.database,
        calls: s.calls as i64,
        errors: s.errors as i64,
        rows: s.rows as i64,
        total_exec_time_ms: s.total_ms,
        mean_exec_time_ms: s.mean_ms,
        p95_exec_time_ms: s.p95_ms,
        max_exec_time_ms: s.max_ms,
        last_seen_at: time(s.last_seen_ms),
    }
}

fn log_entry(e: LogInfo) -> LogEntry {
    let (level, message, sqlstate) = match e.error {
        Some(err) => ("ERROR", err.message, Some(err.sqlstate.to_string())),
        None => ("SLOW", format!("took {:.0} ms", e.duration_ms), None),
    };
    LogEntry {
        id: e.seq as i64,
        timestamp: time(e.at_ms),
        level: level.into(),
        message,
        sqlstate,
        duration_ms: e.duration_ms,
        query: e.query.to_string(),
        query_id: query_id(e.statement_id),
        database: e.database.to_string(),
        username: e.user.to_string(),
        application_name: e.application_name.to_string(),
        pid: e.pid,
    }
}
