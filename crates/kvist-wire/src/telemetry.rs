//! What the clients of one branch are doing: live sessions, query statistics, and a short log of
//! slow and failed queries.
//!
//! Everything is kept in memory and bounded. A statement that was prepared once only touches
//! atomics of its own [`StatementStats`] and the uncontended lock of its own session, so clients
//! do not wait for each other here. No query text or message is stored before it went through
//! [`crate::fingerprint`].

use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kvist_sql::ast::Statement;
use kvist_sql::{Interrupt, Session, SqlError, SqlResult};
use tokio::sync::Notify;

use crate::fingerprint::{normalize, normalize_all, normalize_broken, redact_message};

/// Different queries with statistics of their own, per branch.
pub const MAX_STATEMENTS: usize = 256;
/// Entries in the log of slow and failed queries, per branch.
pub const MAX_LOG_ENTRIES: usize = 256;
/// Queries are forgotten in batches, so that a full table does not make every new query pay.
const EVICT_AT_ONCE: usize = 16;
/// PostgreSQL's limit for names.
const MAX_NAME_LEN: usize = 63;

pub const DEFAULT_SLOW_QUERY: Duration = Duration::from_millis(250);

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

/// Names come from clients: keep them short and printable.
fn clean_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_LEN)
        .collect()
}

/// What a finished statement did, from its command tag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Affected {
    kind: AffectedKind,
    rows: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AffectedKind {
    Returned,
    Inserted,
    Updated,
    Deleted,
    RolledBack,
    #[default]
    Other,
}

impl Affected {
    /// `INSERT 0 3`, `SELECT 5`, `ROLLBACK`
    pub fn from_tag(tag: &str) -> Self {
        let kind = match tag.split(' ').next().unwrap_or_default() {
            "SELECT" => AffectedKind::Returned,
            "INSERT" | "COPY" => AffectedKind::Inserted,
            "UPDATE" => AffectedKind::Updated,
            "DELETE" => AffectedKind::Deleted,
            "ROLLBACK" => AffectedKind::RolledBack,
            _ => AffectedKind::Other,
        };
        let rows = tag.rsplit(' ').next().and_then(|n| n.parse().ok());
        Self {
            kind,
            rows: rows.unwrap_or(0),
        }
    }

    pub const fn returned(rows: u64) -> Self {
        Self {
            kind: AffectedKind::Returned,
            rows,
        }
    }
}

/// Durations in buckets that are at most 1/8 wide, from 1 µs to over 2 hours.
struct Histogram([AtomicU32; Self::BUCKETS]);

impl Histogram {
    const BUCKETS: usize = 256;

    fn new() -> Self {
        Self([const { AtomicU32::new(0) }; Self::BUCKETS])
    }

    fn bucket(ns: u64) -> usize {
        let v = ns >> 10;
        if v < 8 {
            return v as usize;
        }
        let octave = 63 - v.leading_zeros() as usize;
        let eighth = (v >> (octave - 3)) as usize & 7;
        ((octave - 2) * 8 + eighth).min(Self::BUCKETS - 1)
    }

    /// Middle of a bucket in nanoseconds.
    fn value(bucket: usize) -> u64 {
        let (low, width) = if bucket < 8 {
            (bucket as u64, 1)
        } else {
            let octave = bucket / 8 + 2;
            let width = 1u64 << (octave - 3);
            ((8 + bucket as u64 % 8) * width, width)
        };
        (low << 10) + (width << 9)
    }

    fn record(&self, ns: u64) {
        self.0[Self::bucket(ns)].fetch_add(1, Relaxed);
    }

    fn quantile(&self, q: f64) -> u64 {
        let counts: Vec<u64> = (self.0.iter().map(|b| b.load(Relaxed).into())).collect();
        let rank = (counts.iter().sum::<u64>() as f64 * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (bucket, n) in counts.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Self::value(bucket);
            }
        }
        0
    }
}

struct StatementStats {
    id: u64,
    text: Arc<str>,
    database: Arc<str>,
    /// No longer in the table: look it up again.
    gone: AtomicBool,
    calls: AtomicU64,
    errors: AtomicU64,
    rows: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    last_seen_ms: AtomicU64,
    durations: Histogram,
}

