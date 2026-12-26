use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Buf, BytesMut};
use kvist_sql::ast::{
    BinaryOp, ColumnDef, Expr, InsertSource, InsertStmt, Query, SelectItem, SetExpr, Statement,
    TableFactor, UpdateStmt,
};
use kvist_sql::catalog::{
    PREFIX_CAT_ENUM, PREFIX_CAT_TABLE, PREFIX_CAT_VIEW, PREFIX_ROW, encode_row_key_i64_stack,
};
use kvist_sql::types::{check_int_range, decode_row_into_mask, decode_row_single};
use kvist_sql::{
    ColumnInfo, CompiledFor, DataType, Interrupt, PkUpdate, QueryResult, SESSION_TERMINATED,
    Session, SqlError, SqlResult, TableSchema, Value, list_tables, parse_one,
};
use kvist_store::{CommitEvent, KvistStore, LOCK_POLL};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use crate::auth::{
    AuthMode, ScramServerState, random_password, write_auth_sasl, write_auth_sasl_continue,
    write_auth_sasl_final,
};
use crate::codec::*;
use crate::fingerprint::COPY_FAILED;
use crate::telemetry::{Affected, BranchTelemetry, TrackedQuery, Tracker};

const SSL_REQUEST_CODE: u32 = 80877103;
const GSS_REQUEST_CODE: u32 = 80877104;
const CANCEL_REQUEST_CODE: u32 = 80877102;
const PROTOCOL_V3_0: u32 = 196608;
const BRANCH_DELETED: &str = "this branch was deleted";
const CREDENTIALS_ROTATED: &str = "branch password was rotated";
const LISTENER_STOPPED: &str = "terminating connection: branch listener stopped";
const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;
/// Tight pre-login message size limit (SCRAM SASL messages are < 1 KiB).
const MAX_AUTH_MESSAGE_LEN: usize = 64 * 1024;
/// Maximum concurrent client connections per `PgWireServer` instance (prevents task/FD exhaustion).
const DEFAULT_MAX_CONNECTIONS: usize = 1024;
/// How much either side of a connection within the process can send before the other one reads it.
const LOCAL_BUFFER_BYTES: usize = 64 * 1024;
/// Flush `COPY ... FROM STDIN` lines in 2 MiB chunks, cap single-line length at 16 MiB, and
/// enforce a default 256 MiB total staged limit (overridable via `KVIST_MAX_COPY_BYTES`) so
/// one client cannot exhaust process memory across projects.
const COPY_CHUNK_BYTES: usize = 2 * 1024 * 1024;
const MAX_COPY_LINE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_COPY_BYTES: usize = 256 * 1024 * 1024;

fn max_copy_bytes() -> usize {
    std::env::var("KVIST_MAX_COPY_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_COPY_BYTES)
}

static NEXT_BACKEND_PID: AtomicI32 = AtomicI32::new(1000);

/// Pluggable route resolver so either a single `KvistStore` or multi-project Kvist server
/// can serve PostgreSQL wire connections directly without an external Postgres process.
pub trait StoreResolver: Send + Sync + 'static {
    /// Given connection startup metadata `(database, user, route_token)`, return `(KvistStore, branch_name)`.
    fn resolve(
        &self,
        database: &str,
        user: &str,
        route_token: Option<&str>,
    ) -> Result<(KvistStore, String), String>;
}

/// Default single-store resolver: routes `@branch` / `options=endpoint=<branch>` directly to that branch.
pub struct SingleStoreResolver {
    pub store: KvistStore,
    pub default_branch: String,
}

impl StoreResolver for SingleStoreResolver {
    fn resolve(
        &self,
        _database: &str,
        _user: &str,
        route_token: Option<&str>,
    ) -> Result<(KvistStore, String), String> {
        let branch = route_token
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.default_branch)
            .to_string();
        // Verify branch exists
        self.store
            .branch_head(&branch)
            .map_err(|e| format!("branch \"{branch}\" not found: {e}"))?;
        Ok((self.store.clone(), branch))
    }
}

/// Resolver pinned to one branch and its permanent store branch ID.
///
/// Unlike [`SingleStoreResolver`], startup route tokens cannot redirect the connection to
/// another branch, and a branch deleted and recreated with the same name no longer matches
/// `expected_branch_id`.
pub struct PinnedBranchResolver {
    pub store: KvistStore,
    pub branch: String,
    pub expected_branch_id: u64,
}

impl StoreResolver for PinnedBranchResolver {
    fn resolve(
        &self,
        _database: &str,
        _user: &str,
        route_token: Option<&str>,
    ) -> Result<(KvistStore, String), String> {
        if let Some(tok) = route_token.filter(|s| !s.is_empty())
            && !tok.eq_ignore_ascii_case(&self.branch)
        {
            return Err(format!("branch \"{tok}\" not permitted on this listener"));
        }
        match self.store.branch_id(&self.branch) {
            Some(id) if id == self.expected_branch_id => {
                Ok((self.store.clone(), self.branch.clone()))
            }
            _ => Err(format!("branch \"{}\" not found", self.branch)),
        }
    }
}

/// Plaintext or `rustls` TLS 1.3 connection stream, or one from within this process.
enum WireStream {
    Local(DuplexStream),
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl AsyncRead for WireStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WireStream::Local(s) => Pin::new(s).poll_read(cx, buf),
            WireStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            WireStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WireStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            WireStream::Local(s) => Pin::new(s).poll_write(cx, buf),
            WireStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            WireStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WireStream::Local(s) => Pin::new(s).poll_flush(cx),
            WireStream::Plain(s) => Pin::new(s).poll_flush(cx),
            WireStream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WireStream::Local(s) => Pin::new(s).poll_shutdown(cx),
            WireStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            WireStream::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Shared pub/sub notification event `(channel_lowercase, payload, sender_pid)`.
#[derive(Clone, Debug)]
struct NotifyMsg {
    channel: String,
    payload: String,
    pid: i32,
}

const NOTIFY_QUEUE_LEN: usize = 4096;

/// Delivers notifications to the clients listening on a branch. Shared by all servers of a store.
///
/// Every branch has its own queue: notifications never cross branches, and a busy branch cannot
/// make clients of another one lose events. Queues exist only while someone listens.
#[derive(Clone, Default)]
pub struct NotifyHub {
    queues: Arc<Mutex<HashMap<String, broadcast::Sender<NotifyMsg>>>>,
}

impl NotifyHub {
    pub fn for_store(store: &KvistStore) -> Self {
        let hub = Self::default();
        attach_store_notifications(store, &hub);
        hub
    }

    fn subscribe(&self, branch: &str) -> broadcast::Receiver<NotifyMsg> {
        let mut queues = self.queues.lock().unwrap();
        queues.retain(|_, tx| tx.receiver_count() > 0);
        queues
            .entry(branch.to_string())
            .or_insert_with(|| broadcast::channel(NOTIFY_QUEUE_LEN).0)
            .subscribe()
    }

    fn queue(&self, branch: &str) -> Option<broadcast::Sender<NotifyMsg>> {
        let queues = self.queues.lock().unwrap();
        queues
            .get(branch)
            .filter(|tx| tx.receiver_count() > 0)
            .cloned()
    }