impl StatementStats {
    fn record(&self, took: Duration, rows: u64, failed: bool, is_new_call: bool) {
        let ns = took.as_nanos() as u64;
        self.rows.fetch_add(rows, Relaxed);
        self.total_ns.fetch_add(ns, Relaxed);
        self.last_seen_ms.store(unix_ms() as u64, Relaxed);
        if is_new_call {
            self.calls.fetch_add(1, Relaxed);
            self.max_ns.fetch_max(ns, Relaxed);
            self.durations.record(ns);
        }
        if failed {
            self.errors.fetch_add(1, Relaxed);
        }
    }

    fn info(&self) -> StatementInfo {
        let ms = |ns: u64| ns as f64 / 1e6;
        let calls = self.calls.load(Relaxed);
        let total = self.total_ns.load(Relaxed);
        let max = self.max_ns.load(Relaxed);
        StatementInfo {
            id: self.id,
            query: self.text.to_string(),
            database: self.database.to_string(),
            calls,
            errors: self.errors.load(Relaxed),
            rows: self.rows.load(Relaxed),
            total_ms: ms(total),
            mean_ms: ms(total) / calls.max(1) as f64,
            p95_ms: ms(self.durations.quantile(0.95).min(max)),
            max_ms: ms(max),
            last_seen_ms: self.last_seen_ms.load(Relaxed) as i64,
        }
    }
}

struct Statements {
    since_ms: i64,
    evicted: u64,
    by_id: HashMap<u64, Arc<StatementStats>>,
}

struct Log {
    next_seq: u64,
    entries: VecDeque<LogInfo>,
}

#[derive(Default)]
struct Counters {
    commits: AtomicU64,
    rollbacks: AtomicU64,
    returned: AtomicU64,
    inserted: AtomicU64,
    updated: AtomicU64,
    deleted: AtomicU64,
    errors: AtomicU64,
    conflicts: AtomicU64,
    deadlocks: AtomicU64,
}

impl Counters {
    fn add_to(&self, total: &mut Totals) {
        total.commits += self.commits.load(Relaxed);
        total.rollbacks += self.rollbacks.load(Relaxed);
        total.rows_returned += self.returned.load(Relaxed);
        total.rows_inserted += self.inserted.load(Relaxed);
        total.rows_updated += self.updated.load(Relaxed);
        total.rows_deleted += self.deleted.load(Relaxed);
        total.errors += self.errors.load(Relaxed);
        total.conflicts += self.conflicts.load(Relaxed);
        total.deadlocks += self.deadlocks.load(Relaxed);
    }
}

#[derive(Default)]
struct Sessions {
    live: HashMap<i32, Arc<SessionEntry>>,
    /// Counters of sessions that ended.
    ended: Totals,
}

/// Counters over all sessions since the branch was first opened by this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub commits: u64,
    pub rollbacks: u64,
    pub rows_returned: u64,
    pub rows_inserted: u64,
    pub rows_updated: u64,
    pub rows_deleted: u64,
    pub errors: u64,
    /// Failed with `40001`: another transaction changed the same rows first.
    pub conflicts: u64,
    pub deadlocks: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Active,
    Idle,
    IdleInTransaction,
    IdleInFailedTransaction,
}

impl SessionState {
    /// The names of `pg_stat_activity`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::IdleInTransaction => "idle in transaction",
            Self::IdleInFailedTransaction => "idle in transaction (aborted)",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub pid: i32,
    pub user: String,
    pub database: String,
    pub application_name: String,
    pub client_addr: Option<String>,
    pub state: SessionState,
    pub waiting_for_lock: bool,
    /// The running query, or the last one. Has no values in it.
    pub query: Option<String>,
    /// Counts the queries of a session, to cancel exactly the one that was shown.
    pub query_seq: u64,
    pub started_at_ms: i64,
    pub query_started_at_ms: Option<i64>,
    pub state_ms: f64,
    pub transaction_ms: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct StatementInfo {
    pub id: u64,
    pub query: String,
    pub database: String,
    pub calls: u64,
    pub errors: u64,
    pub rows: u64,
    pub total_ms: f64,
    pub mean_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub last_seen_ms: i64,
}

#[derive(Clone, Debug)]
pub struct StatementsInfo {
    pub since_ms: i64,
    /// Queries that were dropped to make room, since `since_ms`.
    pub evicted: u64,
    pub statements: Vec<StatementInfo>,
}

#[derive(Clone, Debug)]
pub struct LogInfo {
    pub seq: u64,
    /// When the query ended.
    pub at_ms: i64,
    pub duration_ms: f64,
    pub statement_id: u64,
    pub query: Arc<str>,
    pub database: Arc<str>,
    pub user: Arc<str>,
    pub application_name: Arc<str>,
    pub pid: i32,
    /// `None` for a slow query that worked.
    pub error: Option<LoggedError>,
}

#[derive(Clone, Debug)]
pub struct LoggedError {
    pub sqlstate: &'static str,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    /// It is idle, or already runs another query.
    NotRunning,
    /// No such session on this branch.
    NotFound,
}

/// Telemetry of one branch. Survives restarts of its listener.
pub struct BranchTelemetry {
    slow: Option<Duration>,
    since_ms: i64,
    sessions: Mutex<Sessions>,
    statements: RwLock<Statements>,
    log: Mutex<Log>,
}

impl Default for BranchTelemetry {
    fn default() -> Self {
        Self::new(Some(DEFAULT_SLOW_QUERY))
    }
}

impl BranchTelemetry {
    /// Queries that take at least `slow` are logged. `None` only logs failed ones.
    pub fn new(slow: Option<Duration>) -> Self {
        let since_ms = unix_ms();
        Self {
            slow,
            since_ms,
            sessions: Mutex::default(),
            statements: RwLock::new(Statements {
                since_ms,
                evicted: 0,
                by_id: HashMap::new(),
            }),
            log: Mutex::new(Log {
                next_seq: 1,
                entries: VecDeque::new(),
            }),
        }
    }

    pub fn since_ms(&self) -> i64 {
        self.since_ms
    }

    pub fn slow_threshold(&self) -> Option<Duration> {
        self.slow
    }

    /// Longest connected first.
    pub fn sessions(&self) -> Vec<SessionInfo> {
        let live: Vec<_> = {
            let sessions = self.sessions.lock().unwrap();
            sessions.live.values().cloned().collect()
        };
        let mut out: Vec<_> = live.iter().map(|s| s.info()).collect();
        out.sort_by_key(|s| (s.started_at_ms, s.pid));
        out
    }

    pub fn totals(&self) -> Totals {
        let sessions = self.sessions.lock().unwrap();
        let mut total = sessions.ended;
        for s in sessions.live.values() {
            s.counters.add_to(&mut total);
        }
        total
    }