    fn send(&self, branch: &str, msg: NotifyMsg) {
        if let Some(tx) = self.queue(branch) {
            let _ = tx.send(msg);
        }
    }
}

fn extract_changed_tables_and_ddl(store: &KvistStore, ev: &CommitEvent) -> (Vec<String>, bool) {
    if ev.full_branch_invalidation || ev.written_keys.is_empty() {
        return (Vec::new(), false);
    }
    let mut table_ids_by_prefix: HashMap<Vec<u8>, HashSet<u32>> = HashMap::new();
    let mut table_names: HashSet<String> = HashSet::new();
    let mut ddl = false;
    for raw_key in &ev.written_keys {
        let inner = kvist_sql::catalog::strip_db_namespace(raw_key);
        let db_pref_len = raw_key.len() - inner.len();
        if inner.first() == Some(&PREFIX_ROW) && inner.len() >= 5 {
            let tid = u32::from_be_bytes(inner[1..5].try_into().unwrap());
            table_ids_by_prefix
                .entry(raw_key[..db_pref_len].to_vec())
                .or_default()
                .insert(tid);
        } else if inner.starts_with(PREFIX_CAT_TABLE) {
            ddl = true;
            let name = String::from_utf8_lossy(&inner[PREFIX_CAT_TABLE.len()..]).to_string();
            if !name.is_empty() {
                table_names.insert(name);
            }
        } else if inner.starts_with(PREFIX_CAT_VIEW) || inner.starts_with(PREFIX_CAT_ENUM) {
            ddl = true;
        }
    }
    if !table_ids_by_prefix.is_empty()
        && let Ok(snap) = store.read_commit(ev.commit_id)
    {
        for (pref, tids) in table_ids_by_prefix {
            let scoped = kvist_sql::catalog::DbScopedView {
                inner: &snap,
                prefix: &pref,
            };
            if let Ok(tables) = list_tables(&scoped) {
                for t in tables {
                    if tids.contains(&t.id) {
                        table_names.insert(t.name);
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = table_names.into_iter().collect();
    out.sort();
    (out, ddl)
}

/// Read-set invalidations for the connection's own branch.
const REACTIVE_CHANNEL: &str = "kvist_reactive";

/// Every commit on `branch`.
fn branch_channel(branch: &str) -> String {
    format!("kvist_branch_{}", branch.to_ascii_lowercase())
}

fn attach_store_notifications(store: &KvistStore, hub: &NotifyHub) {
    // Closing the queue wakes idle listeners, which then see that their branch is gone.
    let queues = hub.queues.clone();
    store.on_branch_delete(move |branch| {
        queues.lock().unwrap().remove(branch);
    });
    let hub = hub.clone();
    // Uses `on_commit_event_with_store` so the closure never captures `KvistStore` (zero `Arc` cycle!).
    store.on_commit_event_with_store(move |store_ref, ev| {
        // Skip the catalog and read-set work if nobody listens on this branch.
        let Some(queue) = hub.queue(&ev.branch) else {
            return;
        };

        let (tables, ddl) = extract_changed_tables_and_ddl(store_ref, ev);

        // 1. Branch-level enriched commit notification (`kvist_branch_<branch>`).
        let branch_payload = serde_json::json!({
            "branch": ev.branch,
            "commit": ev.commit_id.0,
            "commitId": ev.commit_id.0,
            "timestampMs": ev.timestamp_ms,
            "tables": tables,
            "ddl": ddl,
            "resync": ev.full_branch_invalidation,
        })
        .to_string();
        let _ = queue.send(NotifyMsg {
            channel: branch_channel(&ev.branch),
            payload: branch_payload,
            pid: 0,
        });

        // 2. Convex-grade ReadSet reactive invalidation (`kvist_reactive`).
        let invalidated = store_ref.reactive().match_commit(ev);
        if !invalidated.is_empty() || ev.full_branch_invalidation {
            let reactive_payload = serde_json::json!({
                "branch": ev.branch,
                "commit": ev.commit_id.0,
                "commitId": ev.commit_id.0,
                "timestampMs": ev.timestamp_ms,
                "invalidated": invalidated,
                "tables": tables,
                "ddl": ddl,
                "resync": ev.full_branch_invalidation,
            })
            .to_string();
            let _ = queue.send(NotifyMsg {
                channel: REACTIVE_CHANNEL.into(),
                payload: reactive_payload,
                pid: 0,
            });
        }
    });
}

/// Native async Tokio PostgreSQL Wire Protocol v3 server.
/// Supports Simple Query, Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Close`/`Sync`),
/// Text & Binary codecs, `COPY ... FROM STDIN`, `LISTEN`/`NOTIFY` + reactive branch commit notifications,
/// `SCRAM-SHA-256` auth, and `rustls` TLS (`SSLRequest`)!
pub struct PgWireServer {
    resolver: Arc<dyn StoreResolver>,
    auth: AuthMode,
    tls: Option<TlsAcceptor>,
    login_timeout: Duration,
    permits: Arc<Semaphore>,
    hub: NotifyHub,
    session_epoch: Option<watch::Receiver<u64>>,
    telemetry: Option<Arc<BranchTelemetry>>,
}

/// Same as PostgreSQL's default `authentication_timeout`.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a session may take to end itself once its branch is stopped or its password changed. It
/// can't while it waits for a client that does not read, and would keep its locks for ever.
const REVOKED_GRACE: Duration = Duration::from_secs(2);

/// Running sessions by the key that lets a client cancel their statements.
static CANCEL_KEYS: LazyLock<Mutex<CancelKeys>> = LazyLock::new(Mutex::default);

type CancelKeys = HashMap<(i32, i32), Arc<Interrupt>>;

struct CancelKey(i32, i32);

impl CancelKey {
    fn register(session: &Session) -> Self {
        let pid = NEXT_BACKEND_PID.fetch_add(1, Ordering::Relaxed);
        let key = Self(pid, rand::random());
        let mut keys = CANCEL_KEYS.lock().unwrap();
        keys.insert((key.0, key.1), session.interrupt());
        key
    }
}

impl Drop for CancelKey {
    fn drop(&mut self) {
        CANCEL_KEYS.lock().unwrap().remove(&(self.0, self.1));
    }
}

impl PgWireServer {
    pub fn new(store: KvistStore) -> Self {
        let hub = NotifyHub::for_store(&store);
        Self {
            resolver: Arc::new(SingleStoreResolver {
                store,
                default_branch: "main".into(),
            }),
            auth: AuthMode::Trust,
            tls: None,
            login_timeout: LOGIN_TIMEOUT,
            permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS)),
            hub,
            session_epoch: None,
            telemetry: None,
        }
    }

    pub fn with_resolver(resolver: Arc<dyn StoreResolver>) -> Self {
        let hub = NotifyHub::default();
        Self {
            resolver,
            auth: AuthMode::Trust,
            tls: None,
            login_timeout: LOGIN_TIMEOUT,
            permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS)),
            hub,
            session_epoch: None,
            telemetry: None,
        }
    }

    /// Wire a shared per-store `NotifyHub` onto this server (avoids duplicate listeners per branch).
    pub fn with_notify_hub(mut self, hub: &NotifyHub) -> Self {
        self.hub = hub.clone();
        self
    }

    /// Wire durable CoW commit & reactive ReadSet invalidation notifications from `store`
    /// onto this server's `LISTEN`/`NOTIFY` hub (`kvist_branch_<branch>` and `kvist_reactive`).
    pub fn with_store_notifications(self, store: &KvistStore) -> Self {
        attach_store_notifications(store, &self.hub);
        self
    }

    /// Enable PostgreSQL `SCRAM-SHA-256` challenge-response password authentication.
    pub fn with_auth(mut self, auth: AuthMode) -> Self {
        self.auth = auth;
        self
    }

    /// Enable TLS (`SSLRequest` -> `'S'` -> `rustls` TLS 1.3 handshake) on PostgreSQL wire connections.
    pub fn with_tls(mut self, acceptor: TlsAcceptor) -> Self {
        self.tls = Some(acceptor);
        self
    }

    /// How long a client may take to log in before it is disconnected.
    pub fn with_login_timeout(mut self, timeout: Duration) -> Self {
        self.login_timeout = timeout;
        self
    }

    /// Maximum concurrent connections accepted by this server.
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.permits = Arc::new(Semaphore::new(max_connections.max(1)));
        self
    }

    /// Watch a monotonic credential epoch for this listener. Whenever the value changes,
    /// active sessions authenticated under an older epoch are terminated with SQLSTATE `57P01`.
    pub fn with_session_epoch(mut self, epoch: watch::Receiver<u64>) -> Self {
        self.session_epoch = Some(epoch);
        self
    }

    /// Report sessions and queries to `telemetry`.
    pub fn with_telemetry(mut self, telemetry: Arc<BranchTelemetry>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub async fn bind_and_serve(
        &self,
        addr: SocketAddr,
        mut shutdown: watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        let listener = TcpListener::bind(addr).await?;
        self.serve_listener(listener, &mut shutdown).await
    }

    pub async fn serve_listener(
        &self,
        listener: TcpListener,
        shutdown: &mut watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    // A dropped sender can never signal again; treat it as a shutdown.
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let (mut stream, peer) = match accept_res {
                        Ok(conn) => conn,
                        // Transient (client reset, out of file descriptors): keep serving.
                        Err(e) => {
                            warn!(error = %e, "pgwire accept failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    };
                    let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                        let _ = stream.write_all(&too_many_clients()).await;
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    self.spawn_session(
                        WireStream::Plain(stream),
                        Some(peer),
                        permit,
                        shutdown.clone(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Connect to this server from within the process, without a socket in between. Returns the
    /// client's end. The session ends when `shutdown` changes, like those of `serve_listener`.
    ///
    /// Must be called on a Tokio runtime.
    pub fn connect(&self, shutdown: watch::Receiver<bool>) -> DuplexStream {
        let (client, mut server) = tokio::io::duplex(LOCAL_BUFFER_BYTES);
        match Arc::clone(&self.permits).try_acquire_owned() {
            Ok(permit) => self.spawn_session(WireStream::Local(server), None, permit, shutdown),
            Err(_) => {
                tokio::spawn(async move {
                    // Let the client send its startup packet first. It does not expect to fail.
                    let _ = server.read(&mut [0u8; 1024]).await;
                    let _ = server.write_all(&too_many_clients()).await;
                });
            }
        }
        client
    }

    fn spawn_session(
        &self,
        stream: WireStream,
        peer: Option<SocketAddr>,
        permit: OwnedSemaphorePermit,
        shutdown_rx: watch::Receiver<bool>,
    ) {
        let resolver = Arc::clone(&self.resolver);
        let auth = self.auth.clone();
        let tls = self.tls.clone();
        let login_timeout = self.login_timeout;
        let hub = self.hub.clone();
        let epoch_rx = self.session_epoch.clone();
        let telemetry = self.telemetry.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let login = log_in(stream, peer, resolver, auth, tls, epoch_rx.clone());
            let res = match tokio::time::timeout(login_timeout, login).await {
                Ok(Ok(Some(client))) => {
                    let (mut stopped, mut epoch) = (shutdown_rx.clone(), epoch_rx.clone());
                    let login_epoch = client.login_epoch;
                    let overdue = async {
                        wait_session_revoked(&mut stopped, &mut epoch, login_epoch).await;
                        tokio::time::sleep(REVOKED_GRACE).await;
                    };
                    tokio::select! {
                        biased;
                        res = handle_connection(client, hub, shutdown_rx, epoch_rx, telemetry) => res,
                        () = overdue => Err(std::io::ErrorKind::TimedOut.into()),
                    }
                }
                Ok(Ok(None)) => Ok(()),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
            };
            if let Err(e) = res {
                debug!(?peer, error = %e, "pgwire connection closed");
            }
        });
    }
}

fn too_many_clients() -> BytesMut {
    let mut err = BytesMut::new();
    write_error_response(&mut err, "53300", "sorry, too many clients already");
    err
}

/// What a statement was compiled for: table ids and columns depend on the schema version, the
/// branch, and the search path.
struct PlanScope {
    catalog_ver: u64,
    branch: String,
    search_path: Option<String>,
}

impl PlanScope {
    /// Take this before looking up tables: a concurrent DDL statement then invalidates the plan
    /// instead of being missed. `None` if the session sees tables that no version describes.
    fn of(session: &Session) -> Option<Self> {
        if session.has_staged_ddl() || session.is_as_of_pinned() {
            return None;
        }
        Some(Self {
            catalog_ver: session.visible_catalog_version(),
            branch: session.branch().to_string(),
            search_path: session.setting("search_path").map(str::to_string),
        })
    }

    fn matches(&self, session: &Session) -> bool {
        self.catalog_ver == session.visible_catalog_version()
            && self.branch == session.branch()
            && self.search_path.as_deref() == session.setting("search_path")
            && !session.has_staged_ddl()
            && !session.is_as_of_pinned()
    }
}

/// An integer in a statement.
#[derive(Clone, Copy)]
enum IntArg {
    /// 0-based parameter index (`$1` => `0`).
    Param(usize),
    Literal(i64),
}

impl IntArg {
    fn of(expr: &Expr) -> Option<Self> {
        match expr {
            Expr::Param(n) if (1..=8).contains(n) => Some(Self::Param(*n - 1)),
            Expr::Literal(Value::Int64(v)) => Some(Self::Literal(*v)),
            _ => None,
        }
    }

    /// `None` if this is not an integer after all.
    fn get(self, portal: Option<&Portal>) -> Option<i64> {
        match self {
            Self::Param(i) => portal?.int_param(i)?,
            Self::Literal(v) => Some(v),
        }
    }

    fn is_null(self, portal: &Portal) -> bool {
        matches!(self, Self::Param(i) if portal.int_param(i) == Some(None))
    }
}

/// `SELECT columns FROM t WHERE pk = $1`
struct PkSelectPlan {
    scope: PlanScope,
    table_id: u32,
    num_cols: usize,
    pk: IntArg,
    proj_cols: Vec<usize>,
    col_infos: Vec<ColumnInfo>,
}

/// `UPDATE t SET col = $1 WHERE pk = $2`, or `SET col = col +/- $1`
struct PkUpdatePlan {
    scope: PlanScope,
    catalog_key: Vec<u8>,
    table_id: u32,
    pk: IntArg,
    column: usize,
    data_type: DataType,
    value: IntArg,
    is_add: bool,
    negate: bool,
}

enum InsertCol {
    Int {
        arg: IntArg,
        nullable: bool,
        data_type: DataType,
    },
    Now,
    Null,
}

/// `INSERT INTO t VALUES (...)` into a table without a key (e.g. `pgbench_history`).
struct KeylessInsertPlan {
    scope: PlanScope,
    catalog_key: Vec<u8>,
    table_id: u32,
    cols: Vec<InsertCol>,
}

/// Prepared statements that need no planning. Anything unusual about the session or the
/// parameters makes them go through `Session::execute_stmt` instead.
enum FastPlan {
    PkSelect(PkSelectPlan),
    PkUpdate(PkUpdatePlan),
    KeylessInsert(KeylessInsertPlan),
}

impl FastPlan {
    fn compile(session: &Session, stmt: &Statement) -> Option<Self> {
        match stmt {
            Statement::Query(q) => compile_pk_select(session, q).map(Self::PkSelect),
            Statement::Update(upd) => compile_pk_update(session, upd).map(Self::PkUpdate),
            Statement::Insert(ins) => compile_keyless_insert(session, ins).map(Self::KeylessInsert),
            _ => None,
        }
    }

    fn scope(&self) -> &PlanScope {
        match self {
            Self::PkSelect(p) => &p.scope,
            Self::PkUpdate(p) => &p.scope,
            Self::KeylessInsert(p) => &p.scope,
        }
    }

    /// Writes the result to `out`, or returns `None` if this takes `Session::execute_stmt`.
    async fn run(
        &self,
        session: &mut Session,
        portal: &Portal,
        out: &mut BytesMut,
    ) -> SqlResult<Option<Affected>> {
        if !session.allows_fast_path() || !self.scope().matches(session) {
            return Ok(None);
        }
        let written = match self {
            Self::PkSelect(plan) => return plan.run(session, portal, out),
            Self::PkUpdate(plan) => (plan.run(session, Some(portal)).await?).map(|n| ("UPDATE", n)),
            Self::KeylessInsert(plan) => plan.run(session, portal)?.map(|n| ("INSERT 0", n)),
        };
        Ok(written.map(|(tag, n)| complete(out, &format!("{tag} {n}"))))
    }
}

impl PkSelectPlan {
    fn run(
        &self,
        session: &mut Session,
        portal: &Portal,
        out: &mut BytesMut,
    ) -> SqlResult<Option<Affected>> {
        let Some(pk) = self.pk.get(Some(portal)) else {
            return Ok(None);
        };
        let key = encode_row_key_i64_stack(self.table_id, pk);
        let ver = self.scope.catalog_ver;
        let found = if let [col] = self.proj_cols[..] {
            let Some(row) = session.fast_read(&key, ver, |raw| decode_row_single(raw, col))? else {
                return Ok(None);
            };
            row.map(|val| {
                let fmt = *portal.result_formats.first().unwrap_or(&0);
                write_single_col_data_row(out, &val?, &self.col_infos[0].data_type, fmt);
                Ok(())
            })
        } else {
            let Some(row) = session.fast_read(&key, ver, |raw| self.decode(raw))? else {
                return Ok(None);
            };
            row.map(|row| {
                write_data_row(out, &row?, &self.col_infos, &portal.result_formats);
                Ok(())
            })
        };
        let (tag, rows) = match found {
            Some(Ok(())) => ("SELECT 1", 1),
            None => ("SELECT 0", 0),
            Some(Err(e)) => {
                session.fail_transaction();
                return Err(e);
            }
        };
        write_command_complete(out, tag);
        Ok(Some(Affected::returned(rows)))
    }

    fn decode(&self, raw: &[u8]) -> SqlResult<Vec<Value>> {
        let mut mask = [false; 64];
        let mut max_col = 0;
        for &ci in &self.proj_cols {
            mask[ci] = true;
            max_col = max_col.max(ci + 1);
        }
        let mut buf = vec![Value::Null; self.num_cols];
        decode_row_into_mask(raw, &mask[..self.num_cols], max_col, &mut buf)?;
        Ok(self.proj_cols.iter().map(|&ci| buf[ci].clone()).collect())
    }
}

impl PkUpdatePlan {
    async fn run(&self, session: &mut Session, portal: Option<&Portal>) -> SqlResult<Option<u64>> {
        let (Some(pk), Some(value)) = (self.pk.get(portal), self.value.get(portal)) else {
            return Ok(None);
        };
        let key = encode_row_key_i64_stack(self.table_id, pk);
        if let Err(e) = lock_row(session, &key).await {
            session.fail_transaction();
            return Err(e);
        }
        let table = CompiledFor {
            catalog_key: &self.catalog_key,
            catalog_ver: self.scope.catalog_ver,
        };
        let update = PkUpdate {
            table_id: self.table_id,
            pk,
            column: self.column,
            data_type: &self.data_type,
            value,
            is_add: self.is_add,
            negate: self.negate,
        };
        run_write(session, |s| s.fast_update(&table, &update))
    }
}

impl KeylessInsertPlan {
    fn run(&self, session: &mut Session, portal: &Portal) -> SqlResult<Option<u64>> {
        let mut row = Vec::with_capacity(2 + self.cols.len() * 9);
        row.extend_from_slice(&(self.cols.len() as u16).to_le_bytes());
        let now = now_epoch_us();
        for col in &self.cols {
            let (tag, val) = match col {
                InsertCol::Int {
                    arg,
                    nullable,
                    data_type,
                } => match arg.get(Some(portal)) {
                    Some(v) if check_int_range(v, data_type).is_ok() => (2, v),
                    None if *nullable && arg.is_null(portal) => {
                        row.push(0);
                        continue;
                    }
                    // The general executor has the right error for this.
                    _ => return Ok(None),
                },
                InsertCol::Now => (7, now),
                InsertCol::Null => {
                    row.push(0);
                    continue;
                }
            };
            row.push(tag);
            row.extend_from_slice(&val.to_le_bytes());
        }
        let table = CompiledFor {
            catalog_key: &self.catalog_key,
            catalog_ver: self.scope.catalog_ver,
        };
        run_write(session, |s| s.fast_insert(&table, self.table_id, &row))
    }
}

/// Lock a row for the next statement, without blocking the thread.
async fn lock_row(session: &mut Session, key: &[u8]) -> SqlResult<()> {
    let Some(mut wait) = session.fast_lock(key)? else {
        return Ok(());
    };
    let guard = loop {
        match tokio::time::timeout(LOCK_POLL, &mut wait.lock).await {
            Ok(guard) => break guard,
            Err(_) => wait.check()?,
        }
    };
    drop(wait);
    session.adopt_lock(key, guard);
    Ok(())
}

/// Run a small write. It only waits for the disk outside of a transaction block.
fn run_write<R>(session: &mut Session, f: impl FnOnce(&mut Session) -> R) -> R {
    if session.tx_status_byte() == b'T' {
        f(session)
    } else {
        run_sync(|| f(session))
    }
}

async fn commit(session: &mut Session) -> SqlResult<&'static str> {
    let (tag, synced) = if session.commit_may_block() {
        run_sync(|| session.stage_commit())?
    } else {
        session.stage_commit()?
    };
    if let Some(synced) = synced {
        synced.await?;
    }
    Ok(tag)
}

/// Run any statement. Those that may take a while give their thread up first, so that other
/// connections and cancel requests are still served.
async fn run_statement(
    session: &mut Session,
    stmt: &Statement,
    params: &[Value],
) -> SqlResult<QueryResult> {
    match stmt {
        Statement::Commit => Ok(QueryResult::empty(commit(session).await?)),
        Statement::Begin { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint(_)
        | Statement::ReleaseSavepoint(_)
        | Statement::Set { .. }
        | Statement::Show { .. } => session.execute_stmt(stmt, params),
        _ => run_sync(|| session.execute_stmt(stmt, params)),
    }
}

/// Transactional LISTEN / UNLISTEN / NOTIFY action staged until COMMIT.
enum PendingListenerOp {
    Listen(String),
    Unlisten(Option<String>),
    Notify { channel: String, payload: String },
}

/// The channels a connection listens on.
struct Listener {
    hub: NotifyHub,
    pid: i32,
    channels: HashSet<String>,
    /// Set while there is at least one channel.
    rx: Option<broadcast::Receiver<NotifyMsg>>,
    /// Operations staged inside an open transaction; applied only after COMMIT succeeds.
    pending_ops: Vec<PendingListenerOp>,
    /// Savepoint positions into `pending_ops`.
    savepoints: Vec<(String, usize)>,
}

impl Listener {
    fn apply_op(&mut self, branch: &str, op: PendingListenerOp) {
        match op {
            PendingListenerOp::Listen(ch) => {
                self.channels.insert(ch);
                (self.rx).get_or_insert_with(|| self.hub.subscribe(branch));
            }
            PendingListenerOp::Unlisten(Some(ch)) => {
                self.channels.remove(&ch);
            }
            PendingListenerOp::Unlisten(None) => self.channels.clear(),
            PendingListenerOp::Notify { channel, payload } => self.hub.send(
                branch,
                NotifyMsg {
                    channel,
                    payload,
                    pid: self.pid,
                },
            ),
        }
        if self.channels.is_empty() {
            self.rx = None;
        }
    }

    /// Returns `None` if this is not `LISTEN`, `UNLISTEN` or `NOTIFY`.
    fn execute(&mut self, session: &Session, stmt: &Statement) -> SqlResult<Option<&'static str>> {
        let (tag, op) = match stmt {
            Statement::Listen { channel } => (
                "LISTEN",
                PendingListenerOp::Listen(channel.to_ascii_lowercase()),
            ),
            Statement::Unlisten { channel } => (
                "UNLISTEN",
                PendingListenerOp::Unlisten(channel.as_ref().map(|c| c.to_ascii_lowercase())),
            ),
            Statement::Notify { channel, payload } => (
                "NOTIFY",
                PendingListenerOp::Notify {
                    channel: channel.to_ascii_lowercase(),
                    payload: payload.clone().unwrap_or_default(),
                },
            ),
            _ => return Ok(None),
        };
        session.check_not_aborted()?;
        if session.tx_status_byte() != b'I' {
            self.pending_ops.push(op);
        } else {
            self.apply_op(session.branch(), op);
        }
        Ok(Some(tag))
    }

    fn on_savepoint(&mut self, name: &str) {
        self.savepoints
            .push((name.to_string(), self.pending_ops.len()));
    }

    fn on_rollback_to_savepoint(&mut self, name: &str) {
        if let Some(pos) = self
            .savepoints
            .iter()
            .rposition(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            let keep = self.savepoints[pos].1;
            self.savepoints.truncate(pos + 1);
            self.pending_ops.truncate(keep);
        }
    }

    fn on_release_savepoint(&mut self, name: &str) {
        if let Some(pos) = self
            .savepoints
            .iter()
            .rposition(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            self.savepoints.truncate(pos);
        }
    }

    fn commit(&mut self, branch: &str) {
        self.savepoints.clear();
        let ops = std::mem::take(&mut self.pending_ops);
        for op in ops {
            self.apply_op(branch, op);
        }
    }

    fn rollback(&mut self) {
        self.pending_ops.clear();
        self.savepoints.clear();
    }
}

/// The columns a statement returns, as long as `scope` matches.
struct DescribeCache {
    scope: PlanScope,
    /// Encoded `'T'` (RowDescription) or `'n'` (NoData) message for text results.
    text_wire: BytesMut,
    cols: Vec<ColumnInfo>,
}

impl DescribeCache {
    fn new(session: &Session, stmt: &Statement) -> Option<Self> {
        let scope = PlanScope::of(session)?;
        let cols = describe_statement_columns(session, stmt);
        let mut text_wire = BytesMut::new();
        write_description(&mut text_wire, &cols, &[0]);
        Some(Self {
            scope,
            text_wire,
            cols,
        })
    }
}

fn write_description(out: &mut BytesMut, cols: &[ColumnInfo], formats: &[i16]) {
    if cols.is_empty() {
        write_no_data(out);
    } else {
        write_row_description(out, cols, formats);
    }
}

struct PreparedStmt {
    stmt: Statement,
    tracked: Option<TrackedQuery>,
    param_oids: Vec<i32>,
    fast_plan: Option<FastPlan>,
    describe: Option<DescribeCache>,
}

impl PreparedStmt {
    fn describe(&self, session: &Session, formats: &[i16], out: &mut BytesMut) {
        match &self.describe {
            Some(cache) if cache.scope.matches(session) => {
                if formats.iter().all(|&f| f == 0) {
                    out.extend_from_slice(&cache.text_wire);
                } else {
                    write_description(out, &cache.cols, formats);
                }
            }
            _ => {
                let cols = describe_statement_columns(session, &self.stmt);
                write_description(out, &cols, formats);
            }
        }
    }
}

enum PortalState {
    Pending,
    Suspended {
        cols: Vec<ColumnInfo>,
        rows: Vec<Vec<Value>>,
        offset: usize,
        command_tag: String,
    },
    Done {
        command_tag: String,
    },
}

struct Portal {
    /// Immutable snapshot of the `PreparedStmt` at `Bind` time so re-parsing or closing the
    /// statement name never mutates or leaks an already-bound portal.
    ps: Arc<PreparedStmt>,
    params: Vec<Value>,
    param_count: usize,
    result_formats: Vec<i16>,
    /// Fast stack slots for integer-only parameters (avoids `Vec<Value>` pushes on OLTP hot paths).
    fast_i64_params: [Option<i64>; 8],
    fast_i64_valid: bool,
    state: PortalState,
}

impl Portal {
    /// `Some(None)` is NULL, `None` is a missing parameter or not an integer.
    fn int_param(&self, i: usize) -> Option<Option<i64>> {
        if i >= self.param_count {
            None
        } else if self.fast_i64_valid {
            self.fast_i64_params.get(i).copied()
        } else {
            match self.params.get(i)? {
                Value::Int64(n) => Some(Some(*n)),
                Value::Null => Some(None),
                _ => None,
            }
        }
    }

    fn params(&self) -> Cow<'_, [Value]> {
        if !self.fast_i64_valid {
            return Cow::Borrowed(&self.params);
        }
        let ints = &self.fast_i64_params[..self.param_count];
        ints.iter()
            .map(|n| n.map_or(Value::Null, Value::Int64))
            .collect()
    }
}

fn is_int(dt: &DataType) -> bool {
    matches!(dt, DataType::Int2 | DataType::Int4 | DataType::Int8)
}

/// The value of an integer primary key if the condition is `pk = value`.
fn int_pk_lookup(schema: &TableSchema, qual: &str, cond: Option<&Expr>) -> Option<IntArg> {
    let [pk_idx] = schema.primary_key[..] else {
        return None;
    };
    let pk = &schema.columns[pk_idx];
    if !is_int(&pk.data_type) {
        return None;
    }
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = cond?
    else {
        return None;
    };
    let is_pk_ref = |e: &Expr| match e {
        Expr::Identifier(c) => c.eq_ignore_ascii_case(&pk.name),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            parts[0].eq_ignore_ascii_case(qual) && parts[1].eq_ignore_ascii_case(&pk.name)
        }
        _ => false,
    };
    if is_pk_ref(left) {
        IntArg::of(right)
    } else if is_pk_ref(right) {
        IntArg::of(left)
    } else {
        None
    }
}

/// Does writing a row of this table take nothing but storing the row?
fn is_plain_table(schema: &TableSchema) -> bool {
    schema.indexes.is_empty()
        && schema.unique_constraints.is_empty()
        && schema.foreign_keys.is_empty()
        && schema.check_constraints.is_empty()
}

fn compile_pk_update(session: &Session, upd: &UpdateStmt) -> Option<PkUpdatePlan> {
    let scope = PlanScope::of(session)?;
    if !session.is_default_database()
        || upd.schema.is_some()
        || !upd.with.is_empty()
        || !upd.from.is_empty()
        || !upd.returning.is_empty()
    {
        return None;
    }
    let [(col_name, expr)] = &upd.assignments[..] else {
        return None;
    };
    let schema = session.load_table_cached(&upd.table).ok()??;
    if !is_plain_table(&schema) {
        return None;
    }
    let qual = upd.alias.as_deref().unwrap_or(&schema.name);
    let pk = int_pk_lookup(&schema, qual, upd.where_clause.as_ref())?;
    let column = schema.col_index(col_name)?;
    let data_type = schema.columns[column].data_type.clone();
    if schema.primary_key.contains(&column) || !is_int(&data_type) {
        return None;
    }
    let (value, is_add, negate) = match expr {
        Expr::Binary {
            left,
            op: op @ (BinaryOp::Add | BinaryOp::Sub),
            right,
        } if matches!(left.as_ref(), Expr::Identifier(c) if c.eq_ignore_ascii_case(col_name)) => {
            (IntArg::of(right)?, true, *op == BinaryOp::Sub)
        }
        _ => (IntArg::of(expr)?, false, false),
    };
    Some(PkUpdatePlan {
        scope,
        catalog_key: schema.catalog_key(),
        table_id: schema.id,
        pk,
        column,
        data_type,
        value,
        is_add,
        negate,
    })
}

fn compile_keyless_insert(session: &Session, ins: &InsertStmt) -> Option<KeylessInsertPlan> {
    let scope = PlanScope::of(session)?;
    if !session.is_default_database()
        || ins.schema.is_some()
        || !ins.with.is_empty()
        || ins.on_conflict.is_some()
        || !ins.returning.is_empty()
    {
        return None;
    }
    let InsertSource::Values(rows) = &ins.source else {
        return None;
    };
    let [exprs] = &rows[..] else {
        return None;
    };
    let schema = session.load_table_cached(&ins.table).ok()??;
    if !is_plain_table(&schema)
        || !schema.primary_key.is_empty()
        || (schema.columns.iter()).any(|c| c.auto_increment || c.default_expr.is_some())
    {
        return None;
    }
    let targets: Vec<usize> = match &ins.columns {
        Some(names) => {
            (names.iter().map(|n| schema.col_index(n))).collect::<Option<Vec<usize>>>()?
        }
        None => (0..schema.columns.len()).collect(),
    };
    if exprs.len() != targets.len() || targets.iter().collect::<HashSet<_>>().len() != targets.len()
    {
        return None;
    }
    let mut cols: Vec<InsertCol> = schema.columns.iter().map(|_| InsertCol::Null).collect();
    for (&ci, expr) in targets.iter().zip(exprs) {
        let col = &schema.columns[ci];
        cols[ci] = match expr {
            Expr::Literal(Value::Null) => InsertCol::Null,
            Expr::Function {
                name,
                args,
                distinct: false,
                filter: None,
                order_by,
                over: None,
            } if name.eq_ignore_ascii_case("now")
                && args.is_empty()
                && order_by.is_empty()
                && matches!(col.data_type, DataType::Timestamp | DataType::Timestamptz) =>
            {
                InsertCol::Now
            }
            _ if is_int(&col.data_type) => InsertCol::Int {
                arg: IntArg::of(expr)?,
                nullable: col.nullable,
                data_type: col.data_type.clone(),
            },
            _ => return None,
        };
    }
    let missing =
        |(col, src): (&ColumnDef, &InsertCol)| matches!(src, InsertCol::Null) && !col.nullable;
    if schema.columns.iter().zip(&cols).any(missing) {
        return None;
    }
    Some(KeylessInsertPlan {
        scope,
        catalog_key: schema.catalog_key(),
        table_id: schema.id,
        cols,
    })
}

#[inline]
fn now_epoch_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

fn compile_pk_select(session: &Session, q: &Query) -> Option<PkSelectPlan> {
    let scope = PlanScope::of(session)?;
    if !session.is_default_database()
        || !q.with.is_empty()
        || !q.order_by.is_empty()
        || q.limit.is_some()
        || q.offset.is_some()
        || q.locking.is_some()
    {
        return None;
    }
    let SetExpr::Select(sel) = &q.body else {
        return None;
    };
    if sel.distinct || !sel.group_by.is_empty() || sel.having.is_some() || !sel.joins.is_empty() {
        return None;
    }
    let [
        TableFactor::Table {
            schema: None,
            name: tbl_name,
            as_of: None,
            alias,
        },
    ] = &sel.from[..]
    else {
        return None;
    };
    let schema = session.load_table_cached(tbl_name).ok()??;
    let qual = alias.as_deref().unwrap_or(&schema.name);
    let pk = int_pk_lookup(&schema, qual, sel.where_clause.as_ref())?;

    let mut proj_cols = Vec::with_capacity(sel.projection.len());
    let mut col_infos = Vec::with_capacity(sel.projection.len());
    let mut project = |ci: usize, name: Option<&String>| {
        let col = &schema.columns[ci];
        proj_cols.push(ci);
        col_infos.push(ColumnInfo {
            name: name.unwrap_or(&col.name).clone(),
            data_type: col.data_type.clone(),
        });
    };
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => (0..schema.columns.len()).for_each(|ci| project(ci, None)),
            SelectItem::Expr {
                expr: Expr::Identifier(c),
                alias,
            } => project(schema.col_index(c)?, alias.as_ref()),
            SelectItem::Expr {
                expr: Expr::CompoundIdent(parts),
                alias,
            } if parts.len() == 2 && parts[0].eq_ignore_ascii_case(qual) => {
                project(schema.col_index(&parts[1])?, alias.as_ref())
            }
            _ => return None,
        }
    }
    // `PkSelectPlan::decode` handles 64 columns.
    if proj_cols.len() != 1 && schema.columns.len() > 64 {
        return None;
    }
    Some(PkSelectPlan {
        scope,
        table_id: schema.id,
        num_cols: schema.columns.len(),
        pk,
        proj_cols,
        col_infos,
    })
}

#[inline]
fn run_sync<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

#[inline]
fn read_cstr_ref(buf: &[u8], start: usize) -> (&str, usize) {
    if start >= buf.len() {
        return ("", buf.len());
    }
    let slice = &buf[start..];
    match slice.iter().position(|&b| b == 0) {
        Some(rel) => (
            std::str::from_utf8(&slice[..rel]).unwrap_or(""),
            start + rel + 1,
        ),
        None => (std::str::from_utf8(slice).unwrap_or(""), buf.len()),
    }
}

/// Zero-`split_to` PG wire frame reader: returns `(msg_type, body_start, body_end)` indices
/// directly into `read_buf` without incrementing/decrementing `BytesMut` atomic refcounts!
#[inline]
async fn next_pg_frame(
    stream: &mut WireStream,
    read_buf: &mut BytesMut,
    read_pos: &mut usize,
) -> std::io::Result<Option<(u8, usize, usize)>> {
    next_pg_frame_limited(stream, read_buf, read_pos, MAX_MESSAGE_LEN).await
}

#[inline]
async fn next_pg_frame_limited(
    stream: &mut WireStream,
    read_buf: &mut BytesMut,
    read_pos: &mut usize,
    max_len: usize,
) -> std::io::Result<Option<(u8, usize, usize)>> {
    loop {
        let avail = read_buf.len() - *read_pos;
        if avail >= 5 {
            let p = *read_pos;
            let msg_type = read_buf[p];
            let msg_len = u32::from_be_bytes([
                read_buf[p + 1],
                read_buf[p + 2],
                read_buf[p + 3],
                read_buf[p + 4],
            ]) as usize;
            if !(4..=max_len).contains(&msg_len) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid message length",
                ));
            }
            let total = 1 + msg_len;
            if avail >= total {
                let body_start = p + 5;
                let body_end = p + total;
                *read_pos = body_end;
                return Ok(Some((msg_type, body_start, body_end)));
            }
            if *read_pos > 0 {
                read_buf.advance(*read_pos);
                *read_pos = 0;
            }
            read_buf.reserve(total - read_buf.len());
        } else if *read_pos == read_buf.len() {
            read_buf.clear();
            *read_pos = 0;
        } else if *read_pos > 0 {
            read_buf.advance(*read_pos);
            *read_pos = 0;
        }
        let n = stream.read_buf(read_buf).await?;
        if n == 0 {
            return Ok(None);
        }
    }
}