    /// Most total time first.
    pub fn statements(&self) -> StatementsInfo {
        let (since_ms, evicted, stats) = {
            let table = self.statements.read().unwrap();
            let stats: Vec<_> = table.by_id.values().cloned().collect();
            (table.since_ms, table.evicted, stats)
        };
        let mut statements: Vec<_> = stats.iter().map(|s| s.info()).collect();
        statements.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));
        StatementsInfo {
            since_ms,
            evicted,
            statements,
        }
    }

    /// Forget all query statistics. Returns how many queries there were.
    pub fn reset_statements(&self) -> usize {
        let mut table = self.statements.write().unwrap();
        table.since_ms = unix_ms();
        table.evicted = 0;
        let old = std::mem::take(&mut table.by_id);
        for s in old.values() {
            s.gone.store(true, Relaxed);
        }
        old.len()
    }

    /// Slow and failed queries, newest first.
    pub fn log(&self) -> Vec<LogInfo> {
        self.log
            .lock()
            .unwrap()
            .entries
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    /// Cancel what a session is running. With `query_seq`, only if it is still that query.
    pub fn cancel(&self, pid: i32, query_seq: Option<u64>) -> CancelOutcome {
        let Some(session) = self.session(pid) else {
            return CancelOutcome::NotFound;
        };
        // The next query can't start while this is locked.
        let live = session.live.lock().unwrap();
        let same = query_seq.is_none_or(|seq| seq == live.seq);
        if same && live.state == SessionState::Active && session.interrupt.cancel() {
            CancelOutcome::Cancelled
        } else {
            CancelOutcome::NotRunning
        }
    }

    /// End a session, whatever it is doing. `false` if it is not on this branch.
    pub fn terminate(&self, pid: i32) -> bool {
        let Some(session) = self.session(pid) else {
            return false;
        };
        session.interrupt.terminate();
        session.terminated.notify_one();
        true
    }

    fn session(&self, pid: i32) -> Option<Arc<SessionEntry>> {
        self.sessions.lock().unwrap().live.get(&pid).cloned()
    }

    fn statement(&self, query: &TrackedQuery) -> Arc<StatementStats> {
        if let Some(found) = self.statements.read().unwrap().by_id.get(&query.id) {
            return Arc::clone(found);
        }
        let mut table = self.statements.write().unwrap();
        if let Some(found) = table.by_id.get(&query.id) {
            return Arc::clone(found);
        }
        if table.by_id.len() >= MAX_STATEMENTS {
            let mut oldest: Vec<_> = (table.by_id.values())
                .map(|s| (s.last_seen_ms.load(Relaxed), s.id))
                .collect();
            oldest.select_nth_unstable(EVICT_AT_ONCE - 1);
            for (_, id) in &oldest[..EVICT_AT_ONCE] {
                if let Some(old) = table.by_id.remove(id) {
                    old.gone.store(true, Relaxed);
                }
            }
            table.evicted += EVICT_AT_ONCE as u64;
        }
        let new = Arc::new(StatementStats {
            id: query.id,
            text: Arc::clone(&query.text),
            database: Arc::clone(&query.database),
            gone: AtomicBool::new(false),
            calls: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            rows: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            last_seen_ms: AtomicU64::new(unix_ms() as u64),
            durations: Histogram::new(),
        });
        table.by_id.insert(query.id, Arc::clone(&new));
        new
    }

    fn push_log(&self, mut entry: LogInfo) {
        let mut log = self.log.lock().unwrap();
        entry.seq = log.next_seq;
        log.next_seq += 1;
        if log.entries.len() >= MAX_LOG_ENTRIES {
            log.entries.pop_front();
        }
        log.entries.push_back(entry);
    }
}

struct Live {
    state: SessionState,
    since: Instant,
    seq: u64,
    query: Option<Arc<str>>,
    query_started: Instant,
    transaction_started: Option<Instant>,
    application_name: Arc<str>,
}

struct SessionEntry {
    pid: i32,
    user: Arc<str>,
    database: Arc<str>,
    client_addr: Option<String>,
    started_at_ms: i64,
    interrupt: Arc<Interrupt>,
    terminated: Notify,
    counters: Counters,
    /// Only its own connection and people looking at the session list take this.
    live: Mutex<Live>,
}

impl SessionEntry {
    fn info(&self) -> SessionInfo {
        let live = self.live.lock().unwrap();
        let ago = |at: Instant| unix_ms() - at.elapsed().as_millis() as i64;
        SessionInfo {
            pid: self.pid,
            user: self.user.to_string(),
            database: self.database.to_string(),
            application_name: live.application_name.to_string(),
            client_addr: self.client_addr.clone(),
            state: live.state,
            waiting_for_lock: live.state == SessionState::Active
                && self.interrupt.is_waiting_for_lock(),
            query: live.query.as_deref().map(str::to_string),
            query_seq: live.seq,
            started_at_ms: self.started_at_ms,
            query_started_at_ms: live.query.is_some().then(|| ago(live.query_started)),
            state_ms: millis(live.since.elapsed()),
            transaction_ms: live.transaction_started.map(|t| millis(t.elapsed())),
        }
    }
}

/// A query text and where its statistics are.
pub(crate) struct TrackedQuery {
    id: u64,
    text: Arc<str>,
    database: Arc<str>,
    /// Prepared statements run many times: look the statistics up once.
    stats: Mutex<Option<Arc<StatementStats>>>,
}

/// A statement that is running.
pub(crate) struct Running {
    started: Instant,
    tx_before: u8,
}

struct Tracked {
    telemetry: Arc<BranchTelemetry>,
    session: Arc<SessionEntry>,
    /// Rows of the running statement that the client has got, in case the statement fails.
    sent: AtomicU64,
}