async fn read_pg_message_limited(
    stream: &mut WireStream,
    read_buf: &mut BytesMut,
    max_len: usize,
) -> std::io::Result<Option<(u8, BytesMut)>> {
    let mut pos = 0usize;
    match next_pg_frame_limited(stream, read_buf, &mut pos, max_len).await? {
        Some((t, start, end)) => {
            let mut frame = read_buf.split_to(end);
            let _ = frame.split_to(start);
            Ok(Some((t, frame)))
        }
        None => Ok(None),
    }
}

/// A client that passed authentication.
struct Client {
    stream: WireStream,
    /// Bytes received but not handled yet.
    read_buf: BytesMut,
    session: Session,
    user: String,
    /// Where the client connects from, for the list of sessions.
    addr: Option<String>,
    login_epoch: Option<u64>,
}

/// Startup and authentication. `None` if the client was turned away or only sent a cancel request.
async fn log_in(
    stream: WireStream,
    peer: Option<SocketAddr>,
    resolver: Arc<dyn StoreResolver>,
    auth: AuthMode,
    tls: Option<TlsAcceptor>,
    mut epoch_rx: Option<watch::Receiver<u64>>,
) -> std::io::Result<Option<Client>> {
    // Only the proxy on this machine may speak for someone else.
    let may_be_proxy =
        matches!(stream, WireStream::Local(_)) || peer.is_some_and(|p| p.ip().is_loopback());
    let Some(Startup {
        mut stream,
        database,
        user,
        route: route_token,
        settings,
        proxied_for,
    }) = read_startup(stream, tls).await?
    else {
        return Ok(None);
    };
    let addr = proxied_for
        .filter(|_| may_be_proxy)
        .or_else(|| peer.map(|p| p.to_string()));

    let mut out = BytesMut::with_capacity(4096);
    let mut read_buf = BytesMut::with_capacity(16 * 1024);

    // Read the branch id and credential epoch before the password: if the branch is replaced or
    // its password is rotated during the handshake, the check below rejects the stale login.
    let login_epoch = epoch_rx.as_mut().map(|rx| *rx.borrow_and_update());
    let resolved = resolver
        .resolve(&database, &user, route_token.as_deref())
        .map(|(store, branch)| {
            let id = store.branch_id(&branch);
            (store, branch, id)
        });

    // Optional SCRAM-SHA-256 authentication challenge-response (RFC 5802 / PostgreSQL wire standard)
    let expected_pw = match &auth {
        AuthMode::Trust => None,
        AuthMode::ScramSha256(users) => Some(users.get(&user).cloned()),
        // An unknown branch runs the same handshake against a random password, so a client
        // can't find out which branches exist.
        AuthMode::PerBranch(password_for) => Some(Some(
            resolved
                .as_ref()
                .ok()
                .and_then(|(_, branch, _)| password_for(branch))
                .unwrap_or_else(random_password),
        )),
    };
    if let Some(expected_pw) = expected_pw {
        let auth_failed = format!("password authentication failed for user \"{user}\"");
        let Some(expected_pw) = expected_pw else {
            write_fatal_error_response(&mut out, "28P01", &auth_failed);
            stream.write_all(&out).await?;
            return Ok(None);
        };
        write_auth_sasl(&mut out);
        stream.write_all(&out).await?;
        out.clear();

        let Some((b'p', init_body)) =
            read_pg_message_limited(&mut stream, &mut read_buf, MAX_AUTH_MESSAGE_LEN).await?
        else {
            return Ok(None);
        };
        let (scram, server_first) = match ScramServerState::handle_initial(&expected_pw, &init_body)
        {
            Ok(pair) => pair,
            Err(_) => {
                write_fatal_error_response(&mut out, "28P01", &auth_failed);
                stream.write_all(&out).await?;
                return Ok(None);
            }
        };
        write_auth_sasl_continue(&mut out, &server_first);
        stream.write_all(&out).await?;
        out.clear();

        let Some((b'p', final_body)) =
            read_pg_message_limited(&mut stream, &mut read_buf, MAX_AUTH_MESSAGE_LEN).await?
        else {
            return Ok(None);
        };
        let server_final = match scram.handle_final(&final_body) {
            Ok(sf) => sf,
            Err(_) => {
                write_fatal_error_response(&mut out, "28P01", &auth_failed);
                stream.write_all(&out).await?;
                return Ok(None);
            }
        };
        write_auth_sasl_final(&mut out, &server_final);
    }

    let (store, branch, branch_id) = match resolved {
        Ok(found) => found,
        Err(msg) => {
            write_fatal_error_response(&mut out, "3D000", &msg);
            stream.write_all(&out).await?;
            return Ok(None);
        }
    };

    // Validate requested database exists: check explicit CREATE DATABASE registry first,
    // then default databases (`postgres`/`template1`), and finally legacy branch-as-db alias!
    let active_db = if kvist_sql::catalog::is_default_database(&database) {
        "postgres".to_string()
    } else {
        let explicit_exists = store
            .read_branch(&branch)
            .ok()
            .and_then(|snap| {
                kvist_sql::catalog::load_database(&snap, &database)
                    .ok()
                    .flatten()
            })
            .is_some();
        if explicit_exists {
            database.to_ascii_lowercase()
        } else if database.eq_ignore_ascii_case(&branch) {
            "postgres".to_string()
        } else {
            write_fatal_error_response(
                &mut out,
                "3D000",
                &format!("database \"{database}\" does not exist"),
            );
            stream.write_all(&out).await?;
            return Ok(None);
        }
    };

    let mut session = Session::new_for_database(store, branch, active_db);
    if branch_id.is_none() || session.branch_id() != branch_id {
        write_fatal_error_response(&mut out, "57P01", BRANCH_DELETED);
        stream.write_all(&out).await?;
        return Ok(None);
    }
    if let (Some(expected), Some(rx)) = (login_epoch, &epoch_rx)
        && *rx.borrow() != expected
    {
        write_fatal_error_response(&mut out, "57P01", CREDENTIALS_ROTATED);
        stream.write_all(&out).await?;
        return Ok(None);
    }
    for (name, value) in settings {
        let set = Statement::Set {
            name,
            value,
            is_local: false,
        };
        if let Err(e) = session.execute_stmt(&set, &[]) {
            write_fatal_error_response(&mut out, e.sqlstate(), &e.to_string());
            stream.write_all(&out).await?;
            return Ok(None);
        }
    }
    write_auth_ok(&mut out);
    stream.write_all(&out).await?;
    Ok(Some(Client {
        stream,
        read_buf,
        session,
        user,
        addr,
        login_epoch,
    }))
}

fn complete(out: &mut BytesMut, tag: &str) -> Affected {
    write_command_complete(out, tag);
    Affected::from_tag(tag)
}

/// Run one statement of a simple query and write its result as text.
async fn run_simple(
    session: &mut Session,
    listener: &mut Listener,
    stmt: &Statement,
    out: &mut BytesMut,
) -> SqlResult<Affected> {
    if let Some(tag) = listener.execute(session, stmt)? {
        return Ok(complete(out, tag));
    }
    if let Statement::Update(upd) = stmt
        && session.allows_fast_path()
        && let Some(plan) = compile_pk_update(session, upd)
        && let Some(n) = plan.run(session, None).await?
    {
        return Ok(complete(out, &format!("UPDATE {n}")));
    }
    let qr = match run_statement(session, stmt, &[]).await {
        Ok(qr) => qr,
        Err(e) => {
            if matches!(
                stmt,
                Statement::Commit | Statement::Rollback { to_savepoint: None }
            ) {
                listener.rollback();
            }
            return Err(e);
        }
    };
    sync_listener_tx_stmt(listener, session, stmt, &qr.command_tag);
    if !qr.columns.is_empty() || !qr.rows.is_empty() || qr.command_tag.starts_with("SELECT") {
        write_row_description(out, &qr.columns, &[0]);
    }
    write_result(out, &qr, &qr.columns, &[0])?;
    Ok(Affected::from_tag(&qr.command_tag))
}

fn sync_listener_tx_stmt(listener: &mut Listener, session: &Session, stmt: &Statement, tag: &str) {
    match stmt {
        Statement::Commit => {
            if tag == "COMMIT" && session.is_branch_current() {
                listener.commit(session.branch());
            } else {
                listener.rollback();
            }
        }
        Statement::Rollback { to_savepoint: None } => listener.rollback(),
        Statement::Rollback {
            to_savepoint: Some(sp),
        } => listener.on_rollback_to_savepoint(sp),
        Statement::Savepoint(sp) => listener.on_savepoint(sp),
        Statement::ReleaseSavepoint(sp) => listener.on_release_savepoint(sp),
        _ => {}
    }
}