/// Reports what one connection does. Does nothing on servers without telemetry.
pub(crate) struct Tracker(Option<Tracked>);

impl Tracker {
    pub fn new(
        telemetry: Option<Arc<BranchTelemetry>>,
        session: &Session,
        pid: i32,
        user: &str,
        client_addr: Option<String>,
    ) -> Self {
        let Some(telemetry) = telemetry else {
            return Self(None);
        };
        let now = Instant::now();
        let entry = Arc::new(SessionEntry {
            pid,
            user: clean_name(user).into(),
            database: session.database().into(),
            client_addr: client_addr.map(|a| clean_name(&a)),
            started_at_ms: unix_ms(),
            interrupt: session.interrupt(),
            terminated: Notify::new(),
            counters: Counters::default(),
            live: Mutex::new(Live {
                state: SessionState::Idle,
                since: now,
                seq: 0,
                query: None,
                query_started: now,
                transaction_started: None,
                application_name: application_name(session),
            }),
        });
        let mut sessions = telemetry.sessions.lock().unwrap();
        sessions.live.insert(pid, Arc::clone(&entry));
        drop(sessions);
        Self(Some(Tracked {
            telemetry,
            session: entry,
            sent: AtomicU64::new(0),
        }))
    }

    /// For a prepared statement.
    pub fn query(&self, sql: &str) -> Option<TrackedQuery> {
        self.0.as_ref().map(|t| t.query(normalize(sql)))
    }

    /// For the `count` statements of a simple query that was parsed. Statements without a `;`
    /// between them share one, so that there can be fewer.
    pub fn queries(&self, sql: &str, count: usize) -> Vec<TrackedQuery> {
        self.0.as_ref().map_or_else(Vec::new, |t| {
            let texts = normalize_all(sql, count);
            texts.into_iter().map(|text| t.query(text)).collect()
        })
    }

    pub fn begin(&self, query: Option<&TrackedQuery>, session: &Session) -> Option<Running> {
        let (t, query) = (self.0.as_ref()?, query?);
        let started = Instant::now();
        let mut live = t.session.live.lock().unwrap();
        live.state = SessionState::Active;
        live.since = started;
        live.seq += 1;
        live.query = Some(Arc::clone(&query.text));
        live.query_started = started;
        Some(Running {
            started,
            tx_before: session.tx_status_byte(),
        })
    }

    pub fn end(
        &self,
        running: Option<Running>,
        query: Option<&TrackedQuery>,
        session: &Session,
        stmt: &Statement,
        result: &SqlResult<Affected>,
    ) {
        if let (Some(t), Some(running), Some(query)) = (&self.0, running, query)
            && !matches!(stmt, Statement::Empty | Statement::Deallocate(_))
        {
            t.end(running, query, session, stmt, result);
        }
    }

    /// The client has got this many rows of the running statement so far.
    pub fn has_sent(&self, rows: u64) {
        if let Some(t) = &self.0 {
            t.sent.store(rows, Relaxed);
        }
    }

    /// More rows of a large result, which is still the same call.
    pub fn fetched(
        &self,
        query: Option<&TrackedQuery>,
        took: Duration,
        result: Result<u64, &SqlError>,
    ) {
        let (Some(t), Some(query)) = (&self.0, query) else {
            return;
        };
        let sent = t.sent.swap(0, Relaxed);
        let rows = result.unwrap_or(sent);
        t.session.counters.returned.fetch_add(rows, Relaxed);
        if result.is_err() {
            t.session.counters.errors.fetch_add(1, Relaxed);
        }
        t.add(query, took, rows, result.err(), false);
    }

    /// A query that can't even be parsed.
    pub fn parse_failed(&self, sql: &str, err: &SqlError) {
        if let Some(t) = &self.0 {
            t.failed(&t.query(normalize_broken(sql)), err);
        }
    }

    /// A prepared statement whose parameters are wrong.
    pub fn bind_failed(&self, query: Option<&TrackedQuery>, err: &SqlError) {
        if let (Some(t), Some(query)) = (&self.0, query) {
            t.failed(query, err);
        }
    }