/// Run a bound statement of the extended protocol, honoring `max_rows` and `PortalSuspended`.
async fn run_portal(
    session: &mut Session,
    listener: &mut Listener,
    portal: &mut Portal,
    max_rows: usize,
    out: &mut BytesMut,
) -> SqlResult<Affected> {
    match &mut portal.state {
        PortalState::Done { command_tag } => {
            if !command_tag.is_empty() {
                write_command_complete(out, command_tag);
            } else {
                write_empty_query(out);
            }
            return Ok(Affected::default());
        }
        PortalState::Suspended {
            cols,
            rows,
            offset,
            command_tag,
        } => {
            let formats = &portal.result_formats;
            let end = if max_rows == 0 {
                rows.len()
            } else {
                (*offset).saturating_add(max_rows).min(rows.len())
            };
            for row in &rows[*offset..end] {
                write_data_row_checked(out, row, cols, formats)?;
            }
            *offset = end;
            if *offset < rows.len() {
                write_portal_suspended(out);
            } else {
                let tag = std::mem::take(command_tag);
                write_command_complete(out, &tag);
                portal.state = PortalState::Done { command_tag: tag };
            }
            return Ok(Affected::default());
        }
        PortalState::Pending => {}
    }

    let ps = Arc::clone(&portal.ps);
    if max_rows == 0
        && let Some(plan) = &ps.fast_plan
        && let Some(done) = plan.run(session, portal, out).await?
    {
        portal.state = PortalState::Done {
            command_tag: String::new(),
        };
        return Ok(done);
    }
    if let Some(tag) = listener.execute(session, &ps.stmt)? {
        let done = complete(out, tag);
        portal.state = PortalState::Done {
            command_tag: tag.to_string(),
        };
        return Ok(done);
    }
    let formats = portal.result_formats.clone();
    let params = portal.params();
    let qr = match run_statement(session, &ps.stmt, &params).await {
        Ok(qr) => qr,
        Err(e) => {
            if matches!(
                ps.stmt,
                Statement::Commit | Statement::Rollback { to_savepoint: None }
            ) {
                listener.rollback();
            }
            return Err(e);
        }
    };
    sync_listener_tx_stmt(listener, session, &ps.stmt, &qr.command_tag);
    // Binary values are encoded as the types that Describe promised.
    let described = (formats.contains(&1))
        .then(|| describe_statement_columns(session, &ps.stmt))
        .filter(|d| d.len() == qr.columns.len());
    let done = Affected::from_tag(&qr.command_tag);
    let cols = described.unwrap_or_else(|| qr.columns.clone());

    if max_rows > 0 && qr.rows.len() > max_rows {
        for row in &qr.rows[..max_rows] {
            write_data_row_checked(out, row, &cols, &formats)?;
        }
        write_portal_suspended(out);
        portal.state = PortalState::Suspended {
            cols,
            rows: qr.rows,
            offset: max_rows,
            command_tag: qr.command_tag,
        };
    } else {
        write_result(out, &qr, &cols, &formats)?;
        portal.state = PortalState::Done {
            command_tag: qr.command_tag,
        };
    }
    Ok(done)
}

fn write_result(
    out: &mut BytesMut,
    qr: &QueryResult,
    cols: &[ColumnInfo],
    formats: &[i16],
) -> SqlResult<()> {
    for row in &qr.rows {
        write_data_row_checked(out, row, cols, formats)?;
    }
    if !qr.command_tag.is_empty() {
        write_command_complete(out, &qr.command_tag);
    } else if qr.columns.is_empty() {
        write_empty_query(out);
    }
    Ok(())
}

enum CopyOutcome {
    Done(SqlResult<Affected>),
    Disconnected,
    Revoked(&'static str),
}

/// How often a `COPY` that waits for its client looks if it was cancelled.
const COPY_CHECK_EVERY: Duration = Duration::from_millis(100);

/// Sends `out` to the client. `false` if an admin ended the session before all of it was sent:
/// a client that does not read would otherwise keep the session, and its locks, for ever.
async fn send(
    stream: &mut WireStream,
    out: &mut BytesMut,
    tracker: &Tracker,
) -> std::io::Result<bool> {
    tokio::select! {
        biased;
        res = stream.write_all(out) => res?,
        () = tracker.terminated() => return Ok(false),
    }
    out.clear();
    Ok(true)
}

/// `COPY ... FROM STDIN`. Streams complete lines in bounded chunks inside an implicit or active
/// transaction so large inputs cannot OOM the server while preserving full atomicity.
#[allow(clippy::too_many_arguments)]
async fn copy_in(
    (stream, read_buf, read_pos): (&mut WireStream, &mut BytesMut, &mut usize),
    session: &mut Session,
    tracker: &Tracker,
    stmt: &Statement,
    out: &mut BytesMut,
    shutdown_rx: &mut watch::Receiver<bool>,
    epoch_rx: &mut Option<watch::Receiver<u64>>,
    login_epoch: Option<u64>,
) -> std::io::Result<CopyOutcome> {
    let Statement::CopyFromStdin {
        schema,
        table,
        columns,
        delimiter,
    } = stmt
    else {
        return Ok(CopyOutcome::Done(Err(SqlError::internal(
            "not a COPY statement",
        ))));
    };
    let found = session
        .check_not_aborted()
        .and_then(|()| session.resolve_table_cached(schema.as_deref(), table))
        .and_then(|t| {
            t.ok_or_else(|| SqlError::Pg {
                code: "42P01",
                message: format!("relation \"{table}\" does not exist"),
            })
        });
    let ready = found.and_then(|t| {
        let ncols = columns.as_ref().map_or(t.columns.len(), Vec::len);
        Ok((ncols, session.wait_for_client()?))
    });
    // Kept to the end, so that no cancel gets lost between the upload and the insert.
    let (ncols, upload) = match ready {
        Ok(ready) => ready,
        Err(e) => {
            session.fail_transaction();
            return Ok(CopyOutcome::Done(Err(e)));
        }
    };
    write_copy_in_response(out, ncols);
    if !send(stream, out, tracker).await? {
        return Ok(CopyOutcome::Revoked(SESSION_TERMINATED));
    }

    let started_implicit = session.tx_status_byte() == b'I';
    if started_implicit
        && let Err(e) = session.execute_stmt(
            &Statement::Begin {
                isolation: None,
                read_only: None,
            },
            &[],
        )
    {
        return Ok(CopyOutcome::Done(Err(e)));
    }

    let mut pending = Vec::with_capacity(64 * 1024);
    let mut total_bytes = 0usize;
    let mut total_copied = 0u64;
    let mut saw_eod = false;
    let mut copy_err: Option<SqlError> = None;

    let flush_chunk = |session: &mut Session,
                       bytes: &[u8],
                       total_copied: &mut u64,
                       saw_eod: &mut bool|
     -> SqlResult<()> {
        if bytes.is_empty() || *saw_eod {
            return Ok(());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| SqlError::Pg {
            code: "22021",
            message: "invalid byte sequence for encoding \"UTF8\"".into(),
        })?;
        // Detect PostgreSQL `\.` end-of-data marker line so trailing chunks are ignored.
        let mut slice = text;
        for line in text.lines() {
            if line == "\\." || line == "\\.\r" {
                *saw_eod = true;
                let offset = line.as_ptr() as usize - text.as_ptr() as usize;
                slice = &text[..offset];
                break;
            }
        }
        if slice.is_empty() {
            return Ok(());
        }
        let n = run_sync(|| {
            let (schema, columns) = (schema.as_deref(), columns.as_deref());
            session.exec_copy_from_text_in_schema(schema, table, columns, *delimiter, slice)
        })?;
        *total_copied += n;
        Ok(())
    };

    let mut look = tokio::time::interval(COPY_CHECK_EVERY);
    loop {
        let frame = tokio::select! {
            biased;
            reason = wait_session_ended(tracker, shutdown_rx, epoch_rx, login_epoch) => {
                if started_implicit {
                    let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                } else {
                    session.fail_transaction();
                }
                let effective = if !session.is_branch_current() {
                    BRANCH_DELETED
                } else {
                    reason
                };
                return Ok(CopyOutcome::Revoked(effective));
            }
            _ = look.tick() => {
                // The client learns about it now, and what it still sends is ignored.
                if let Err(e) = upload.check() {
                    drop(upload);
                    if started_implicit {
                        let _ =
                            session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                    } else {
                        session.fail_transaction();
                    }
                    return Ok(CopyOutcome::Done(Err(e)));
                }
                continue;
            }
            res = next_pg_frame(stream, read_buf, read_pos) => res?,
        };
        let Some((kind, start, end)) = frame else {
            if started_implicit {
                let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
            } else {
                session.fail_transaction();
            }
            return Ok(CopyOutcome::Disconnected);
        };
        if let Some(reason) = current_revocation_reason(session, shutdown_rx, epoch_rx, login_epoch)
        {
            if started_implicit {
                let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
            } else {
                session.fail_transaction();
            }
            return Ok(CopyOutcome::Revoked(reason));
        }
        match kind {
            b'd' => {
                let frame = &read_buf[start..end];
                total_bytes = total_bytes.saturating_add(frame.len());
                let max_bytes = max_copy_bytes();
                if total_bytes > max_bytes {
                    copy_err.get_or_insert_with(|| SqlError::Pg {
                        code: "54000",
                        message: format!(
                            "COPY from stdin payload exceeds maximum size of {max_bytes} bytes (set KVIST_MAX_COPY_BYTES to raise)"
                        ),
                    });
                    pending.clear();
                    continue;
                }
                if copy_err.is_some() || saw_eod {
                    continue;
                }
                pending.extend_from_slice(frame);
                if pending.len() >= COPY_CHUNK_BYTES {
                    if let Some(last_nl) = pending.iter().rposition(|&b| b == b'\n') {
                        let split = last_nl + 1;
                        if let Err(e) =
                            flush_chunk(session, &pending[..split], &mut total_copied, &mut saw_eod)
                        {
                            copy_err = Some(e);
                        }
                        pending.drain(..split);
                    } else if pending.len() > MAX_COPY_LINE_BYTES {
                        copy_err = Some(SqlError::Pg {
                            code: "54000",
                            message: format!(
                                "COPY from stdin line exceeds maximum length of {MAX_COPY_LINE_BYTES} bytes"
                            ),
                        });
                        pending.clear();
                    }
                }
            }
            b'c' => break,
            b'f' => {
                let (msg, _) = read_cstr_ref(&read_buf[start..end], 0);
                copy_err = Some(SqlError::Pg {
                    code: "57014",
                    message: format!("{COPY_FAILED}: {msg}"),
                });
                break;
            }
            // Including the Sync that extended protocol clients send right after Execute.
            _ => {}
        }
    }

    if let Some(reason) = current_revocation_reason(session, shutdown_rx, epoch_rx, login_epoch) {
        if started_implicit {
            let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
        } else {
            session.fail_transaction();
        }
        return Ok(CopyOutcome::Revoked(reason));
    }

    if copy_err.is_none()
        && !pending.is_empty()
        && let Err(e) = flush_chunk(session, &pending, &mut total_copied, &mut saw_eod)
    {
        copy_err = Some(e);
    }
    let copy_err = copy_err.or_else(|| upload.check().err());
    drop(upload);

    if let Some(e) = copy_err {
        if started_implicit {
            let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
        } else {
            session.fail_transaction();
        }
        return Ok(CopyOutcome::Done(Err(e)));
    }

    if let Some(reason) = current_revocation_reason(session, shutdown_rx, epoch_rx, login_epoch) {
        if started_implicit {
            let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
        } else {
            session.fail_transaction();
        }
        return Ok(CopyOutcome::Revoked(reason));
    }

    if started_implicit && let Err(e) = commit(session).await {
        let _ = session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
        return Ok(CopyOutcome::Done(Err(e)));
    }
    let done = complete(out, &format!("COPY {total_copied}"));
    Ok(CopyOutcome::Done(Ok(done)))
}

fn session_revocation_reason(
    shutdown_rx: &watch::Receiver<bool>,
    epoch_rx: &Option<watch::Receiver<u64>>,
    login_epoch: Option<u64>,
) -> Option<&'static str> {
    if let (Some(expected), Some(rx)) = (login_epoch, epoch_rx)
        && *rx.borrow() != expected
    {
        return Some(CREDENTIALS_ROTATED);
    }
    if *shutdown_rx.borrow() {
        return Some(LISTENER_STOPPED);
    }
    None
}

fn current_revocation_reason(
    session: &Session,
    shutdown_rx: &watch::Receiver<bool>,
    epoch_rx: &Option<watch::Receiver<u64>>,
    login_epoch: Option<u64>,
) -> Option<&'static str> {
    if !session.is_branch_current() {
        return Some(BRANCH_DELETED);
    }
    if session.is_terminated() {
        return Some(SESSION_TERMINATED);
    }
    session_revocation_reason(shutdown_rx, epoch_rx, login_epoch)
}

async fn wait_session_revoked(
    shutdown_rx: &mut watch::Receiver<bool>,
    epoch_rx: &mut Option<watch::Receiver<u64>>,
    login_epoch: Option<u64>,
) -> &'static str {
    if let Some(reason) = session_revocation_reason(shutdown_rx, epoch_rx, login_epoch) {
        return reason;
    }
    loop {
        if let Some(rx) = epoch_rx.as_mut() {
            tokio::select! {
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        return LISTENER_STOPPED;
                    }
                }
                res = rx.changed() => {
                    if res.is_err() {
                        return LISTENER_STOPPED;
                    }
                    if let Some(expected) = login_epoch
                        && *rx.borrow() != expected
                    {
                        return CREDENTIALS_ROTATED;
                    }
                }
            }
        } else {
            let res = shutdown_rx.changed().await;
            if res.is_err() || *shutdown_rx.borrow() {
                return LISTENER_STOPPED;
            }
        }
    }
}