    /// The end of a transaction that the client did not start itself, around several statements.
    pub fn transaction_ended(&self, committed: bool) {
        if let Some(t) = &self.0 {
            let counters = &t.session.counters;
            let counter = if committed {
                &counters.commits
            } else {
                &counters.rollbacks
            };
            counter.fetch_add(1, Relaxed);
        }
    }

    /// The client may send its next query.
    pub fn ready(&self, session: &Session) {
        let Some(t) = &self.0 else { return };
        let state = match session.tx_status_byte() {
            b'I' => SessionState::Idle,
            b'E' => SessionState::IdleInFailedTransaction,
            _ => SessionState::IdleInTransaction,
        };
        let mut live = t.session.live.lock().unwrap();
        if live.state != state {
            live.state = state;
            live.since = Instant::now();
        }
        live.transaction_started = match state {
            SessionState::Idle => None,
            _ => live.transaction_started.or(Some(live.query_started)),
        };
    }

    /// Returns once an admin has ended this session.
    pub async fn terminated(&self) {
        let Some(t) = &self.0 else {
            return std::future::pending().await;
        };
        while !t.session.interrupt.is_terminated() {
            t.session.terminated.notified().await;
        }
    }
}

fn application_name(session: &Session) -> Arc<str> {
    let raw = session.setting("application_name").unwrap_or_default();
    clean_name(raw.trim_matches('\'')).into()
}

impl Tracked {
    fn query(&self, text: String) -> TrackedQuery {
        let database = Arc::clone(&self.session.database);
        let mut hash = DefaultHasher::new();
        (&*database, &text).hash(&mut hash);
        TrackedQuery {
            id: hash.finish(),
            text: text.into(),
            database,
            stats: Mutex::new(None),
        }
    }

    fn end(
        &self,
        running: Running,
        query: &TrackedQuery,
        session: &Session,
        stmt: &Statement,
        result: &SqlResult<Affected>,
    ) {
        let took = running.started.elapsed();
        let counters = &self.session.counters;
        let sent = self.sent.swap(0, Relaxed);
        let done = (result.as_ref().copied()).unwrap_or_else(|_| Affected::returned(sent));
        let rows = match done.kind {
            AffectedKind::Returned => Some(&counters.returned),
            AffectedKind::Inserted => Some(&counters.inserted),
            AffectedKind::Updated => Some(&counters.updated),
            AffectedKind::Deleted => Some(&counters.deleted),
            AffectedKind::RolledBack | AffectedKind::Other => None,
        };
        if let Some(counter) = rows {
            counter.fetch_add(done.rows, Relaxed);
        }
        // A statement outside of a transaction block is a transaction of its own.
        if session.tx_status_byte() == b'I' {
            let failed = result.is_err() || done.kind == AffectedKind::RolledBack;
            let counter = if failed {
                &counters.rollbacks
            } else {
                &counters.commits
            };
            counter.fetch_add(1, Relaxed);
        } else if running.tx_before == b'I' {
            let mut live = self.session.live.lock().unwrap();
            live.transaction_started = Some(running.started);
        }
        if let Err(e) = result {
            counters.errors.fetch_add(1, Relaxed);
            match e.sqlstate() {
                "40001" => counters.conflicts.fetch_add(1, Relaxed),
                "40P01" => counters.deadlocks.fetch_add(1, Relaxed),
                _ => 0,
            };
        }
        let may_rename = match stmt {
            Statement::Set { name, .. } => name.eq_ignore_ascii_case("application_name"),
            Statement::ResetAll | Statement::DiscardAll => true,
            _ => false,
        };
        if may_rename {
            self.session.live.lock().unwrap().application_name = application_name(session);
        }
        self.record(query, took, done.rows, result.as_ref().err());
    }

    /// Failed before it ran.
    fn failed(&self, query: &TrackedQuery, err: &SqlError) {
        self.session.counters.errors.fetch_add(1, Relaxed);
        self.record(query, Duration::ZERO, 0, Some(err));
    }

    fn record(&self, query: &TrackedQuery, took: Duration, rows: u64, err: Option<&SqlError>) {
        self.add(query, took, rows, err, true);
    }