/// Like `wait_session_revoked`, and also returns once an admin has terminated the session.
async fn wait_session_ended(
    tracker: &Tracker,
    shutdown_rx: &mut watch::Receiver<bool>,
    epoch_rx: &mut Option<watch::Receiver<u64>>,
    login_epoch: Option<u64>,
) -> &'static str {
    tokio::select! {
        biased;
        reason = wait_session_revoked(shutdown_rx, epoch_rx, login_epoch) => reason,
        () = tracker.terminated() => SESSION_TERMINATED,
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn handle_connection(
    client: Client,
    hub: NotifyHub,
    mut shutdown_rx: watch::Receiver<bool>,
    mut epoch_rx: Option<watch::Receiver<u64>>,
    telemetry: Option<Arc<BranchTelemetry>>,
) -> std::io::Result<()> {
    let Client {
        mut stream,
        mut read_buf,
        mut session,
        user,
        addr,
        login_epoch,
    } = client;
    let mut out = BytesMut::with_capacity(4096);

    // Send standard PostgreSQL v3 startup sequence
    write_parameter_status(&mut out, "server_version", "17.0 (KvistDB)");
    write_parameter_status(&mut out, "server_encoding", "UTF8");
    write_parameter_status(&mut out, "client_encoding", "UTF8");
    write_parameter_status(&mut out, "DateStyle", "ISO, MDY");
    write_parameter_status(&mut out, "TimeZone", "UTC");
    write_parameter_status(&mut out, "integer_datetimes", "on");
    write_parameter_status(&mut out, "standard_conforming_strings", "on");
    write_parameter_status(&mut out, "is_superuser", "on");
    write_parameter_status(&mut out, "session_authorization", &user);
    write_parameter_status(&mut out, "kvist.branch", session.branch());
    let cancel_key = CancelKey::register(&session);
    let pid = cancel_key.0;
    let tracker = Tracker::new(telemetry, &session, pid, &user, addr);
    write_backend_key_data(&mut out, pid, cancel_key.1);
    write_ready_for_query(&mut out, b'I');
    stream.write_all(&out).await?;
    out.clear();

    let _ = shutdown_rx.borrow_and_update();
    if let Some(rx) = epoch_rx.as_mut() {
        let _ = rx.borrow_and_update();
    }

    // Cancel any running query immediately if this session is revoked (rotation or listener stop).
    let _revoke_canceller = {
        let interrupt = session.interrupt();
        let mut s_rx = shutdown_rx.clone();
        let mut e_rx = epoch_rx.clone();
        AbortOnDrop(tokio::spawn(async move {
            let _ = wait_session_revoked(&mut s_rx, &mut e_rx, login_epoch).await;
            interrupt.cancel();
        }))
    };

    let mut prepared: HashMap<String, Arc<PreparedStmt>> = HashMap::new();
    let mut last_stmt_name = String::new();
    let mut last_stmt: Option<Arc<PreparedStmt>> = None;
    let mut portals: HashMap<String, Portal> = HashMap::new();
    let mut unnamed_portal: Option<Portal> = None;
    let mut listener = Listener {
        hub,
        pid,
        channels: HashSet::new(),
        rx: None,
        pending_ops: Vec::new(),
        savepoints: Vec::new(),
    };
    let mut skip_until_sync = false;
    let mut implicit_tx = false;
    let mut read_pos: usize = 0;

    loop {
        let (msg_type, body_start, body_end) = if let Some(notify_rx) = &mut listener.rx {
            tokio::select! {
                biased;
                reason = wait_session_ended(&tracker, &mut shutdown_rx, &mut epoch_rx, login_epoch) => {
                    let effective = if !session.is_branch_current() {
                        BRANCH_DELETED
                    } else {
                        reason
                    };
                    out.clear();
                    write_fatal_error_response(&mut out, "57P01", effective);
                    let _ = stream.write_all(&out).await;
                    break;
                }
                msg_res = next_pg_frame(&mut stream, &mut read_buf, &mut read_pos) => {
                    match msg_res {
                        Ok(Some(msg)) => msg,
                        Ok(None) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                            write_error_response(&mut out, "08P01", "invalid message length");
                            stream.write_all(&out).await?;
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
                notif = notify_rx.recv() => {
                    if !session.is_branch_current() {
                        write_fatal_error_response(&mut out, "57P01", BRANCH_DELETED);
                        stream.write_all(&out).await?;
                        break;
                    }
                    match notif {
                        Ok(n) if listener.channels.contains(&n.channel) => {
                            write_notification_response(&mut out, n.pid, &n.channel, &n.payload);
                            stream.write_all(&out).await?;
                            out.clear();
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // This client fell too far behind and lost events: tell it to
                            // re-read its branch.
                            let branch = session.branch();
                            let head = session.store().branch_head(branch).map_or(0, |c| c.0);
                            let payload = serde_json::json!({
                                "branch": branch,
                                "commit": head,
                                "commitId": head,
                                "resync": true,
                                "skipped": skipped,
                                "invalidated": [],
                                "tables": [],
                                "ddl": false,
                            })
                            .to_string();
                            for ch in [branch_channel(branch), REACTIVE_CHANNEL.to_string()] {
                                if listener.channels.contains(&ch) {
                                    write_notification_response(&mut out, 0, &ch, &payload);
                                }
                            }
                            if !out.is_empty() {
                                stream.write_all(&out).await?;
                                out.clear();
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            // If a branch was deleted and recreated, re-attach and emit a resync
                            // so listeners know to refresh any commits missed during the gap.
                            if session.is_branch_current() && !listener.channels.is_empty() {
                                let branch = session.branch();
                                listener.rx = Some(listener.hub.subscribe(branch));
                                let payload = serde_json::json!({
                                    "commitId": session.store().branch_head(branch).map(|c| c.0).unwrap_or(0),
                                    "branch": branch,
                                    "resync": true,
                                    "invalidated": [],
                                    "tables": [],
                                    "ddl": false,
                                })
                                .to_string();
                                for ch in [branch_channel(branch), REACTIVE_CHANNEL.to_string()] {
                                    if listener.channels.contains(&ch) {
                                        write_notification_response(&mut out, 0, &ch, &payload);
                                    }
                                }
                                if !out.is_empty() {
                                    stream.write_all(&out).await?;
                                    out.clear();
                                }
                            } else {
                                listener.rx = None;
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
            }
        } else {
            tokio::select! {
                biased;
                reason = wait_session_ended(&tracker, &mut shutdown_rx, &mut epoch_rx, login_epoch) => {
                    let effective = if !session.is_branch_current() {
                        BRANCH_DELETED
                    } else {
                        reason
                    };
                    out.clear();
                    write_fatal_error_response(&mut out, "57P01", effective);
                    let _ = stream.write_all(&out).await;
                    break;
                }
                msg_res = next_pg_frame(&mut stream, &mut read_buf, &mut read_pos) => {
                    match msg_res {
                        Ok(Some(msg)) => msg,
                        Ok(None) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                            write_error_response(&mut out, "08P01", "invalid message length");
                            stream.write_all(&out).await?;
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        };
        // `out` can hold rows read by an earlier message, possibly after the branch was replaced
        // or its password was rotated.
        if msg_type != b'X'
            && let Some(reason) =
                current_revocation_reason(&session, &shutdown_rx, &epoch_rx, login_epoch)
        {
            out.clear();
            write_fatal_error_response(&mut out, "57P01", reason);
            stream.write_all(&out).await?;
            break;
        }

        // Allow Flush ('H') through even while skipping until Sync so pipelined clients waiting
        // on ErrorResponse before sending Sync never deadlock.
        if skip_until_sync && !matches!(msg_type, b'S' | b'X' | b'Q' | b'H') {
            continue;
        }

        match msg_type {
            // Terminate
            b'X' => break,

            // Simple Query
            b'Q' => {
                if std::mem::take(&mut skip_until_sync) {
                    if std::mem::take(&mut implicit_tx) {
                        let _ =
                            session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                        listener.rollback();
                        tracker.transaction_ended(false);
                    } else {
                        session.fail_transaction();
                    }
                }
                let (sql, _) = read_cstr_ref(&read_buf[body_start..body_end], 0);
                let stmts = match kvist_sql::parse_sql(sql) {
                    Ok(stmts) if stmts.is_empty() => vec![Statement::Empty],
                    Ok(stmts) => stmts,
                    Err(e) => {
                        session.fail_transaction();
                        tracker.parse_failed(sql, &e);
                        write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        vec![]
                    }
                };
                let queries = if stmts.is_empty() {
                    vec![]
                } else {
                    tracker.queries(sql, stmts.len())
                };
                // PostgreSQL runs a multi-statement Simple Query message inside an implicit
                // transaction block per segment (re-evaluated after explicit COMMIT/ROLLBACK).
                let mut q_implicit_tx = false;
                let mut q_failed = false;
                for (stmt_idx, stmt) in stmts.iter().enumerate() {
                    if let Some(reason) =
                        current_revocation_reason(&session, &shutdown_rx, &epoch_rx, login_epoch)
                    {
                        if q_implicit_tx {
                            let _ = session
                                .execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                            listener.rollback();
                        }
                        out.clear();
                        write_fatal_error_response(&mut out, "57P01", reason);
                        let _ = stream.write_all(&out).await;
                        return Ok(());
                    }
                    // Statements don't need a `;` between them. Then they share one text.
                    let query = queries.get(stmt_idx).or(queries.first());
                    let running = tracker.begin(query, &session);
                    if !q_implicit_tx && session.tx_status_byte() == b'I' {
                        let remaining_non_empty = stmts[stmt_idx..]
                            .iter()
                            .filter(|s| !matches!(s, Statement::Empty))
                            .count();
                        if remaining_non_empty > 1
                            && !matches!(
                                stmt,
                                Statement::Empty
                                    | Statement::Begin { .. }
                                    | Statement::Commit
                                    | Statement::Rollback { .. }
                            )
                        {
                            if let Err(e) = session.execute_stmt(
                                &Statement::Begin {
                                    isolation: None,
                                    read_only: None,
                                },
                                &[],
                            ) {
                                q_failed = true;
                                write_error_response(&mut out, e.sqlstate(), &e.to_string());
                                break;
                            }
                            q_implicit_tx = true;
                        }
                    }
                    if q_implicit_tx {
                        match stmt {
                            Statement::Begin { .. }
                            | Statement::Commit
                            | Statement::Rollback { to_savepoint: None } => {
                                q_implicit_tx = false;
                            }
                            _ => {}
                        }
                    }
                    let res = if let Statement::CopyFromStdin { .. } = stmt {
                        let frames = (&mut stream, &mut read_buf, &mut read_pos);
                        match copy_in(
                            frames,
                            &mut session,
                            &tracker,
                            stmt,
                            &mut out,
                            &mut shutdown_rx,
                            &mut epoch_rx,
                            login_epoch,
                        )
                        .await?
                        {
                            CopyOutcome::Done(res) => res,
                            CopyOutcome::Disconnected => return Ok(()),
                            CopyOutcome::Revoked(reason) => {
                                out.clear();
                                write_fatal_error_response(&mut out, "57P01", reason);
                                let _ = stream.write_all(&out).await;
                                return Ok(());
                            }
                        }
                    } else {
                        run_simple(&mut session, &mut listener, stmt, &mut out).await
                    };
                    tracker.end(running, query, &session, stmt, &res);
                    if matches!(
                        stmt,
                        Statement::Commit | Statement::Rollback { to_savepoint: None }
                    ) {
                        portals.clear();
                        unnamed_portal = None;
                    }
                    if let Err(e) = res {
                        q_failed = true;
                        write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        if q_implicit_tx {
                            let _ = session
                                .execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                            listener.rollback();
                            tracker.transaction_ended(false);
                            q_implicit_tx = false;
                        }
                        break;
                    }
                }
                if let Some(reason) =
                    current_revocation_reason(&session, &shutdown_rx, &epoch_rx, login_epoch)
                {
                    if q_implicit_tx {
                        let _ =
                            session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                        listener.rollback();
                    }
                    out.clear();
                    write_fatal_error_response(&mut out, "57P01", reason);
                    let _ = stream.write_all(&out).await;
                    return Ok(());
                }
                if !q_failed && q_implicit_tx {
                    match commit(&mut session).await {
                        Ok(tag) => {
                            tracker.transaction_ended(tag == "COMMIT");
                            if tag == "COMMIT" && session.is_branch_current() {
                                listener.commit(session.branch());
                            } else {
                                listener.rollback();
                            }
                        }
                        Err(e) => {
                            tracker.transaction_ended(false);
                            let _ = session
                                .execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                            listener.rollback();
                            write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        }
                    }
                }
                tracker.ready(&session);
                write_ready_for_query(&mut out, session.tx_status_byte());
                if !send(&mut stream, &mut out, &tracker).await? {
                    break;
                }
            }

            // Extended Query: Parse ('P')
            b'P' => {
                let body = &read_buf[body_start..body_end];
                let (stmt_name, pos) = read_cstr(body, 0);
                let (sql, pos) = read_cstr(body, pos);
                let n_oids = if pos + 2 <= body.len() {
                    i16::from_be_bytes([body[pos], body[pos + 1]]).max(0) as usize
                } else {
                    0
                };
                let mut oids = Vec::with_capacity(n_oids);
                let mut p = pos + 2;
                for _ in 0..n_oids {
                    if p + 4 <= body.len() {
                        oids.push(i32::from_be_bytes(body[p..p + 4].try_into().unwrap()));
                        p += 4;
                    }
                }

                match parse_one(&sql) {
                    Ok(stmt) => {
                        let max_param = max_param_index(&stmt);
                        if oids.len() < max_param {
                            oids.resize(max_param, 0);
                        }
                        fill_inferred_param_oids(&session, &stmt, &mut oids);
                        let ps = Arc::new(PreparedStmt {
                            fast_plan: FastPlan::compile(&session, &stmt),
                            describe: DescribeCache::new(&session, &stmt),
                            tracked: tracker.query(&sql),
                            stmt,
                            param_oids: oids,
                        });
                        prepared.insert(stmt_name.clone(), Arc::clone(&ps));
                        last_stmt_name = stmt_name;
                        last_stmt = Some(ps);
                        write_parse_complete(&mut out);
                    }
                    Err(e) => {
                        tracker.parse_failed(&sql, &e);
                        write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        skip_until_sync = true;
                    }
                }
            }

            // Extended Query: Bind ('B')
            b'B' => {
                let body = &read_buf[body_start..body_end];
                let (portal_name, pos) = read_cstr_ref(body, 0);
                let (stmt_name, mut pos) = read_cstr_ref(body, pos);
                let ps_ref: Option<&Arc<PreparedStmt>> =
                    if last_stmt.is_some() && stmt_name == last_stmt_name {
                        last_stmt.as_ref()
                    } else {
                        let found = prepared.get(stmt_name);
                        if let Some(arc) = found {
                            last_stmt_name.clear();
                            last_stmt_name.push_str(stmt_name);
                            last_stmt = Some(Arc::clone(arc));
                            last_stmt.as_ref()
                        } else {
                            None
                        }
                    };
                let Some(ps) = ps_ref else {
                    write_error_response(
                        &mut out,
                        "26000",
                        &format!("prepared statement \"{stmt_name}\" does not exist"),
                    );
                    skip_until_sync = true;
                    continue;
                };

                // Reuse existing unnamed portal buffers to avoid per-query heap allocations!
                let mut reusable_portal = if portal_name.is_empty() {
                    unnamed_portal.take()
                } else {
                    None
                };

                let res = (|| -> Result<Portal, SqlError> {
                    let n_pfmts = read_i16(body, &mut pos)?.max(0) as usize;
                    let mut pfmts_stack = [0i16; 8];
                    let mut pfmts_vec = Vec::new();
                    if n_pfmts <= 8 {
                        for item in pfmts_stack.iter_mut().take(n_pfmts) {
                            *item = read_i16(body, &mut pos)?;
                        }
                    } else {
                        pfmts_vec.reserve(n_pfmts);
                        for _ in 0..n_pfmts {
                            pfmts_vec.push(read_i16(body, &mut pos)?);
                        }
                    }
                    let pfmts: &[i16] = if n_pfmts <= 8 {
                        &pfmts_stack[..n_pfmts]
                    } else {
                        &pfmts_vec
                    };

                    let n_params = usize::from(read_i16(body, &mut pos)? as u16);
                    let use_fast_i64 = ps.fast_plan.is_some()
                        && n_params <= 8
                        && n_params <= ps.param_oids.len()
                        && ps.param_oids[..n_params].iter().all(|&o| {
                            matches!(o, 20 | 21 | 23) // Int8 | Int2 | Int4
                        });

                    let mut fast_i64_params = [None; 8];
                    let mut fast_i64_valid = use_fast_i64;
                    let mut params = reusable_portal
                        .as_mut()
                        .map(|p| {
                            p.params.clear();
                            std::mem::take(&mut p.params)
                        })
                        .unwrap_or_else(|| {
                            if use_fast_i64 {
                                Vec::new()
                            } else {
                                Vec::with_capacity(n_params)
                            }
                        });

                    if use_fast_i64 {
                        for i in 0..n_params {
                            let plen = read_i32(body, &mut pos)?;
                            let fmt = if pfmts.len() == 1 {
                                pfmts[0]
                            } else {
                                *pfmts.get(i).unwrap_or(&0)
                            };
                            let oid = *ps.param_oids.get(i).unwrap_or(&0);
                            if plen < 0 {
                                fast_i64_params[i] = None;
                            } else {
                                let end = pos + plen as usize;
                                if end > body.len() {
                                    return Err(SqlError::invalid_value(
                                        "truncated bind parameter",
                                    ));
                                }
                                let raw = &body[pos..end];
                                pos = end;
                                let parsed = if fmt == 0 {
                                    parse_i64_fast(raw)
                                } else {
                                    match (oid, raw.len()) {
                                        (21, 2) => {
                                            Some(i16::from_be_bytes([raw[0], raw[1]]) as i64)
                                        }
                                        (23, 4) => {
                                            Some(i32::from_be_bytes(raw.try_into().unwrap()) as i64)
                                        }
                                        (20, 8) => {
                                            Some(i64::from_be_bytes(raw.try_into().unwrap()))
                                        }
                                        _ => None,
                                    }
                                };
                                match parsed {
                                    Some(n) => fast_i64_params[i] = Some(n),
                                    None => {
                                        fast_i64_valid = false;
                                        params.reserve(n_params);
                                        for slot in fast_i64_params.iter().take(i) {
                                            params.push(match slot {
                                                Some(v) => Value::Int64(*v),
                                                None => Value::Null,
                                            });
                                        }
                                        params.push(decode_param(Some(raw), fmt, oid)?);
                                        for j in (i + 1)..n_params {
                                            let plen2 = read_i32(body, &mut pos)?;
                                            let fmt2 = if pfmts.len() == 1 {
                                                pfmts[0]
                                            } else {
                                                *pfmts.get(j).unwrap_or(&0)
                                            };
                                            let oid2 = *ps.param_oids.get(j).unwrap_or(&0);
                                            if plen2 < 0 {
                                                params.push(Value::Null);
                                            } else {
                                                let end2 = pos + plen2 as usize;
                                                if end2 > body.len() {
                                                    return Err(SqlError::invalid_value(
                                                        "truncated bind parameter",
                                                    ));
                                                }
                                                let val = decode_param(
                                                    Some(&body[pos..end2]),
                                                    fmt2,
                                                    oid2,
                                                )?;
                                                pos = end2;
                                                params.push(val);
                                            }
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    } else {
                        params.reserve(n_params);
                        for i in 0..n_params {
                            let plen = read_i32(body, &mut pos)?;
                            let fmt = if pfmts.len() == 1 {
                                pfmts[0]
                            } else {
                                *pfmts.get(i).unwrap_or(&0)
                            };
                            let oid = *ps.param_oids.get(i).unwrap_or(&0);
                            if plen < 0 {
                                params.push(Value::Null);
                            } else {
                                let end = pos + plen as usize;
                                if end > body.len() {
                                    return Err(SqlError::invalid_value(
                                        "truncated bind parameter",
                                    ));
                                }
                                let val = decode_param(Some(&body[pos..end]), fmt, oid)?;
                                pos = end;
                                params.push(val);
                            }
                        }
                    }

                    let n_rfmts = read_i16(body, &mut pos)?.max(0) as usize;
                    let mut rfmts = reusable_portal
                        .as_mut()
                        .map(|p| {
                            p.result_formats.clear();
                            std::mem::take(&mut p.result_formats)
                        })
                        .unwrap_or_else(|| Vec::with_capacity(n_rfmts));
                    for _ in 0..n_rfmts {
                        rfmts.push(read_i16(body, &mut pos)?);
                    }

                    // For unnamed portal fast-path, reuse existing Portal shell with ZERO Arc::clone
                    // when rebinding the same prepared statement!
                    if let Some(mut old) = reusable_portal
                        && portal_name.is_empty()
                    {
                        if !Arc::ptr_eq(&old.ps, ps) {
                            old.ps = Arc::clone(ps);
                        }
                        old.params = params;
                        old.param_count = n_params;
                        old.result_formats = rfmts;
                        old.fast_i64_params = fast_i64_params;
                        old.fast_i64_valid = fast_i64_valid;
                        old.state = PortalState::Pending;
                        return Ok(old);
                    }

                    Ok(Portal {
                        ps: Arc::clone(ps),
                        params,
                        param_count: n_params,
                        result_formats: rfmts,
                        fast_i64_params,
                        fast_i64_valid,
                        state: PortalState::Pending,
                    })
                })();

                match res {
                    Ok(portal) => {
                        if portal_name.is_empty() {
                            unnamed_portal = Some(portal);
                        } else {
                            portals.insert(portal_name.to_string(), portal);
                        }
                        write_bind_complete(&mut out);
                    }
                    Err(e) => {
                        tracker.bind_failed(ps.tracked.as_ref(), &e);
                        write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        skip_until_sync = true;
                    }
                }
            }

            // Extended Query: Describe ('D')
            b'D' => {
                let body = &read_buf[body_start..body_end];
                if body.is_empty() {
                    continue;
                }
                let kind = body[0];
                let (name, _) = read_cstr_ref(body, 1);
                session.refresh_catalog();
                if kind == b'S' {
                    if let Some(ps) = prepared.get(name) {
                        write_parameter_description(&mut out, &ps.param_oids);
                        ps.describe(&session, &[0], &mut out);
                    } else {
                        write_error_response(
                            &mut out,
                            "26000",
                            &format!("prepared statement \"{name}\" does not exist"),
                        );
                        skip_until_sync = true;
                    }
                } else if kind == b'P' {
                    let portal_opt = if name.is_empty() {
                        unnamed_portal.as_ref()
                    } else {
                        portals.get(name)
                    };
                    if let Some(portal) = portal_opt {
                        portal
                            .ps
                            .describe(&session, &portal.result_formats, &mut out);
                    } else {
                        write_error_response(
                            &mut out,
                            "34000",
                            &format!("portal \"{name}\" does not exist"),
                        );
                        skip_until_sync = true;
                    }
                }
            }

            // Extended Query: Execute ('E')
            b'E' => {
                let body = &read_buf[body_start..body_end];
                let (portal_name, pos_after_name) = read_cstr_ref(body, 0);
                let max_rows = if pos_after_name + 4 <= body.len() {
                    i32::from_be_bytes(body[pos_after_name..pos_after_name + 4].try_into().unwrap())
                        .max(0) as usize
                } else {
                    0
                };
                let portal_name = portal_name.to_string();
                let portal_opt = if portal_name.is_empty() {
                    unnamed_portal.as_mut()
                } else {
                    portals.get_mut(&portal_name)
                };
                let Some(portal) = portal_opt else {
                    write_error_response(
                        &mut out,
                        "34000",
                        &format!("portal \"{portal_name}\" does not exist"),
                    );
                    skip_until_sync = true;
                    continue;
                };

                let ps = Arc::clone(&portal.ps);
                // Fetching more rows of a portal is not another call of its query.
                let running = if matches!(portal.state, PortalState::Pending) {
                    tracker.begin(ps.tracked.as_ref(), &session)
                } else {
                    None
                };
                // For pipelined Extended Queries (not immediately followed by Sync 'S') or
                // mutating queries requesting binary output (where post-Execute binary encoding
                // could fail), open an implicit transaction until Sync ('S'). Plain single
                // Execute+Sync stays on the autocommit path so READ COMMITTED retries (40001),
                // session `track_reads`, and prepared PK lookup fast paths keep working.
                let next_is_sync = read_pos < read_buf.len() && read_buf[read_pos] == b'S';
                let stmt_is_mutating = match &ps.stmt {
                    Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => true,
                    Statement::Query(q) => q.with.iter().any(|c| {
                        matches!(
                            c.body,
                            kvist_sql::ast::CteBody::Insert(_)
                                | kvist_sql::ast::CteBody::Update(_)
                                | kvist_sql::ast::CteBody::Delete(_)
                        )
                    }),
                    _ => false,
                };
                let binary_mutating = portal.result_formats.contains(&1) && stmt_is_mutating;
                let stmt_forbids_tx = matches!(
                    &ps.stmt,
                    Statement::Begin { .. }
                        | Statement::Commit
                        | Statement::Rollback { .. }
                        | Statement::Vacuum
                        | Statement::CreateDatabase { .. }
                        | Statement::DropDatabase { .. }
                        | Statement::Empty
                );
                if (!next_is_sync || binary_mutating)
                    && !stmt_forbids_tx
                    && session.tx_status_byte() == b'I'
                    && !implicit_tx
                {
                    if let Err(e) = session.execute_stmt(
                        &Statement::Begin {
                            isolation: None,
                            read_only: None,
                        },
                        &[],
                    ) {
                        write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        skip_until_sync = true;
                        continue;
                    }
                    implicit_tx = true;
                }
                if implicit_tx {
                    match &ps.stmt {
                        Statement::Begin { .. }
                        | Statement::Commit
                        | Statement::Rollback { to_savepoint: None } => {
                            implicit_tx = false;
                        }
                        _ => {}
                    }
                }

                let res = if let Statement::CopyFromStdin { .. } = &ps.stmt {
                    let frames = (&mut stream, &mut read_buf, &mut read_pos);
                    match copy_in(
                        frames,
                        &mut session,
                        &tracker,
                        &ps.stmt,
                        &mut out,
                        &mut shutdown_rx,
                        &mut epoch_rx,
                        login_epoch,
                    )
                    .await?
                    {
                        CopyOutcome::Done(res) => res,
                        CopyOutcome::Disconnected => return Ok(()),
                        CopyOutcome::Revoked(reason) => {
                            out.clear();
                            write_fatal_error_response(&mut out, "57P01", reason);
                            let _ = stream.write_all(&out).await;
                            return Ok(());
                        }
                    }
                } else {
                    run_portal(&mut session, &mut listener, portal, max_rows, &mut out).await
                };
                tracker.end(running, ps.tracked.as_ref(), &session, &ps.stmt, &res);
                if matches!(
                    &ps.stmt,
                    Statement::Commit | Statement::Rollback { to_savepoint: None }
                ) {
                    portals.clear();
                    unnamed_portal = None;
                }
                if let Some(reason) =
                    current_revocation_reason(&session, &shutdown_rx, &epoch_rx, login_epoch)
                {
                    out.clear();
                    write_fatal_error_response(&mut out, "57P01", reason);
                    let _ = stream.write_all(&out).await;
                    return Ok(());
                }
                if let Err(e) = res {
                    write_error_response(&mut out, e.sqlstate(), &e.to_string());
                    skip_until_sync = true;
                }
            }

            // Close ('C')
            b'C' => {
                let body = &read_buf[body_start..body_end];
                if !body.is_empty() {
                    let kind = body[0];
                    let (name, _) = read_cstr_ref(body, 1);
                    if kind == b'S' {
                        prepared.remove(name);
                        if last_stmt_name == name {
                            last_stmt = None;
                            last_stmt_name.clear();
                        }
                    } else if kind == b'P' {
                        if name.is_empty() {
                            unnamed_portal = None;
                        } else {
                            portals.remove(name);
                        }
                    }
                }
                write_close_complete(&mut out);
            }

            // Flush ('H')
            b'H' => {
                if !send(&mut stream, &mut out, &tracker).await? {
                    break;
                }
            }

            // The rest of a `COPY` that failed.
            b'd' | b'c' | b'f' => {}

            // Sync ('S')
            b'S' => {
                let had_error = std::mem::take(&mut skip_until_sync);
                if std::mem::take(&mut implicit_tx) {
                    if had_error {
                        let _ =
                            session.execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                        listener.rollback();
                        tracker.transaction_ended(false);
                    } else {
                        match commit(&mut session).await {
                            Ok(tag) => {
                                tracker.transaction_ended(tag == "COMMIT");
                                if tag == "COMMIT" && session.is_branch_current() {
                                    listener.commit(session.branch());
                                } else {
                                    listener.rollback();
                                }
                            }
                            Err(e) => {
                                tracker.transaction_ended(false);
                                let _ = session
                                    .execute_stmt(&Statement::Rollback { to_savepoint: None }, &[]);
                                listener.rollback();
                                write_error_response(&mut out, e.sqlstate(), &e.to_string());
                            }
                        }
                    }
                    portals.clear();
                    unnamed_portal = None;
                } else if had_error {
                    session.fail_transaction();
                }
                tracker.ready(&session);
                write_ready_for_query(&mut out, session.tx_status_byte());
                if !send(&mut stream, &mut out, &tracker).await? {
                    break;
                }
            }

            other => {
                warn!(msg_type = %(other as char), "unsupported pgwire message");
                write_error_response(
                    &mut out,
                    "0A000",
                    &format!("unsupported frontend message '{}'", other as char),
                );
                tracker.ready(&session);
                write_ready_for_query(&mut out, session.tx_status_byte());
                if !send(&mut stream, &mut out, &tracker).await? {
                    break;
                }
            }
        }
    }

    Ok(())
}

struct Startup {
    stream: WireStream,
    database: String,
    user: String,
    route: Option<String>,
    settings: Vec<(String, String)>,
    /// Address of the client behind the proxy.
    proxied_for: Option<String>,
}

/// Settings a client can choose when it connects.
const STARTUP_SETTINGS: [&str; 3] = ["statement_timeout", "lock_timeout", "application_name"];

/// Startup parameter in which `kvist-proxy` passes on who it connects for.
pub const CLIENT_ADDR_PARAM: &str = "kvist.client_addr";

async fn read_startup(
    mut stream: WireStream,
    tls: Option<TlsAcceptor>,
) -> std::io::Result<Option<Startup>> {
    for _ in 0..4 {
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let total_len = u32::from_be_bytes(len_buf) as usize;
        if !(8..=16 * 1024).contains(&total_len) {
            return Ok(None);
        }
        let mut body = vec![0u8; total_len - 4];
        stream.read_exact(&mut body).await?;
        let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);

        match code {
            SSL_REQUEST_CODE => {
                if let Some(acceptor) = &tls {
                    match stream {
                        WireStream::Plain(mut raw_tcp) => {
                            raw_tcp.write_all(b"S").await?;
                            let tls_stream = acceptor.accept(raw_tcp).await?;
                            stream = WireStream::Tls(Box::new(tls_stream));
                            continue;
                        }
                        WireStream::Tls(_) | WireStream::Local(_) => return Ok(None),
                    }
                } else {
                    stream.write_all(b"N").await?;
                    continue;
                }
            }
            GSS_REQUEST_CODE => {
                stream.write_all(b"N").await?;
                continue;
            }
            CANCEL_REQUEST_CODE => {
                let int = |at: usize| {
                    let b = body.get(at..at + 4)?;
                    Some(i32::from_be_bytes(b.try_into().ok()?))
                };
                // PostgreSQL never tells the client whether the key was right either.
                if let (Some(pid), Some(secret)) = (int(4), int(8))
                    && let Some(i) = CANCEL_KEYS.lock().unwrap().get(&(pid, secret))
                {
                    i.cancel();
                }
                return Ok(None);
            }
            PROTOCOL_V3_0 => {
                let mut pos = 4;
                let mut user = "postgres".to_string();
                let mut database = "postgres".to_string();
                let mut route: Option<String> = None;
                let mut settings = Vec::new();
                let mut proxied_for = None;

                while pos < body.len() && body[pos] != 0 {
                    let (k, p2) = read_cstr(&body, pos);
                    let (v, p3) = read_cstr(&body, p2);
                    pos = p3;
                    match k.as_str() {
                        "user" => {
                            if let Some((real_u, br)) = v.split_once('@')
                                && !real_u.is_empty()
                                && !br.is_empty()
                            {
                                user = real_u.to_string();
                                if route.is_none() {
                                    route = Some(br.to_string());
                                }
                            } else {
                                user = v;
                            }
                        }
                        "database" => database = v,
                        "options" => {
                            for tok in v.split_whitespace() {
                                // `-c name=value`, `-cname=value` or `--name=value`
                                let opt = tok.trim_start_matches("--").trim_start_matches("-c");
                                if let Some(br) = opt
                                    .strip_prefix("endpoint=")
                                    .or_else(|| opt.strip_prefix("kvist.branch="))
                                    && !br.is_empty()
                                {
                                    route = Some(br.to_string());
                                }
                                if let Some((name, value)) = opt.split_once('=')
                                    && STARTUP_SETTINGS.contains(&name)
                                {
                                    settings.push((name.to_string(), value.to_string()));
                                }
                            }
                        }
                        CLIENT_ADDR_PARAM => proxied_for = Some(v),
                        k if STARTUP_SETTINGS.contains(&k) => settings.push((k.to_string(), v)),
                        _ => {}
                    }
                }
                return Ok(Some(Startup {
                    stream,
                    database,
                    user,
                    route,
                    settings,
                    proxied_for,
                }));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn read_cstr(buf: &[u8], start: usize) -> (String, usize) {
    if start >= buf.len() {
        return (String::new(), buf.len());
    }
    match buf[start..].iter().position(|&b| b == 0) {
        Some(rel) => (
            String::from_utf8_lossy(&buf[start..start + rel]).to_string(),
            start + rel + 1,
        ),
        None => (
            String::from_utf8_lossy(&buf[start..]).to_string(),
            buf.len(),
        ),
    }
}

fn read_i16(buf: &[u8], pos: &mut usize) -> Result<i16, SqlError> {
    if *pos + 2 > buf.len() {
        return Err(SqlError::invalid_value("truncated i16 in wire message"));
    }
    let v = i16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

fn read_i32(buf: &[u8], pos: &mut usize) -> Result<i32, SqlError> {
    if *pos + 4 > buf.len() {
        return Err(SqlError::invalid_value("truncated i32 in wire message"));
    }
    let v = i32::from_be_bytes(buf[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

/// `(qualifier, column_name, data_type, hidden_in_star)`
/// Right-hand `USING (col)` columns are marked `hidden_in_star = true` so unqualified `SELECT *`
/// emits the merged column once while `b.*` and `b.id` still resolve cleanly.
type ScopedCol = (Option<String>, String, DataType, bool);

fn collect_select_scoped_cols(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    sel: &kvist_sql::ast::SelectStmt,
    cte_schemas: &HashMap<String, Vec<ColumnInfo>>,
) -> Vec<ScopedCol> {
    let db_pref = kvist_sql::catalog::db_namespace_prefix(session.database());
    let scoped = kvist_sql::catalog::DbScopedView {
        inner: snap,
        prefix: &db_pref,
    };
    let mut tbl_cols: Vec<ScopedCol> = Vec::new();
    let push_factor = |tf: &TableFactor, tbl_cols: &mut Vec<ScopedCol>| match tf {
        TableFactor::Table {
            schema,
            name,
            alias,
            ..
        } => {
            let qual = Some(alias.clone().unwrap_or_else(|| name.clone()));
            if schema.is_none()
                && let Some(cc) = cte_schemas.get(&name.to_ascii_lowercase())
            {
                for c in cc {
                    tbl_cols.push((qual.clone(), c.name.clone(), c.data_type.clone(), false));
                }
            } else if let Ok(Some(vt)) = kvist_sql::pg_catalog::resolve_virtual_table(
                &scoped,
                snap,
                schema.as_deref(),
                name,
                session.database(),
            ) {
                for c in vt.columns {
                    tbl_cols.push((qual.clone(), c.name, c.data_type, false));
                }
            } else if let Ok(Some(t)) = session.resolve_table_cached(schema.as_deref(), name) {
                for c in &t.columns {
                    tbl_cols.push((qual.clone(), c.name.clone(), c.data_type.clone(), false));
                }
            }
        }
        TableFactor::Subquery {
            query: sq,
            alias,
            col_aliases,
            ..
        } => {
            let qual = alias.clone();
            let scols = describe_query_columns(session, snap, sq);
            for (i, c) in scols.into_iter().enumerate() {
                let cname = col_aliases.get(i).cloned().unwrap_or(c.name);
                tbl_cols.push((qual.clone(), cname, c.data_type, false));
            }
        }
        TableFactor::GenerateSeries { start, alias, .. } => {
            let start_dt = infer_describe_type(session, snap, start, &[]);
            let out_dt = match start_dt {
                DataType::Timestamp | DataType::Timestamptz | DataType::Date => {
                    DataType::Timestamptz
                }
                _ => DataType::Int8,
            };
            let cname = alias.clone().unwrap_or_else(|| "generate_series".into());
            tbl_cols.push((alias.clone(), cname, out_dt, false));
        }
        TableFactor::Unnest {
            exprs,
            with_ordinality,
            alias,
            col_aliases,
            ..
        } => {
            for (i, expr) in exprs.iter().enumerate() {
                let cname = col_aliases.get(i).cloned().unwrap_or_else(|| {
                    if exprs.len() == 1 {
                        alias.clone().unwrap_or_else(|| "unnest".into())
                    } else {
                        format!("unnest{}", i + 1)
                    }
                });
                let elem_dt = match infer_describe_type(session, snap, expr, tbl_cols) {
                    DataType::Array(inner) => *inner,
                    other => other,
                };
                tbl_cols.push((alias.clone(), cname, elem_dt, false));
            }
            if *with_ordinality {
                let cname = col_aliases
                    .get(exprs.len())
                    .cloned()
                    .unwrap_or_else(|| "ordinality".into());
                tbl_cols.push((alias.clone(), cname, DataType::Int8, false));
            }
        }
    };
    for tf in &sel.from {
        push_factor(tf, &mut tbl_cols);
    }
    for j in &sel.joins {
        let left = tbl_cols.len();
        push_factor(&j.right, &mut tbl_cols);
        // Columns merged by `USING` come first for unqualified `*`; keep the right-hand
        // column hidden from `*` so `b.*` and `b.id` still resolve accurately.
        for (i, name) in j.using.iter().enumerate() {
            let named = |c: &ScopedCol| !c.3 && c.1.eq_ignore_ascii_case(name);
            if let Some(l) = tbl_cols[..left].iter().position(named)
                && let Some(r) = tbl_cols[left..].iter().position(named)
            {
                tbl_cols[left + r].3 = true;
                let col = tbl_cols.remove(l);
                tbl_cols.insert(i, col);
            }
        }
    }
    tbl_cols
}

fn describe_query_columns(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    q: &kvist_sql::ast::Query,
) -> Vec<ColumnInfo> {
    let mut cte_schemas: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
    for cte in &q.with {
        let mut cols = match &cte.body {
            kvist_sql::ast::CteBody::Query(cq) => describe_query_columns(session, snap, cq),
            kvist_sql::ast::CteBody::Insert(ins) => {
                describe_statement_columns(session, &Statement::Insert((**ins).clone()))
            }
            kvist_sql::ast::CteBody::Update(upd) => {
                describe_statement_columns(session, &Statement::Update((**upd).clone()))
            }
            kvist_sql::ast::CteBody::Delete(del) => {
                describe_statement_columns(session, &Statement::Delete((**del).clone()))
            }
        };
        for (i, cn) in cte.columns.iter().enumerate() {
            if let Some(c) = cols.get_mut(i) {
                c.name = cn.clone();
            }
        }
        cte_schemas.insert(cte.name.to_ascii_lowercase(), cols);
    }

    let mut cur = &q.body;
    loop {
        match cur {
            SetExpr::Select(sel) => {
                let tbl_cols = collect_select_scoped_cols(session, snap, sel, &cte_schemas);
                return resolve_projection_schema(session, snap, &sel.projection, &tbl_cols);
            }
            SetExpr::Query(inner) => {
                return describe_query_columns(session, snap, inner);
            }
            SetExpr::Union { left, .. }
            | SetExpr::Intersect { left, .. }
            | SetExpr::Except { left, .. } => {
                cur = left;
            }
            SetExpr::Values(rows) => {
                let first = rows.first().cloned().unwrap_or_default();
                return first
                    .iter()
                    .enumerate()
                    .map(|(i, e)| ColumnInfo {
                        name: format!("column{}", i + 1),
                        data_type: infer_describe_type(session, snap, e, &[]),
                    })
                    .collect();
            }
        }
    }
}

/// Infer output columns for `Describe` on prepared statements before execution!
fn describe_statement_columns(session: &Session, stmt: &Statement) -> Vec<ColumnInfo> {
    let Ok(snap) = session.store().read_branch(session.branch()) else {
        return Vec::new();
    };
    match stmt {
        Statement::Query(q) => describe_query_columns(session, &snap, q),
        Statement::Insert(ins) if !ins.returning.is_empty() => {
            if let Ok(Some(t)) = session.resolve_table_cached(ins.schema.as_deref(), &ins.table) {
                let qual = Some(ins.table.clone());
                let cols: Vec<ScopedCol> = t
                    .columns
                    .iter()
                    .map(|c| (qual.clone(), c.name.clone(), c.data_type.clone(), false))
                    .collect();
                resolve_projection_schema(session, &snap, &ins.returning, &cols)
            } else {
                Vec::new()
            }
        }
        Statement::Update(upd) if !upd.returning.is_empty() => {
            if let Ok(Some(t)) = session.resolve_table_cached(upd.schema.as_deref(), &upd.table) {
                let qual = Some(upd.alias.clone().unwrap_or_else(|| upd.table.clone()));
                let cols: Vec<ScopedCol> = t
                    .columns
                    .iter()
                    .map(|c| (qual.clone(), c.name.clone(), c.data_type.clone(), false))
                    .collect();
                resolve_projection_schema(session, &snap, &upd.returning, &cols)
            } else {
                Vec::new()
            }
        }
        Statement::Delete(del) if !del.returning.is_empty() => {
            if let Ok(Some(t)) = session.resolve_table_cached(del.schema.as_deref(), &del.table) {
                let qual = Some(del.alias.clone().unwrap_or_else(|| del.table.clone()));
                let cols: Vec<ScopedCol> = t
                    .columns
                    .iter()
                    .map(|c| (qual.clone(), c.name.clone(), c.data_type.clone(), false))
                    .collect();
                resolve_projection_schema(session, &snap, &del.returning, &cols)
            } else {
                Vec::new()
            }
        }
        Statement::Show { name } => vec![ColumnInfo {
            name: name.clone(),
            data_type: DataType::Text,
        }],
        Statement::Explain { .. } => vec![ColumnInfo {
            name: "QUERY PLAN".into(),
            data_type: DataType::Text,
        }],
        _ => Vec::new(),
    }
}

fn lookup_scoped_col_type(expr: &Expr, tbl_cols: &[ScopedCol]) -> Option<DataType> {
    match expr {
        Expr::Identifier(c) => tbl_cols
            .iter()
            .find(|(_, n, _, _)| n.eq_ignore_ascii_case(c))
            .map(|(_, _, d, _)| d.clone()),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [c] => tbl_cols
                .iter()
                .find(|(_, n, _, _)| n.eq_ignore_ascii_case(c))
                .map(|(_, _, d, _)| d.clone()),
            [.., qual, col] => tbl_cols
                .iter()
                .find(|(q, n, _, _)| {
                    q.as_deref().is_some_and(|qn| qn.eq_ignore_ascii_case(qual))
                        && n.eq_ignore_ascii_case(col)
                })
                .map(|(_, _, d, _)| d.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn infer_describe_type(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    expr: &Expr,
    tbl_cols: &[ScopedCol],
) -> DataType {
    match expr {
        Expr::Literal(v) => v.data_type(),
        Expr::Cast { data_type, .. } => data_type.clone(),
        Expr::Subquery(sq) => describe_query_columns(session, snap, sq)
            .into_iter()
            .next()
            .map(|c| c.data_type)
            .unwrap_or(DataType::Text),
        Expr::Identifier(_) | Expr::CompoundIdent(_) => {
            lookup_scoped_col_type(expr, tbl_cols).unwrap_or(DataType::Text)
        }
        Expr::Binary { left, op, right } => match op {
            kvist_sql::ast::BinaryOp::Eq
            | kvist_sql::ast::BinaryOp::Neq
            | kvist_sql::ast::BinaryOp::Lt
            | kvist_sql::ast::BinaryOp::Lte
            | kvist_sql::ast::BinaryOp::Gt
            | kvist_sql::ast::BinaryOp::Gte
            | kvist_sql::ast::BinaryOp::And
            | kvist_sql::ast::BinaryOp::Or
            | kvist_sql::ast::BinaryOp::Like
            | kvist_sql::ast::BinaryOp::ILike
            | kvist_sql::ast::BinaryOp::RegexMatch
            | kvist_sql::ast::BinaryOp::RegexIMatch
            | kvist_sql::ast::BinaryOp::RegexNotMatch
            | kvist_sql::ast::BinaryOp::RegexNotIMatch
            | kvist_sql::ast::BinaryOp::JsonContains
            | kvist_sql::ast::BinaryOp::ContainedBy
            | kvist_sql::ast::BinaryOp::JsonKeyExists
            | kvist_sql::ast::BinaryOp::JsonKeyAny
            | kvist_sql::ast::BinaryOp::JsonKeyAll => DataType::Bool,
            kvist_sql::ast::BinaryOp::JsonGet | kvist_sql::ast::BinaryOp::JsonPath => {
                DataType::Jsonb
            }
            kvist_sql::ast::BinaryOp::VecCosine | kvist_sql::ast::BinaryOp::VecIp => {
                DataType::Float8
            }
            kvist_sql::ast::BinaryOp::Concat
            | kvist_sql::ast::BinaryOp::ArrayOverlap
            | kvist_sql::ast::BinaryOp::VecL2
            | kvist_sql::ast::BinaryOp::TsMatch => {
                let lt = infer_describe_type(session, snap, left, tbl_cols);
                let rt = infer_describe_type(session, snap, right, tbl_cols);
                kvist_sql::tsearch::functions::operator_type(*op, &lt, &rt).unwrap_or(match op {
                    kvist_sql::ast::BinaryOp::ArrayOverlap => DataType::Bool,
                    kvist_sql::ast::BinaryOp::VecL2 => DataType::Float8,
                    _ => DataType::Text,
                })
            }
            kvist_sql::ast::BinaryOp::BitAnd | kvist_sql::ast::BinaryOp::BitOr => DataType::Int8,
            kvist_sql::ast::BinaryOp::Add
            | kvist_sql::ast::BinaryOp::Sub
            | kvist_sql::ast::BinaryOp::Mul
            | kvist_sql::ast::BinaryOp::Div
            | kvist_sql::ast::BinaryOp::Mod => {
                let lt = infer_describe_type(session, snap, left, tbl_cols);
                let rt = infer_describe_type(session, snap, right, tbl_cols);
                match (&lt, &rt, op) {
                    (
                        DataType::Timestamp | DataType::Timestamptz,
                        DataType::Timestamp | DataType::Timestamptz,
                        kvist_sql::ast::BinaryOp::Sub,
                    ) => DataType::Interval,
                    (DataType::Timestamp | DataType::Timestamptz, DataType::Interval, _)
                    | (DataType::Interval, DataType::Timestamp | DataType::Timestamptz, _) => {
                        DataType::Timestamptz
                    }
                    (DataType::Date, DataType::Date, kvist_sql::ast::BinaryOp::Sub) => {
                        DataType::Int4
                    }
                    (
                        DataType::Date,
                        DataType::Int2 | DataType::Int4 | DataType::Int8,
                        kvist_sql::ast::BinaryOp::Add | kvist_sql::ast::BinaryOp::Sub,
                    )
                    | (
                        DataType::Int2 | DataType::Int4 | DataType::Int8,
                        DataType::Date,
                        kvist_sql::ast::BinaryOp::Add,
                    ) => DataType::Date,
                    (DataType::Date, DataType::Interval, _)
                    | (DataType::Interval, DataType::Date, _) => DataType::Timestamptz,
                    (DataType::Interval, _, _) | (_, DataType::Interval, _) => DataType::Interval,
                    (DataType::Float4 | DataType::Float8, _, _)
                    | (_, DataType::Float4 | DataType::Float8, _) => DataType::Float8,
                    (DataType::Numeric, _, _) | (_, DataType::Numeric, _) => DataType::Numeric,
                    _ => DataType::Int8,
                }
            }
            _ => DataType::Text,
        },
        Expr::IsNull { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::AnyAll { .. }
        | Expr::Exists { .. } => DataType::Bool,
        Expr::ArrayLiteral(items) => {
            let inner = items
                .first()
                .map(|e| infer_describe_type(session, snap, e, tbl_cols))
                .unwrap_or(DataType::Text);
            DataType::Array(Box::new(inner))
        }
        Expr::Case {
            when_then,
            else_expr,
            ..
        } => {
            let mut acc: Option<DataType> = None;
            for e in when_then
                .iter()
                .map(|(_, t)| t)
                .chain(else_expr.as_deref())
                .filter(|e| !matches!(e, Expr::Literal(Value::Null)))
            {
                let dt = infer_describe_type(session, snap, e, tbl_cols);
                acc = Some(match acc {
                    None => dt,
                    Some(prev) => promote_describe_type(prev, dt),
                });
            }
            acc.unwrap_or(DataType::Text)
        }
        Expr::Subscript { expr: arr, .. } => {
            match infer_describe_type(session, snap, arr, tbl_cols) {
                DataType::Array(inner) => *inner,
                other => other,
            }
        }
        Expr::Function { name, .. }
            if kvist_sql::tsearch::functions::result_type(&name.to_ascii_lowercase()).is_some() =>
        {
            kvist_sql::tsearch::functions::result_type(&name.to_ascii_lowercase())
                .unwrap_or(DataType::Text)
        }
        Expr::Function { name, args, .. } => match name.to_ascii_lowercase().as_str() {
            "count"
            | "row_number"
            | "rank"
            | "dense_rank"
            | "ntile"
            | "pg_database_size"
            | "pg_total_relation_size"
            | "pg_relation_size"
            | "pg_table_size"
            | "pg_backend_pid"
            | "length"
            | "char_length"
            | "octet_length"
            | "position"
            | "strpos"
            | "array_length"
            | "array_upper"
            | "array_lower"
            | "cardinality"
            | "generate_subscripts"
            | "kvist_current_commit"
            | "kvist_last_commit"
            | "kvist_unregister_read_sets_by_prefix" => DataType::Int8,
            "unnest" => match args
                .first()
                .map(|a| infer_describe_type(session, snap, a, tbl_cols))
            {
                Some(DataType::Array(inner)) => *inner,
                Some(other) => other,
                None => DataType::Text,
            },
            "sum" => match args
                .first()
                .map(|a| infer_describe_type(session, snap, a, tbl_cols))
            {
                Some(DataType::Float4 | DataType::Float8) => DataType::Float8,
                Some(DataType::Numeric) => DataType::Numeric,
                _ => DataType::Int8,
            },
            "min" | "max" | "first_value" | "last_value" | "nth_value" | "lag" | "lead" => args
                .first()
                .map(|a| infer_describe_type(session, snap, a, tbl_cols))
                .unwrap_or(DataType::Text),
            "avg" => match args
                .first()
                .map(|a| infer_describe_type(session, snap, a, tbl_cols))
            {
                Some(DataType::Numeric) => DataType::Numeric,
                _ => DataType::Float8,
            },
            "round" | "trunc" | "abs" | "ceil" | "ceiling" | "floor" => {
                match args
                    .first()
                    .map(|a| infer_describe_type(session, snap, a, tbl_cols))
                {
                    Some(DataType::Numeric) => DataType::Numeric,
                    Some(DataType::Int2 | DataType::Int4 | DataType::Int8)
                        if name.eq_ignore_ascii_case("abs") =>
                    {
                        DataType::Int8
                    }
                    _ => DataType::Float8,
                }
            }
            "bm25_score" | "rrf_score" | "sqrt" | "random" | "extract" | "date_part"
            | "percent_rank" | "cume_dist" => DataType::Float8,
            "json_agg" | "jsonb_agg" | "json_object_agg" | "jsonb_object_agg"
            | "json_build_object" | "jsonb_build_object" | "json_build_array"
            | "jsonb_build_array" | "to_json" | "to_jsonb" | "row_to_json" => DataType::Jsonb,
            "pg_is_in_recovery"
            | "pg_table_is_visible"
            | "pg_type_is_visible"
            | "pg_try_advisory_lock"
            | "pg_try_advisory_xact_lock"
            | "pg_advisory_unlock"
            | "has_schema_privilege"
            | "has_table_privilege"
            | "has_database_privilege"
            | "has_sequence_privilege"
            | "has_function_privilege"
            | "pg_function_is_visible"
            | "pg_collation_is_visible"
            | "fts_match"
            | "bool_and"
            | "bool_or"
            | "kvist_unregister_read_set" => DataType::Bool,
            "now" | "pg_postmaster_start_time" => DataType::Timestamptz,
            "gen_random_uuid" | "uuidv7" => DataType::Uuid,
            "nullif" => args
                .first()
                .map(|a| infer_describe_type(session, snap, a, tbl_cols))
                .unwrap_or(DataType::Text),
            "greatest" | "least" | "coalesce" => {
                let mut acc: Option<DataType> = None;
                for a in args
                    .iter()
                    .filter(|a| !matches!(a, Expr::Literal(Value::Null)))
                {
                    let dt = infer_describe_type(session, snap, a, tbl_cols);
                    acc = Some(match acc {
                        None => dt,
                        Some(prev) => promote_describe_type(prev, dt),
                    });
                }
                acc.unwrap_or(DataType::Text)
            }
            _ => DataType::Text,
        },
        _ => DataType::Text,
    }
}

fn promote_describe_type(a: DataType, b: DataType) -> DataType {
    if a == b {
        return a;
    }
    match (&a, &b) {
        (DataType::Int2, DataType::Int4) | (DataType::Int4, DataType::Int2) => DataType::Int4,
        (DataType::Int2 | DataType::Int4, DataType::Int8)
        | (DataType::Int8, DataType::Int2 | DataType::Int4) => DataType::Int8,
        (DataType::Int2 | DataType::Int4 | DataType::Int8, DataType::Numeric)
        | (DataType::Numeric, DataType::Int2 | DataType::Int4 | DataType::Int8) => {
            DataType::Numeric
        }
        (
            DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Numeric | DataType::Float4,
            DataType::Float4 | DataType::Float8,
        )
        | (
            DataType::Float4 | DataType::Float8,
            DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Numeric | DataType::Float4,
        ) => DataType::Float8,
        _ => a,
    }
}

fn resolve_projection_schema(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    items: &[SelectItem],
    tbl_cols: &[ScopedCol],
) -> Vec<ColumnInfo> {
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                for (_, name, dt, hidden) in tbl_cols {
                    if !*hidden {
                        out.push(ColumnInfo {
                            name: name.clone(),
                            data_type: dt.clone(),
                        });
                    }
                }
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut matched_any = false;
                for (q, name, dt, _) in tbl_cols {
                    if q.as_deref().is_some_and(|qn| qn.eq_ignore_ascii_case(qual)) {
                        matched_any = true;
                        out.push(ColumnInfo {
                            name: name.clone(),
                            data_type: dt.clone(),
                        });
                    }
                }
                if !matched_any {
                    for (_, name, dt, hidden) in tbl_cols {
                        if !*hidden {
                            out.push(ColumnInfo {
                                name: name.clone(),
                                data_type: dt.clone(),
                            });
                        }
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| describe_expr_name(expr, i));
                let dt = infer_describe_type(session, snap, expr, tbl_cols);
                out.push(ColumnInfo {
                    name,
                    data_type: dt,
                });
            }
        }
    }
    out
}

fn describe_expr_name(expr: &Expr, idx: usize) -> String {
    match expr {
        Expr::Identifier(s) => s.clone(),
        Expr::CompoundIdent(p) => p
            .last()
            .cloned()
            .unwrap_or_else(|| format!("column{}", idx + 1)),
        Expr::Function { name, .. } => name.to_ascii_lowercase(),
        Expr::Cast { expr: inner, .. } => describe_expr_name(inner, idx),
        _ => format!("column{}", idx + 1),
    }
}

fn table_scoped_cols(t: &TableSchema, alias: Option<&str>) -> Vec<ScopedCol> {
    let qual = Some(alias.unwrap_or(&t.name).to_string());
    t.columns
        .iter()
        .map(|c| (qual.clone(), c.name.clone(), c.data_type.clone(), false))
        .collect()
}

fn fill_inferred_param_oids(session: &Session, stmt: &Statement, oids: &mut [i32]) {
    let Ok(snap) = session.store().read_branch(session.branch()) else {
        return;
    };
    let empty_ctes: HashMap<String, Vec<ColumnInfo>> = HashMap::new();
    match stmt {
        Statement::Insert(ins) => {
            if let Ok(Some(t)) = session.resolve_table_cached(ins.schema.as_deref(), &ins.table) {
                let scoped_cols = table_scoped_cols(&t, None);
                let col_idxs: Vec<usize> = if let Some(cols) = &ins.columns {
                    cols.iter().filter_map(|c| t.col_index(c)).collect()
                } else {
                    (0..t.columns.len()).collect()
                };
                match &ins.source {
                    kvist_sql::ast::InsertSource::Values(rows) => {
                        for r in rows {
                            for (ci, expr) in r.iter().enumerate() {
                                if let Expr::Param(p) = expr
                                    && let Some(&tci) = col_idxs.get(ci)
                                    && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                                    && *slot == 0
                                {
                                    *slot = t.columns[tci].data_type.pg_oid();
                                } else {
                                    infer_where_param_oids(
                                        session,
                                        &snap,
                                        expr,
                                        &scoped_cols,
                                        &empty_ctes,
                                        oids,
                                    );
                                }
                            }
                        }
                    }
                    kvist_sql::ast::InsertSource::Query(q) => {
                        infer_query_param_oids(session, &snap, q, &empty_ctes, oids);
                    }
                    kvist_sql::ast::InsertSource::DefaultValues => {}
                }
                if let Some(oc) = &ins.on_conflict
                    && let kvist_sql::ast::OnConflictAction::DoUpdate {
                        assignments,
                        where_clause,
                    } = &oc.action
                {
                    let mut conflict_cols = scoped_cols.clone();
                    conflict_cols.extend(table_scoped_cols(&t, Some("excluded")));
                    for (cname, expr) in assignments {
                        if let Expr::Param(p) = expr
                            && let Some(cidx) = t.col_index(cname)
                            && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                            && *slot == 0
                        {
                            *slot = t.columns[cidx].data_type.pg_oid();
                        } else {
                            infer_where_param_oids(
                                session,
                                &snap,
                                expr,
                                &conflict_cols,
                                &empty_ctes,
                                oids,
                            );
                        }
                    }
                    if let Some(w) = where_clause {
                        infer_where_param_oids(
                            session,
                            &snap,
                            w,
                            &conflict_cols,
                            &empty_ctes,
                            oids,
                        );
                    }
                }
            }
        }
        Statement::Query(q) => {
            infer_query_param_oids(session, &snap, q, &empty_ctes, oids);
        }
        Statement::Update(upd) => {
            if let Ok(Some(t)) = session.resolve_table_cached(upd.schema.as_deref(), &upd.table) {
                let mut scoped_cols = table_scoped_cols(&t, upd.alias.as_deref());
                for tf in &upd.from {
                    let dummy_sel = kvist_sql::ast::SelectStmt {
                        distinct: false,
                        distinct_on: Vec::new(),
                        projection: Vec::new(),
                        from: vec![tf.clone()],
                        joins: Vec::new(),
                        where_clause: None,
                        group_by: Vec::new(),
                        having: None,
                    };
                    scoped_cols.extend(collect_select_scoped_cols(
                        session,
                        &snap,
                        &dummy_sel,
                        &empty_ctes,
                    ));
                }
                for (cname, expr) in &upd.assignments {
                    if let Expr::Param(p) = expr
                        && let Some(cidx) = t.col_index(cname)
                        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                        && *slot == 0
                    {
                        *slot = t.columns[cidx].data_type.pg_oid();
                    } else {
                        infer_where_param_oids(
                            session,
                            &snap,
                            expr,
                            &scoped_cols,
                            &empty_ctes,
                            oids,
                        );
                    }
                }
                if let Some(wc) = &upd.where_clause {
                    infer_where_param_oids(session, &snap, wc, &scoped_cols, &empty_ctes, oids);
                }
            }
        }
        Statement::Delete(del) => {
            if let Ok(Some(t)) = session.resolve_table_cached(del.schema.as_deref(), &del.table) {
                let mut scoped_cols = table_scoped_cols(&t, del.alias.as_deref());
                for tf in &del.using {
                    let dummy_sel = kvist_sql::ast::SelectStmt {
                        distinct: false,
                        distinct_on: Vec::new(),
                        projection: Vec::new(),
                        from: vec![tf.clone()],
                        joins: Vec::new(),
                        where_clause: None,
                        group_by: Vec::new(),
                        having: None,
                    };
                    scoped_cols.extend(collect_select_scoped_cols(
                        session,
                        &snap,
                        &dummy_sel,
                        &empty_ctes,
                    ));
                }
                if let Some(wc) = &del.where_clause {
                    infer_where_param_oids(session, &snap, wc, &scoped_cols, &empty_ctes, oids);
                }
            }
        }
        _ => {}
    }
    // Any remaining 0 OID defaults to TEXT (25) so drivers like tokio-postgres know how to encode.
    for oid in oids.iter_mut() {
        if *oid == 0 {
            *oid = 25;
        }
    }
}

fn infer_query_param_oids(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    q: &kvist_sql::ast::Query,
    outer_ctes: &HashMap<String, Vec<ColumnInfo>>,
    oids: &mut [i32],
) {
    let mut ctes = outer_ctes.clone();
    for cte in &q.with {
        if let kvist_sql::ast::CteBody::Query(cq) = &cte.body {
            infer_query_param_oids(session, snap, cq, &ctes, oids);
            let mut cols = describe_query_columns(session, snap, cq);
            for (i, cn) in cte.columns.iter().enumerate() {
                if let Some(c) = cols.get_mut(i) {
                    c.name = cn.clone();
                }
            }
            ctes.insert(cte.name.to_ascii_lowercase(), cols);
        }
    }
    infer_set_expr_param_oids(session, snap, &q.body, &[], &ctes, oids);
    if let Some(Expr::Param(p)) = &q.limit
        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
        && *slot == 0
    {
        *slot = 20;
    }
    if let Some(Expr::Param(p)) = &q.offset
        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
        && *slot == 0
    {
        *slot = 20;
    }
}

fn infer_query_param_oids_with_outer(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    q: &kvist_sql::ast::Query,
    outer_cols: &[ScopedCol],
    outer_ctes: &HashMap<String, Vec<ColumnInfo>>,
    oids: &mut [i32],
) {
    let mut ctes = outer_ctes.clone();
    for cte in &q.with {
        if let kvist_sql::ast::CteBody::Query(cq) = &cte.body {
            infer_query_param_oids_with_outer(session, snap, cq, outer_cols, &ctes, oids);
            let mut cols = describe_query_columns(session, snap, cq);
            for (i, cn) in cte.columns.iter().enumerate() {
                if let Some(c) = cols.get_mut(i) {
                    c.name = cn.clone();
                }
            }
            ctes.insert(cte.name.to_ascii_lowercase(), cols);
        }
    }
    infer_set_expr_param_oids(session, snap, &q.body, outer_cols, &ctes, oids);
    if let Some(Expr::Param(p)) = &q.limit
        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
        && *slot == 0
    {
        *slot = 20;
    }
    if let Some(Expr::Param(p)) = &q.offset
        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
        && *slot == 0
    {
        *slot = 20;
    }
}

fn infer_set_expr_param_oids(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    se: &SetExpr,
    outer_cols: &[ScopedCol],
    ctes: &HashMap<String, Vec<ColumnInfo>>,
    oids: &mut [i32],
) {
    match se {
        SetExpr::Select(sel) => {
            let mut scoped_cols = collect_select_scoped_cols(session, snap, sel, ctes);
            scoped_cols.extend_from_slice(outer_cols);
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    infer_where_param_oids(session, snap, expr, &scoped_cols, ctes, oids);
                }
            }
            for tf in &sel.from {
                infer_tf_param_oids(session, snap, tf, &scoped_cols, ctes, oids);
            }
            for j in &sel.joins {
                infer_tf_param_oids(session, snap, &j.right, &scoped_cols, ctes, oids);
                if let Some(on) = &j.on {
                    infer_where_param_oids(session, snap, on, &scoped_cols, ctes, oids);
                }
            }
            if let Some(wc) = &sel.where_clause {
                infer_where_param_oids(session, snap, wc, &scoped_cols, ctes, oids);
            }
            if let Some(h) = &sel.having {
                infer_where_param_oids(session, snap, h, &scoped_cols, ctes, oids);
            }
        }
        SetExpr::Query(inner) => {
            infer_query_param_oids_with_outer(session, snap, inner, outer_cols, ctes, oids);
        }
        SetExpr::Union { left, right, .. }
        | SetExpr::Intersect { left, right, .. }
        | SetExpr::Except { left, right, .. } => {
            infer_set_expr_param_oids(session, snap, left, outer_cols, ctes, oids);
            infer_set_expr_param_oids(session, snap, right, outer_cols, ctes, oids);
        }
        SetExpr::Values(rows) => {
            for r in rows {
                for e in r {
                    infer_where_param_oids(session, snap, e, outer_cols, ctes, oids);
                }
            }
        }
    }
}

fn infer_tf_param_oids(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    tf: &TableFactor,
    scoped_cols: &[ScopedCol],
    ctes: &HashMap<String, Vec<ColumnInfo>>,
    oids: &mut [i32],
) {
    match tf {
        TableFactor::Subquery { query, .. } => {
            infer_query_param_oids(session, snap, query, ctes, oids);
        }
        TableFactor::Unnest { exprs, .. } => {
            for e in exprs {
                infer_where_param_oids(session, snap, e, scoped_cols, ctes, oids);
            }
        }
        TableFactor::GenerateSeries {
            start, stop, step, ..
        } => {
            infer_where_param_oids(session, snap, start, scoped_cols, ctes, oids);
            infer_where_param_oids(session, snap, stop, scoped_cols, ctes, oids);
            if let Some(s) = step {
                infer_where_param_oids(session, snap, s, scoped_cols, ctes, oids);
            }
        }
        TableFactor::Table { .. } => {}
    }
}

fn find_col_datatype(e: &Expr, scoped_cols: &[ScopedCol]) -> Option<DataType> {
    if let Some(dt) = lookup_scoped_col_type(e, scoped_cols) {
        return Some(dt);
    }
    let cname = match e {
        Expr::Identifier(s) => s.as_str(),
        Expr::CompoundIdent(p) => p.last()?.as_str(),
        _ => return None,
    };
    // Common pg_catalog / information_schema column types
    match cname.to_ascii_lowercase().as_str() {
        "oid" | "attrelid" | "atttypid" | "relnamespace" | "conrelid" | "confrelid"
        | "indexrelid" | "indrelid" | "adrelid" | "enumtypid" | "objoid" => Some(DataType::Int4),
        "nspname" | "relname" | "attname" | "typname" | "conname" | "datname" | "table_name"
        | "table_schema" | "column_name" | "schema_name" => Some(DataType::Text),
        _ => None,
    }
}

fn infer_where_param_oids(
    session: &Session,
    snap: &kvist_store::ReadSnapshot,
    expr: &Expr,
    scoped_cols: &[ScopedCol],
    ctes: &HashMap<String, Vec<ColumnInfo>>,
    oids: &mut [i32],
) {
    match expr {
        Expr::Cast {
            expr: inner,
            data_type,
            ..
        } => {
            if let Expr::Param(p) = inner.as_ref()
                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                && *slot == 0
            {
                *slot = data_type.pg_oid();
            }
            infer_where_param_oids(session, snap, inner, scoped_cols, ctes, oids);
        }
        Expr::AnyAll {
            expr: left, right, ..
        } => {
            if let Expr::Param(p) = right.as_ref()
                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                && *slot == 0
            {
                let inner_dt = find_col_datatype(left, scoped_cols).unwrap_or(DataType::Text);
                *slot = DataType::Array(Box::new(inner_dt)).pg_oid();
            }
            infer_where_param_oids(session, snap, left, scoped_cols, ctes, oids);
            infer_where_param_oids(session, snap, right, scoped_cols, ctes, oids);
        }
        Expr::InList {
            expr: left, list, ..
        } => {
            if let Some(dt) = find_col_datatype(left, scoped_cols) {
                let oid = dt.pg_oid();
                for item in list {
                    if let Expr::Param(p) = item
                        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                        && *slot == 0
                    {
                        *slot = oid;
                    }
                }
            }
            infer_where_param_oids(session, snap, left, scoped_cols, ctes, oids);
            for item in list {
                infer_where_param_oids(session, snap, item, scoped_cols, ctes, oids);
            }
        }
        Expr::Binary { left, right, .. } => {
            if let (Some(dt), Expr::Param(p)) =
                (find_col_datatype(left, scoped_cols), right.as_ref())
                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                && *slot == 0
            {
                *slot = dt.pg_oid();
            } else if let (Expr::Param(p), Some(dt)) =
                (left.as_ref(), find_col_datatype(right, scoped_cols))
                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                && *slot == 0
            {
                *slot = dt.pg_oid();
            }
            infer_where_param_oids(session, snap, left, scoped_cols, ctes, oids);
            infer_where_param_oids(session, snap, right, scoped_cols, ctes, oids);
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } => {
            infer_where_param_oids(session, snap, expr, scoped_cols, ctes, oids);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            infer_where_param_oids(session, snap, expr, scoped_cols, ctes, oids);
            infer_where_param_oids(session, snap, low, scoped_cols, ctes, oids);
            infer_where_param_oids(session, snap, high, scoped_cols, ctes, oids);
        }
        Expr::Function { args, filter, .. } => {
            for a in args {
                infer_where_param_oids(session, snap, a, scoped_cols, ctes, oids);
            }
            if let Some(f) = filter {
                infer_where_param_oids(session, snap, f, scoped_cols, ctes, oids);
            }
        }
        Expr::Subquery(sq) | Expr::Exists { subquery: sq, .. } => {
            infer_query_param_oids_with_outer(session, snap, sq, scoped_cols, ctes, oids);
        }
        Expr::InSubquery { expr, subquery, .. } => {
            infer_where_param_oids(session, snap, expr, scoped_cols, ctes, oids);
            infer_query_param_oids_with_outer(session, snap, subquery, scoped_cols, ctes, oids);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(o) = operand {
                infer_where_param_oids(session, snap, o, scoped_cols, ctes, oids);
            }
            for (w, t) in when_then {
                infer_where_param_oids(session, snap, w, scoped_cols, ctes, oids);
                infer_where_param_oids(session, snap, t, scoped_cols, ctes, oids);
            }
            if let Some(e) = else_expr {
                infer_where_param_oids(session, snap, e, scoped_cols, ctes, oids);
            }
        }
        _ => {}
    }
}

fn max_param_index(stmt: &Statement) -> usize {
    let mut m = 0usize;
    match stmt {
        Statement::Query(q) => scan_query_params(q, &mut m),
        Statement::Insert(ins) => {
            scan_ctes_params(&ins.with, &mut m);
            match &ins.source {
                kvist_sql::ast::InsertSource::Values(rows) => {
                    for r in rows {
                        for e in r {
                            scan_expr_params(e, &mut m);
                        }
                    }
                }
                kvist_sql::ast::InsertSource::Query(q) => scan_query_params(q, &mut m),
                kvist_sql::ast::InsertSource::DefaultValues => {}
            }
            if let Some(oc) = &ins.on_conflict {
                if let Some(tw) = &oc.target_where {
                    scan_expr_params(tw, &mut m);
                }
                if let kvist_sql::ast::OnConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                } = &oc.action
                {
                    for (_, e) in assignments {
                        scan_expr_params(e, &mut m);
                    }
                    if let Some(w) = where_clause {
                        scan_expr_params(w, &mut m);
                    }
                }
            }
            for it in &ins.returning {
                if let SelectItem::Expr { expr, .. } = it {
                    scan_expr_params(expr, &mut m);
                }
            }
        }
        Statement::Update(upd) => {
            scan_ctes_params(&upd.with, &mut m);
            for (_, e) in &upd.assignments {
                scan_expr_params(e, &mut m);
            }
            for tf in &upd.from {
                scan_tf_params(tf, &mut m);
            }
            for j in &upd.from_joins {
                scan_tf_params(&j.right, &mut m);
                if let Some(on) = &j.on {
                    scan_expr_params(on, &mut m);
                }
            }
            if let Some(w) = &upd.where_clause {
                scan_expr_params(w, &mut m);
            }
            for it in &upd.returning {
                if let SelectItem::Expr { expr, .. } = it {
                    scan_expr_params(expr, &mut m);
                }
            }
        }
        Statement::Delete(del) => {
            scan_ctes_params(&del.with, &mut m);
            for tf in &del.using {
                scan_tf_params(tf, &mut m);
            }
            for j in &del.using_joins {
                scan_tf_params(&j.right, &mut m);
                if let Some(on) = &j.on {
                    scan_expr_params(on, &mut m);
                }
            }
            if let Some(w) = &del.where_clause {
                scan_expr_params(w, &mut m);
            }
            for it in &del.returning {
                if let SelectItem::Expr { expr, .. } = it {
                    scan_expr_params(expr, &mut m);
                }
            }
        }
        Statement::Explain { inner, .. } => m = m.max(max_param_index(inner)),
        _ => {}
    }
    m
}

fn scan_ctes_params(ctes: &[kvist_sql::ast::Cte], max: &mut usize) {
    for cte in ctes {
        match &cte.body {
            kvist_sql::ast::CteBody::Query(q) => scan_query_params(q, max),
            kvist_sql::ast::CteBody::Insert(i) => {
                *max = (*max).max(max_param_index(&Statement::Insert((**i).clone())));
            }
            kvist_sql::ast::CteBody::Update(u) => {
                *max = (*max).max(max_param_index(&Statement::Update((**u).clone())));
            }
            kvist_sql::ast::CteBody::Delete(d) => {
                *max = (*max).max(max_param_index(&Statement::Delete((**d).clone())));
            }
        }
    }
}

fn scan_tf_params(tf: &TableFactor, max: &mut usize) {
    match tf {
        TableFactor::Subquery { query, .. } => scan_query_params(query, max),
        TableFactor::GenerateSeries {
            start, stop, step, ..
        } => {
            scan_expr_params(start, max);
            scan_expr_params(stop, max);
            if let Some(s) = step {
                scan_expr_params(s, max);
            }
        }
        TableFactor::Unnest { exprs, .. } => {
            for e in exprs {
                scan_expr_params(e, max);
            }
        }
        TableFactor::Table { .. } => {}
    }
}

fn scan_set_expr_params(se: &SetExpr, max: &mut usize) {
    match se {
        SetExpr::Select(sel) => {
            for it in &sel.projection {
                if let SelectItem::Expr { expr, .. } = it {
                    scan_expr_params(expr, max);
                }
            }
            for tf in &sel.from {
                scan_tf_params(tf, max);
            }
            for j in &sel.joins {
                scan_tf_params(&j.right, max);
                if let Some(on) = &j.on {
                    scan_expr_params(on, max);
                }
            }
            if let Some(w) = &sel.where_clause {
                scan_expr_params(w, max);
            }
            for g in &sel.group_by {
                scan_expr_params(g, max);
            }
            if let Some(h) = &sel.having {
                scan_expr_params(h, max);
            }
        }
        SetExpr::Query(inner) => {
            scan_query_params(inner, max);
        }
        SetExpr::Union { left, right, .. }
        | SetExpr::Intersect { left, right, .. }
        | SetExpr::Except { left, right, .. } => {
            scan_set_expr_params(left, max);
            scan_set_expr_params(right, max);
        }
        SetExpr::Values(rows) => {
            for r in rows {
                for e in r {
                    scan_expr_params(e, max);
                }
            }
        }
    }
}

fn scan_query_params(q: &kvist_sql::ast::Query, max: &mut usize) {
    scan_ctes_params(&q.with, max);
    scan_set_expr_params(&q.body, max);
    for ob in &q.order_by {
        scan_expr_params(&ob.expr, max);
    }
    if let Some(l) = &q.limit {
        scan_expr_params(l, max);
    }
    if let Some(o) = &q.offset {
        scan_expr_params(o, max);
    }
}

fn scan_expr_params(e: &Expr, max: &mut usize) {
    match e {
        Expr::Param(n) => *max = (*max).max(*n),
        Expr::Binary { left, right, .. } => {
            scan_expr_params(left, max);
            scan_expr_params(right, max);
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            scan_expr_params(expr, max);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            scan_expr_params(expr, max);
            scan_expr_params(low, max);
            scan_expr_params(high, max);
        }
        Expr::InList { expr, list, .. } => {
            scan_expr_params(expr, max);
            for item in list {
                scan_expr_params(item, max);
            }
        }
        Expr::AnyAll { expr, right, .. } => {
            scan_expr_params(expr, max);
            scan_expr_params(right, max);
        }
        Expr::Subscript { expr, index } => {
            scan_expr_params(expr, max);
            scan_expr_params(index, max);
        }
        Expr::ArrayLiteral(items) => {
            for it in items {
                scan_expr_params(it, max);
            }
        }
        Expr::Subquery(sq) | Expr::Exists { subquery: sq, .. } => {
            scan_query_params(sq, max);
        }
        Expr::InSubquery { expr, subquery, .. } => {
            scan_expr_params(expr, max);
            scan_query_params(subquery, max);
        }
        Expr::Function {
            args,
            filter,
            order_by,
            ..
        } => {
            for a in args {
                scan_expr_params(a, max);
            }
            if let Some(f) = filter {
                scan_expr_params(f, max);
            }
            for ob in order_by {
                scan_expr_params(&ob.expr, max);
            }
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(o) = operand {
                scan_expr_params(o, max);
            }
            for (w, t) in when_then {
                scan_expr_params(w, max);
                scan_expr_params(t, max);
            }
            if let Some(el) = else_expr {
                scan_expr_params(el, max);
            }
        }
        _ => {}
    }
}