    fn add(
        &self,
        query: &TrackedQuery,
        took: Duration,
        rows: u64,
        err: Option<&SqlError>,
        is_new_call: bool,
    ) {
        {
            let mut stats = query.stats.lock().unwrap();
            match &*stats {
                Some(s) if !s.gone.load(Relaxed) => {
                    s.record(took, rows, err.is_some(), is_new_call);
                }
                _ => {
                    let found = self.telemetry.statement(query);
                    found.record(took, rows, err.is_some(), is_new_call);
                    *stats = Some(found);
                }
            }
        }
        // `25P02` only repeats that an earlier statement of the transaction failed.
        let log = match err {
            Some(e) => e.sqlstate() != "25P02",
            None => self.telemetry.slow.is_some_and(|slow| took >= slow),
        };
        if !log {
            return;
        }
        let application_name = {
            let live = self.session.live.lock().unwrap();
            Arc::clone(&live.application_name)
        };
        self.telemetry.push_log(LogInfo {
            seq: 0,
            at_ms: unix_ms(),
            duration_ms: millis(took),
            statement_id: query.id,
            query: Arc::clone(&query.text),
            database: Arc::clone(&query.database),
            user: Arc::clone(&self.session.user),
            application_name,
            pid: self.session.pid,
            error: err.map(|e| LoggedError {
                sqlstate: e.sqlstate(),
                message: redact_message(e.sqlstate(), &e.to_string()),
            }),
        });
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        // Under one lock, so that no reader misses these counters or sees them twice.
        let mut sessions = self.telemetry.sessions.lock().unwrap();
        sessions.live.remove(&self.session.pid);
        self.session.counters.add_to(&mut sessions.ended);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked(telemetry: &Arc<BranchTelemetry>, pid: i32) -> (Tracker, Session) {
        let io = || Arc::new(kvist_store::SimIo::new());
        let clock = Arc::new(kvist_store::SimClock::new(1_700_000_000_000));
        let store =
            kvist_store::KvistStore::open_with_io(io(), io(), clock, Default::default()).unwrap();
        let session = Session::new_for_database(store, "main", "postgres");
        let t = Tracker::new(Some(Arc::clone(telemetry)), &session, pid, "app", None);
        (t, session)
    }

    fn record(t: &Tracker, sql: &str, took: Duration, err: Option<&SqlError>) {
        let t = t.0.as_ref().unwrap();
        t.record(&t.query(normalize(sql)), took, 1, err);
    }

    #[test]
    fn histogram_buckets_are_close_to_the_value() {
        for ns in [1_500, 20_000, 1_000_000, 37_000_000, 9_000_000_000] {
            let mid = Histogram::value(Histogram::bucket(ns)) as f64;
            let off = (mid - ns as f64).abs() / ns as f64;
            assert!(off < 0.35 && (ns < 10_000 || off < 0.13), "{ns}: {mid}");
        }
        assert_eq!(Histogram::bucket(u64::MAX), Histogram::BUCKETS - 1);
        let mut last = 0;
        for v in 0..100_000u64 {
            let b = Histogram::bucket(v << 10);
            assert!(b == last || b == last + 1);
            last = b;
        }
        let h = Histogram::new();
        assert_eq!(h.quantile(0.95), 0);
        for ms in 1..=100 {
            h.record(ms * 1_000_000);
        }
        let p95 = h.quantile(0.95) as f64 / 1e6;
        assert!((85.0..105.0).contains(&p95), "{p95}");
    }

    #[test]
    fn statistics_add_up_and_reset() {
        let telemetry = Arc::new(BranchTelemetry::new(None));
        let (t, _s) = tracked(&telemetry, 1);
        for id in 0..10 {
            let sql = format!("SELECT * FROM t WHERE id = {id}");
            record(&t, &sql, Duration::from_millis(id), None);
        }
        let info = telemetry.statements();
        let [s] = &info.statements[..] else {
            panic!("{info:?}")
        };
        assert_eq!(s.query, "SELECT * FROM t WHERE id = ?");
        assert_eq!((s.calls, s.rows, s.errors), (10, 10, 0));
        assert!((s.total_ms - 45.0).abs() < 0.01 && (s.mean_ms - 4.5).abs() < 0.01);
        assert!((s.max_ms - 9.0).abs() < 0.01 && s.p95_ms <= s.max_ms);
        assert!(telemetry.log().is_empty());

        // A prepared statement notices that its cached statistics are gone.
        let query = t.query("SELECT 1").unwrap();
        let tracked = t.0.as_ref().unwrap();
        tracked.record(&query, Duration::ZERO, 1, None);
        assert_eq!(telemetry.reset_statements(), 2);
        assert!(telemetry.statements().statements.is_empty());
        tracked.record(&query, Duration::ZERO, 1, None);
        assert_eq!(telemetry.statements().statements[0].calls, 1);
    }

    #[test]
    fn memory_is_bounded() {
        let telemetry = Arc::new(BranchTelemetry::new(Some(Duration::from_millis(5))));
        let (t, _s) = tracked(&telemetry, 1);
        let n = 3 * MAX_STATEMENTS;
        for i in 0..n {
            record(
                &t,
                &format!("SELECT c{i} FROM t"),
                Duration::from_millis(5),
                None,
            );
        }
        let info = telemetry.statements();
        assert!(info.statements.len() <= MAX_STATEMENTS);
        assert_eq!(info.statements.len() as u64 + info.evicted, n as u64);

        let log = telemetry.log();
        assert_eq!(log.len(), MAX_LOG_ENTRIES);
        assert_eq!(log[0].seq, n as u64);
        assert!(log.windows(2).all(|w| w[0].seq == w[1].seq + 1));
    }

    #[test]
    fn only_slow_and_failed_queries_are_logged() {
        let telemetry = Arc::new(BranchTelemetry::new(Some(Duration::from_millis(5))));
        let (t, _s) = tracked(&telemetry, 1);
        record(&t, "SELECT 1", Duration::from_millis(4), None);
        record(&t, "SELECT 2, 3", Duration::from_millis(6), None);
        let err = SqlError::invalid_value("invalid integer: \"hunter2\"");
        record(&t, "SELECT 'hunter2'::int", Duration::ZERO, Some(&err));
        t.parse_failed("SELEC 'hunter2'", &SqlError::syntax("oh no"));

        let log = telemetry.log();
        let queries: Vec<&str> = log.iter().map(|e| &*e.query).collect();
        assert_eq!(queries, ["SELEC …", "SELECT ?::int", "SELECT ?, ?"]);
        assert!(!format!("{log:?}{:?}", telemetry.statements()).contains("hunter2"));
        assert_eq!(log[1].error.as_ref().unwrap().sqlstate, "22P02");
        assert!(log[2].error.is_none());
        assert_eq!(telemetry.totals().errors, 1);
    }

    #[test]
    fn counters_outlive_their_session() {
        let telemetry = Arc::new(BranchTelemetry::default());
        let (t, session) = tracked(&telemetry, 7);
        let query = t.query("INSERT INTO t VALUES (1)").unwrap();
        let running = t.begin(Some(&query), &session);
        assert_eq!(telemetry.sessions()[0].state, SessionState::Active);
        let insert = Statement::Analyze;
        let done = Ok(Affected::from_tag("INSERT 0 3"));
        t.end(running, Some(&query), &session, &insert, &done);
        t.ready(&session);
        assert_eq!(telemetry.sessions()[0].state, SessionState::Idle);
        // Not running any more.
        assert_eq!(telemetry.cancel(7, None), CancelOutcome::NotRunning);
        assert_eq!(telemetry.cancel(8, None), CancelOutcome::NotFound);

        let before = telemetry.totals();
        assert_eq!((before.commits, before.rows_inserted), (1, 3));
        drop(t);
        assert_eq!(telemetry.totals(), before);
        assert!(telemetry.sessions().is_empty());
        assert!(!telemetry.terminate(7));
    }

    #[test]
    fn command_tags() {
        let rows = |tag| Affected::from_tag(tag).rows;
        assert_eq!(rows("SELECT 5"), 5);
        assert_eq!(rows("INSERT 0 3"), 3);
        assert_eq!(rows("COPY 9"), 9);
        assert_eq!(rows("CREATE TABLE"), 0);
        assert_eq!(rows(""), 0);
        assert_eq!(Affected::from_tag("SELECT 1"), Affected::returned(1));
    }
}
