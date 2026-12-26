use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use kvist_sql::ast::{
    BinaryOp, ColumnDef, CopyHeader, CteBody, Expr, InsertSource, InsertStmt, Query, SelectItem,
    SetExpr, Statement, TableFactor, UpdateStmt,
};
use kvist_sql::catalog::{
    PREFIX_CAT_ENUM, PREFIX_CAT_FUNCTION, PREFIX_CAT_SEQUENCE, PREFIX_CAT_TABLE, PREFIX_CAT_VIEW,
    PREFIX_ROW, TableNameLookup, encode_row_key_i64_stack,
};
use kvist_sql::copy::write_record;
use kvist_sql::extensions::PREFIX_CAT_EXTENSION;
use kvist_sql::types::{check_int_range, decode_row_into_mask, decode_row_single, encode_value};
use kvist_sql::{
    ChannelAction, ClientWait, ColumnInfo, CompiledFor, DataType, Interrupt, PkUpdate, QueryResult,
    RowStream, SESSION_TERMINATED, Session, SqlError, SqlResult, TableSchema, Value, parse_one,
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
use crate::client_stream::ClientStream;
use crate::codec::*;
use crate::fingerprint::COPY_FAILED;
use crate::telemetry::{Affected, BranchTelemetry, Running, TrackedQuery, Tracker};

const SSL_REQUEST_CODE: u32 = 80877103;
const GSS_REQUEST_CODE: u32 = 80877104;
const CANCEL_REQUEST_CODE: u32 = 80877102;
const PROTOCOL_MAJOR: u32 = 3;
const BRANCH_DELETED: &str = "this branch was deleted";
const CREDENTIALS_ROTATED: &str = "branch password was rotated";
const LISTENER_STOPPED: &str = "terminating connection: branch listener stopped";
const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;
/// As long as nobody knows who the client is.
const MAX_LOGIN_MESSAGE_LEN: usize = 64 * 1024;
/// Maximum concurrent client connections per `PgWireServer` instance (prevents task/FD exhaustion).
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;
/// How much either side of a connection within the process can send before the other one reads it.
const LOCAL_BUFFER_BYTES: usize = 64 * 1024;
/// Flush `COPY ... FROM STDIN` lines in 2 MiB chunks, and
/// enforce a default 256 MiB total staged limit (overridable via `KVIST_MAX_COPY_BYTES`) so
/// one client cannot exhaust process memory across projects.
const COPY_CHUNK_BYTES: usize = 2 * 1024 * 1024;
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
    queues: Arc<Mutex<HashMap<String, Arc<BranchQueue>>>>,
}

struct BranchQueue {
    tx: broadcast::Sender<NotifyMsg>,
    commit_channels: Arc<CommitChannels>,
    table_names: Mutex<TableNameLookup>,
}

/// The channels that announce commits. Each connection that listens on one of them holds a clone
/// of its token, so that commits do no work for channels nobody listens on.
#[derive(Default)]
struct CommitChannels {
    branch: Arc<()>,
    reactive: Arc<()>,
}

/// A connection's place in the queue of its branch.
struct Subscription {
    rx: broadcast::Receiver<NotifyMsg>,
    commit_channels: Arc<CommitChannels>,
    /// Tokens of the commit channels it listens on.
    tokens: Vec<Arc<()>>,
}

impl Subscription {
    fn set_channels(&mut self, branch: &str, channels: &HashSet<String>) {
        let commits = &self.commit_channels;
        let mut tokens = Vec::new();
        if channels.contains(&branch_channel(branch)) {
            tokens.push(commits.branch.clone());
        }
        if channels.contains(REACTIVE_CHANNEL) {
            tokens.push(commits.reactive.clone());
        }
        self.tokens = tokens;
    }
}

impl NotifyHub {
    pub fn for_store(store: &KvistStore) -> Self {
        let hub = Self::default();
        attach_store_notifications(store, &hub);
        hub
    }

    fn subscribe(&self, branch: &str, channels: &HashSet<String>) -> Subscription {
        let mut queues = self.queues.lock().unwrap();
        queues.retain(|_, q| q.tx.receiver_count() > 0);
        let queue = queues.entry(branch.to_string()).or_insert_with(|| {
            Arc::new(BranchQueue {
                tx: broadcast::channel(NOTIFY_QUEUE_LEN).0,
                commit_channels: Arc::default(),
                table_names: Mutex::default(),
            })
        });
        let mut sub = Subscription {
            rx: queue.tx.subscribe(),
            commit_channels: queue.commit_channels.clone(),
            tokens: Vec::new(),
        };
        sub.set_channels(branch, channels);
        sub
    }

    fn queue(&self, branch: &str) -> Option<Arc<BranchQueue>> {
        let queues = self.queues.lock().unwrap();
        queues
            .get(branch)
            .filter(|q| q.tx.receiver_count() > 0)
            .cloned()
    }

    fn send(&self, branch: &str, msg: NotifyMsg) {
        if let Some(queue) = self.queue(branch) {
            let _ = queue.tx.send(msg);
        }
    }
}

fn extract_changed_tables_and_ddl(
    store: &KvistStore,
    ev: &CommitEvent,
    lookup: &Mutex<TableNameLookup>,
) -> (Vec<String>, bool) {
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
        } else if inner.starts_with(PREFIX_CAT_VIEW)
            || inner.starts_with(PREFIX_CAT_ENUM)
            || inner.starts_with(PREFIX_CAT_FUNCTION)
            || inner.starts_with(PREFIX_CAT_SEQUENCE)
            || inner.starts_with(PREFIX_CAT_EXTENSION)
        {
            ddl = true;
        }
    }
    if !table_ids_by_prefix.is_empty()
        && let Ok(snap) = store.read_commit(ev.commit_id)
    {
        let mut lookup = lookup.lock().unwrap();
        for (pref, tids) in table_ids_by_prefix {
            table_names.extend(lookup.names(&snap, &pref, &tids).unwrap_or_default());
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
        // Skip the catalog and read-set work unless someone gets to see the result.
        let Some(queue) = hub.queue(&ev.branch) else {
            return;
        };
        let listened = |token| Arc::strong_count(token) > 1;
        let to_branch = listened(&queue.commit_channels.branch);
        let mut to_reactive = listened(&queue.commit_channels.reactive);
        let mut invalidated = Vec::new();
        if to_reactive {
            invalidated = store_ref.reactive().match_commit(ev);
            to_reactive = !invalidated.is_empty() || ev.full_branch_invalidation;
        }
        if !to_branch && !to_reactive {
            return;
        }

        let (tables, ddl) = extract_changed_tables_and_ddl(store_ref, ev, &queue.table_names);

        // 1. Branch-level enriched commit notification (`kvist_branch_<branch>`).
        if to_branch {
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
            let _ = queue.tx.send(NotifyMsg {
                channel: branch_channel(&ev.branch),
                payload: branch_payload,
                pid: 0,
            });
        }

        // 2. Convex-grade ReadSet reactive invalidation (`kvist_reactive`).
        if to_reactive {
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
            let _ = queue.tx.send(NotifyMsg {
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
                    handle_connection(client, hub, shutdown_rx, epoch_rx, telemetry).await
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
    /// `now()`, for a column with or without a time zone.
    Now {
        zoned: bool,
    },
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
        let now = session.now_us();
        for col in &self.cols {
            let val = match col {
                InsertCol::Int {
                    arg,
                    nullable,
                    data_type,
                } => match arg.get(Some(portal)) {
                    Some(v) if check_int_range(v, data_type).is_ok() => Value::Int64(v),
                    None if *nullable && arg.is_null(portal) => Value::Null,
                    // The general executor has the right error for this.
                    _ => return Ok(None),
                },
                InsertCol::Now { zoned: true } => Value::Timestamp(now),
                InsertCol::Now { zoned: false } => Value::LocalTimestamp(now),
                InsertCol::Null => Value::Null,
            };
            encode_value(&val, &mut row);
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
    types: &[Option<DataType>],
) -> SqlResult<QueryResult> {
    let types = types.to_vec();
    match stmt {
        Statement::Commit => Ok(QueryResult::empty(commit(session).await?)),
        Statement::ReleaseSavepoint(name)
        | Statement::Rollback {
            to_savepoint: Some(name),
        } if session.changes_since_savepoint(name) > 1_000 => {
            run_sync(|| session.execute_typed(stmt, params, types))
        }
        Statement::Begin { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint(_)
        | Statement::ReleaseSavepoint(_)
        | Statement::Set { .. }
        | Statement::Show { .. } => session.execute_typed(stmt, params, types),
        _ => run_sync(|| session.execute_typed(stmt, params, types)),
    }
}

/// Run a write that commits on its own, but only if all of its rows can be encoded as `formats`.
fn run_encodable_write(
    session: &mut Session,
    ps: &PreparedStmt,
    params: &[Value],
    formats: &[i16],
    told: &[ColumnInfo],
) -> SqlResult<QueryResult> {
    let mut row_buf = BytesMut::new();
    let types = ps.param_types.clone();
    let check = |s: &Session| ps.check_columns(s, told);
    session.execute_write_checked(&ps.stmt, params, types, check, |session, qr| {
        check_columns(&qr.columns)?;
        formats.iter().try_for_each(|&f| check_format(f))?;
        let cols = encoded_columns(session, ps, told, qr.columns.clone(), formats);
        qr.rows.iter().try_for_each(|row| {
            row_buf.clear();
            write_data_row_checked(&mut row_buf, row, &cols, formats)
        })
    })
}

/// Binary values are encoded as the types that Describe promised.
fn encoded_columns(
    session: &Session,
    ps: &PreparedStmt,
    told: &[ColumnInfo],
    columns: Vec<ColumnInfo>,
    formats: &[i16],
) -> Vec<ColumnInfo> {
    (formats.contains(&1))
        .then(|| match told {
            [] => session.describe(&ps.stmt, &ps.param_types),
            told => told.to_vec(),
        })
        .filter(|described| described.len() == columns.len())
        .unwrap_or(columns)
}

fn complete(out: &mut BytesMut, tag: &str) -> Affected {
    write_command_complete(out, tag);
    Affected::from_tag(tag)
}

/// The channels a connection listens on.
struct Listener {
    hub: NotifyHub,
    pid: i32,
    channels: HashSet<String>,
    /// Set while there is at least one channel.
    subscription: Option<Subscription>,
}

impl Listener {
    /// Do what committed `LISTEN`, `UNLISTEN` and `NOTIFY` statements asked for.
    fn apply(&mut self, session: &mut Session) {
        let (notify, listen): (Vec<_>, Vec<_>) = (session.take_channel_actions().into_iter())
            .partition(|a| matches!(a, ChannelAction::Notify { .. }));
        for action in listen.into_iter().chain(notify) {
            match action {
                ChannelAction::Listen(channel) => {
                    self.channels.insert(channel.to_ascii_lowercase());
                    (self.subscription).get_or_insert_with(|| {
                        self.hub.subscribe(session.branch(), &self.channels)
                    });
                }
                ChannelAction::Unlisten(Some(channel)) => {
                    self.channels.remove(&channel.to_ascii_lowercase());
                }
                ChannelAction::Unlisten(None) => self.channels.clear(),
                ChannelAction::Notify { channel, payload } => self.hub.send(
                    session.branch(),
                    NotifyMsg {
                        channel: channel.to_ascii_lowercase(),
                        payload,
                        pid: self.pid,
                    },
                ),
            }
            if self.channels.is_empty() {
                self.subscription = None;
            } else if let Some(sub) = &mut self.subscription {
                sub.set_channels(session.branch(), &self.channels);
            }
        }
    }

    /// Write a notification to `out` if the client listens to its channel.
    fn write(
        &mut self,
        notification: Result<NotifyMsg, broadcast::error::RecvError>,
        session: &Session,
        out: &mut BytesMut,
    ) {
        match notification {
            Ok(n) if self.channels.contains(&n.channel) => {
                write_notification_response(out, n.pid, &n.channel, &n.payload);
            }
            Ok(_) => {}
            // This client fell too far behind and lost events.
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                self.write_resync(skipped, session, out);
            }
            // The queue went away with a branch of the same name. There may be a new one.
            Err(broadcast::error::RecvError::Closed) => {
                self.subscription = None;
                if session.is_branch_current() {
                    self.subscription = Some(self.hub.subscribe(session.branch(), &self.channels));
                    self.write_resync(0, session, out);
                }
            }
        }
    }

    /// Tell the client to read its branch again.
    fn write_resync(&self, skipped: u64, session: &Session, out: &mut BytesMut) {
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
            if self.channels.contains(&ch) {
                write_notification_response(out, 0, &ch, &payload);
            }
        }
    }
}

/// Tells that the columns of a statement are still those it was prepared with.
struct DescribeCache {
    scope: PlanScope,
    /// Encoded `'T'` (RowDescription) or `'n'` (NoData) message for text results.
    text_wire: BytesMut,
}

fn same_columns(a: &[ColumnInfo], b: &[ColumnInfo]) -> bool {
    let same = |(a, b): (&ColumnInfo, &ColumnInfo)| a.name == b.name && a.data_type == b.data_type;
    a.len() == b.len() && a.iter().zip(b).all(same)
}

fn write_description(out: &mut BytesMut, cols: &[ColumnInfo], formats: &[i16]) {
    if cols.is_empty() {
        write_no_data(out);
    } else {
        write_row_description(out, cols, formats);
    }
}

/// The type that a client gave for a parameter. A text may still become anything.
fn param_type(oid: i32) -> Option<DataType> {
    Some(DataType::from_pg_oid(oid)).filter(|t| oid != 0 && *t != DataType::Text)
}

/// What a client asked for, and the types of its parameters.
struct Prepared {
    stmt: Statement,
    tracked: Option<TrackedQuery>,
    param_oids: Vec<i32>,
    /// The same, without those that are just text: PostgreSQL's `unknown`.
    param_types: Vec<Option<DataType>>,
}

struct PreparedStmt {
    source: Arc<Prepared>,
    fast_plan: Option<FastPlan>,
    /// The columns it returned when it was prepared.
    cols: Vec<ColumnInfo>,
    describe: Option<DescribeCache>,
}

impl std::ops::Deref for PreparedStmt {
    type Target = Prepared;

    fn deref(&self) -> &Prepared {
        &self.source
    }
}

impl PreparedStmt {
    fn new(session: &Session, source: Arc<Prepared>) -> Self {
        let scope = PlanScope::of(session);
        let cols = session.describe(&source.stmt, &source.param_types);
        Self::with_columns(session, source, scope, cols)
    }

    fn with_columns(
        session: &Session,
        source: Arc<Prepared>,
        scope: Option<PlanScope>,
        cols: Vec<ColumnInfo>,
    ) -> Self {
        let fast_plan = FastPlan::compile(session, &source.stmt);
        let describe = scope.map(|scope| {
            let mut text_wire = BytesMut::new();
            write_description(&mut text_wire, &cols, &[0]);
            DescribeCache { scope, text_wire }
        });
        Self {
            source,
            fast_plan,
            cols,
            describe,
        }
    }

    /// Has no table changed since it was prepared?
    fn is_current(&self, session: &Session) -> bool {
        (self.describe.as_ref()).is_some_and(|cache| cache.scope.matches(session))
    }

    fn columns(&self, session: &Session) -> Cow<'_, [ColumnInfo]> {
        match self.is_current(session) {
            true => Cow::Borrowed(&self.cols),
            false => session.describe(&self.stmt, &self.param_types).into(),
        }
    }

    /// The same for the tables as they are now, if that can be kept. With other columns only if the
    /// client is about to be told.
    fn renewed(&self, session: &Session, tells_columns: bool) -> Option<Arc<Self>> {
        let scope = PlanScope::of(session)?;
        let cols = session.describe(&self.stmt, &self.param_types);
        let is_told = tells_columns && !cols.is_empty();
        (is_told || same_columns(&cols, &self.cols)).then(|| {
            let source = Arc::clone(&self.source);
            Arc::new(Self::with_columns(session, source, Some(scope), cols))
        })
    }

    /// Clients read the rows as what they were `told` last, often when they prepared the
    /// statement.
    fn check_columns(&self, session: &Session, told: &[ColumnInfo]) -> SqlResult<()> {
        let now = self.columns(session);
        // Without columns, the statement fails or has none.
        if now.is_empty() || told.is_empty() || same_columns(&now, told) {
            return Ok(());
        }
        let error = SqlError::Pg {
            code: "0A000",
            message: "cached plan must not change result type".into(),
        };
        // JDBC prepares the statement again if it sees this.
        Err(error.with_routine("RevalidateCachedQuery"))
    }

    /// A failed transaction can still describe what has no result, like `ROLLBACK`.
    fn check_describe(&self, session: &Session) -> SqlResult<()> {
        let check = session.check_not_aborted();
        check.or_else(|e| {
            if self.columns(session).is_empty() {
                Ok(())
            } else {
                Err(e)
            }
        })
    }

    fn describe(&self, session: &Session, formats: &[i16], out: &mut BytesMut) {
        match &self.describe {
            Some(cache) if cache.scope.matches(session) => {
                if formats.iter().all(|&f| f == 0) {
                    out.extend_from_slice(&cache.text_wire);
                } else {
                    write_description(out, &self.cols, formats);
                }
            }
            _ => write_description(out, &self.columns(session), formats),
        }
    }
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
    /// The columns that the client was told after Bind, if they were not those of `ps`.
    told: Option<Vec<ColumnInfo>>,
    /// Counts the portals of the connection.
    number: u64,
    run: Run,
}

/// How far a portal is.
enum Run {
    New,
    /// The rows that were not sent yet, maybe none.
    Rows {
        cols: Vec<ColumnInfo>,
        rows: std::vec::IntoIter<Vec<Value>>,
        /// Reads those after `rows`.
        rest: Option<Box<RowStream>>,
        /// It was more than one part. Its statistics grow with each fetch.
        is_large: bool,
        tag: String,
    },
    /// With what to answer if it is run again, unless that is an error.
    Done(Option<&'static str>),
    /// Its transaction has ended.
    Dropped,
}

impl Portal {
    fn new(ps: &Arc<PreparedStmt>) -> Self {
        Self {
            ps: Arc::clone(ps),
            params: Vec::new(),
            param_count: 0,
            result_formats: Vec::new(),
            fast_i64_params: [None; 8],
            fast_i64_valid: false,
            told: None,
            number: 0,
            run: Run::Dropped,
        }
    }

    /// Send the next `max` rows, or all if it is 0. Returns how many there were. A result with a
    /// `rest` can be stopped as long as the statement is `running`.
    async fn write_rows(
        &mut self,
        link: &mut Link,
        session: &mut Session,
        running: Option<&ClientWait>,
        max: usize,
    ) -> Result<u64, Stop> {
        let Run::Rows {
            cols,
            rows,
            rest,
            tag,
            ..
        } = &mut self.run
        else {
            return Ok(0);
        };
        let mut sent = 0;
        loop {
            let left = rows.len();
            let n = if max == 0 { left } else { left.min(max - sent) };
            (link.write_rows(rows.by_ref().take(n), cols, &self.result_formats)).await?;
            sent += n;
            if max > 0 && sent == max {
                break;
            }
            let Some(stream) = rest else { break };
            let part = link.next_part(session, running, stream, sent).await;
            let is_done = stream.is_done();
            match part {
                Ok(part) => *rows = part.into_iter(),
                Err(stop) => {
                    // Keep nothing for a transaction that has failed.
                    self.run = Run::Done(None);
                    return Err(stop);
                }
            }
            if is_done {
                *rest = None;
            }
        }
        if max > 0 && sent == max {
            write_portal_suspended(&mut link.out);
        } else {
            // It counts the rows since the last time.
            match tag.rsplit_once(' ') {
                Some((verb, _)) => link.write_tag(&format!("{verb} {sent}")),
                None => link.write_tag(tag),
            }
        }
        Ok(sent as u64)
    }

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
        && !schema.has_row_rules()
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
                InsertCol::Now {
                    zoned: col.data_type == DataType::Timestamptz,
                }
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

/// Zero-`split_to` PG wire frame reader: returns `(msg_type, body_start, body_end)` indices
/// directly into `read_buf` without incrementing/decrementing `BytesMut` atomic refcounts!
#[inline]
async fn next_pg_frame(
    stream: &mut (impl AsyncRead + Unpin),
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

/// A message of a client that is not logged in yet.
async fn read_pg_message(
    stream: &mut WireStream,
    read_buf: &mut BytesMut,
) -> std::io::Result<Option<(u8, BytesMut)>> {
    let mut pos = 0usize;
    match next_pg_frame(stream, read_buf, &mut pos, MAX_LOGIN_MESSAGE_LEN).await? {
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
        AuthMode::PerBranch(password_for) => {
            let found = resolved.as_ref().ok();
            Some(found.and_then(|(_, branch, _)| password_for(branch)))
        }
    };
    if let Some(expected_pw) = expected_pw {
        let auth_failed = format!("password authentication failed for user \"{user}\"");
        // An unknown user or branch runs the same handshake against a random password, so a
        // client can't find out which ones exist.
        let expected_pw = expected_pw.unwrap_or_else(random_password);
        write_auth_sasl(&mut out);
        stream.write_all(&out).await?;
        out.clear();

        let Some((b'p', init_body)) = read_pg_message(&mut stream, &mut read_buf).await? else {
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

        let Some((b'p', final_body)) = read_pg_message(&mut stream, &mut read_buf).await? else {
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
        if let Err(e) = session.set_at_startup(&name, &value) {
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

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Why a connection stops, or, for `Sql`, why a message was not handled.
enum Stop {
    Sql(SqlError),
    Closed,
    Fatal(&'static str, String),
    Io(std::io::Error),
}

impl From<SqlError> for Stop {
    fn from(e: SqlError) -> Self {
        Self::Sql(e)
    }
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

fn revoked(reason: &str) -> Stop {
    Stop::Fatal("57P01", reason.into())
}

fn protocol_violation(message: impl Into<String>) -> SqlError {
    SqlError::Pg {
        code: "08P01",
        message: message.into(),
    }
}

/// Tells when the server stops or the password that a client used is replaced.
#[derive(Clone)]
struct Revocation {
    shutdown: watch::Receiver<bool>,
    epoch: Option<watch::Receiver<u64>>,
    login_epoch: Option<u64>,
}

impl Revocation {
    fn reason(&self) -> Option<&'static str> {
        if let (Some(expected), Some(rx)) = (self.login_epoch, &self.epoch)
            && *rx.borrow() != expected
        {
            return Some(CREDENTIALS_ROTATED);
        }
        (*self.shutdown.borrow()).then_some(LISTENER_STOPPED)
    }

    /// Resolves once there is a reason. Can be dropped and called again.
    async fn wait(&mut self) -> &'static str {
        loop {
            if let Some(reason) = self.reason() {
                return reason;
            }
            let closed = match &mut self.epoch {
                Some(epoch) => tokio::select! {
                    res = self.shutdown.changed() => res.is_err(),
                    res = epoch.changed() => res.is_err(),
                },
                None => self.shutdown.changed().await.is_err(),
            };
            if closed {
                return LISTENER_STOPPED;
            }
        }
    }
}

/// Answers are sent at the latest when there are this many bytes of them.
const MAX_BUFFERED_ANSWERS: usize = 1024 * 1024;

/// The bytes to and from a client.
struct Link {
    stream: ClientStream<WireStream>,
    read_buf: BytesMut,
    /// Everything in `read_buf` before this was handled.
    read_pos: usize,
    /// Whole messages that were not sent yet.
    out: BytesMut,
    revocation: Revocation,
    tracker: Tracker,
}

/// Resolves once the session has to end, with the reason. Can be dropped and called again.
async fn ended(revocation: &mut Revocation, tracker: &Tracker) -> &'static str {
    tokio::select! {
        biased;
        reason = revocation.wait() => reason,
        () = tracker.terminated() => SESSION_TERMINATED,
    }
}

impl Link {
    /// The next message as positions in `read_buf`. Can be dropped and called again.
    async fn read_frame(&mut self) -> Result<(u8, Range<usize>), Stop> {
        let frame = tokio::select! {
            biased;
            reason = ended(&mut self.revocation, &self.tracker) => return Err(revoked(reason)),
            res = next_pg_frame(
                &mut self.stream,
                &mut self.read_buf,
                &mut self.read_pos,
                MAX_MESSAGE_LEN,
            ) => res,
        };
        match frame {
            Ok(Some((kind, start, end))) => Ok((kind, start..end)),
            Ok(None) => Err(Stop::Closed),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                Err(Stop::Fatal("08P01", "invalid message length".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Does Sync follow, see `sync_follows`? Waits until that is known. The client cannot expect an
    /// answer in the meantime, because it has not even sent Flush.
    async fn sync_follows(&mut self) -> Result<bool, Stop> {
        loop {
            if let Some(found) = sync_follows(&self.read_buf[self.read_pos..]) {
                return Ok(found);
            }
            let read = tokio::select! {
                biased;
                reason = ended(&mut self.revocation, &self.tracker) => return Err(revoked(reason)),
                read = self.stream.read_buf(&mut self.read_buf) => read?,
            };
            if read == 0 {
                return Err(Stop::Closed);
            }
        }
    }

    async fn flush(&mut self) -> Result<(), Stop> {
        if self.out.is_empty() {
            return Ok(());
        }
        let send = async {
            self.stream.write_all(&self.out).await?;
            // TLS may still hold some of it.
            self.stream.flush().await
        };
        tokio::select! {
            biased;
            res = send => res?,
            // A client that does not read would keep its session, and its locks, forever.
            _ = ended(&mut self.revocation, &self.tracker) => return Err(Stop::Closed),
        }
        self.out.clear();
        Ok(())
    }

    async fn write_rows(
        &mut self,
        rows: impl Iterator<Item = Vec<Value>>,
        cols: &[ColumnInfo],
        formats: &[i16],
    ) -> Result<(), Stop> {
        for row in rows {
            write_data_row_checked(&mut self.out, &row, cols, formats)?;
            if self.out.len() > MAX_BUFFERED_ANSWERS {
                self.flush().await?;
            }
        }
        Ok(())
    }

    /// Read more rows of a large result once the client has taken those before, `sent` so far.
    /// Until then this waits without a thread, a lock, or more than one part in memory. As in
    /// PostgreSQL, only the end of the session interrupts a write that the client does not read.
    async fn next_part(
        &mut self,
        session: &mut Session,
        running: Option<&ClientWait>,
        stream: &mut RowStream,
        sent: usize,
    ) -> Result<Vec<Vec<Value>>, Stop> {
        self.flush().await?;
        self.tracker.has_sent(sent as u64);
        // All messages are complete here, so this may also ask whether the client is still there.
        running.map_or(Ok(()), ClientWait::check)?;
        self.check_revoked(session)?;
        Ok(run_sync(|| session.next_rows(stream))?)
    }

    fn check_revoked(&self, session: &Session) -> Result<(), Stop> {
        if !session.is_branch_current() {
            return Err(revoked(BRANCH_DELETED));
        }
        if session.is_terminated() {
            return Err(revoked(SESSION_TERMINATED));
        }
        self.revocation
            .reason()
            .map_or(Ok(()), |reason| Err(revoked(reason)))
    }

    fn write_tag(&mut self, tag: &str) {
        if tag.is_empty() {
            write_empty_query(&mut self.out);
        } else {
            write_command_complete(&mut self.out, tag);
        }
    }
}

/// Is Sync the next message in `buf`, apart from Close, which sqlx sends after every Execute?
/// `None` if that message has not arrived yet. Messages that will fail do not count.
fn sync_follows(buf: &[u8]) -> Option<bool> {
    const MAX_LOOKAHEAD: usize = 4096;
    let mut at = 0;
    loop {
        let kind = *buf.get(at)?;
        if !matches!(kind, b'S' | b'C') {
            return Some(false);
        }
        let len = buf.get(at + 1..at + 5)?;
        let len = u32::from_be_bytes([len[0], len[1], len[2], len[3]]) as usize;
        if kind == b'S' {
            return Some(len == 4);
        }
        let body = at + 5;
        at += 1 + len;
        if len < 4 || at > MAX_LOOKAHEAD {
            return Some(false);
        }
        let mut close = Fields {
            buf: buf.get(body..at)?,
        };
        if close.close_target().is_err() {
            return Some(false);
        }
    }
}

/// Reads the fields of a message.
struct Fields<'a> {
    buf: &'a [u8],
}

impl<'a> Fields<'a> {
    fn bytes(&mut self, len: usize) -> SqlResult<&'a [u8]> {
        let (bytes, rest) = (self.buf.split_at_checked(len))
            .ok_or_else(|| protocol_violation("insufficient data left in message"))?;
        self.buf = rest;
        Ok(bytes)
    }

    fn u16(&mut self) -> SqlResult<u16> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn i32(&mut self) -> SqlResult<i32> {
        let bytes = self.bytes(4)?;
        Ok(i32::from_be_bytes(bytes.try_into().unwrap()))
    }

    fn text(&mut self) -> SqlResult<&'a str> {
        let len = (self.buf.iter().position(|&b| b == 0))
            .ok_or_else(|| protocol_violation("invalid string in message"))?;
        let bytes = self.bytes(len + 1)?;
        utf8(&bytes[..len])
    }

    /// `None` is NULL.
    fn value(&mut self) -> SqlResult<Option<&'a [u8]>> {
        match self.i32()? {
            -1 => Ok(None),
            len => self.bytes(len as u32 as usize).map(Some),
        }
    }

    /// Whether each value is text (0) or binary (1): one for all, or none if all are text.
    fn formats(&mut self) -> SqlResult<Formats<'a>> {
        let len = usize::from(self.u16()?);
        Ok(Formats(self.bytes(len * 2)?))
    }

    fn end(&self) -> SqlResult<()> {
        match self.buf {
            [] => Ok(()),
            _ => Err(protocol_violation("invalid message format")),
        }
    }

    /// The whole Close message: whether it is for a statement, not a portal, and the name.
    fn close_target(&mut self) -> SqlResult<(bool, &'a str)> {
        let kind = self.bytes(1)?[0];
        let name = self.text()?;
        self.end()?;
        match kind {
            b'S' => Ok((true, name)),
            b'P' => Ok((false, name)),
            other => Err(protocol_violation(format!(
                "invalid CLOSE message subtype {other}"
            ))),
        }
    }
}

#[derive(Clone, Copy)]
struct Formats<'a>(&'a [u8]);

impl Formats<'_> {
    fn len(self) -> usize {
        self.0.len() / 2
    }

    fn get(self, i: usize) -> i16 {
        let at = if self.len() == 1 { 0 } else { i * 2 };
        self.0
            .get(at..at + 2)
            .map_or(0, |b| i16::from_be_bytes([b[0], b[1]]))
    }
}

fn check_format(format: i16) -> SqlResult<()> {
    match format {
        0 | 1 => Ok(()),
        _ => Err(SqlError::Pg {
            code: "22023",
            message: format!("unsupported format code: {format}"),
        }),
    }
}

/// Fill `portal` with what a Bind message has after the names.
fn bind(
    session: &Session,
    portal: &mut Portal,
    ps: &Arc<PreparedStmt>,
    name: &str,
    msg: &mut Fields,
    portals: &HashMap<String, Portal>,
    portal_name: &str,
) -> SqlResult<()> {
    let formats = msg.formats()?;
    let count = usize::from(msg.u16()?);
    if formats.len() > 1 && formats.len() != count {
        return Err(protocol_violation(format!(
            "bind message has {} parameter formats but {count} parameters",
            formats.len()
        )));
    }
    if count != ps.param_oids.len() {
        return Err(protocol_violation(format!(
            "bind message supplies {count} parameters, but prepared statement \"{name}\" \
             requires {}",
            ps.param_oids.len()
        )));
    }
    check_can_run(session, &ps.stmt)?;
    if portals.contains_key(portal_name) {
        return Err(SqlError::Pg {
            code: "42P03",
            message: format!("cursor \"{portal_name}\" already exists"),
        });
    }
    portal.run = Run::Dropped;
    portal.told = None;
    if !Arc::ptr_eq(&portal.ps, ps) {
        portal.ps = Arc::clone(ps);
    }
    portal.param_count = count;
    portal.params.clear();
    portal.fast_i64_valid = ps.fast_plan.is_some()
        && count <= portal.fast_i64_params.len()
        && ps.param_oids.iter().all(|o| matches!(o, 20 | 21 | 23)); // Int8 | Int2 | Int4
    for (i, &oid) in ps.param_oids.iter().enumerate() {
        let raw = msg.value()?;
        let format = formats.get(i);
        check_format(format)?;
        if portal.fast_i64_valid {
            let int = match (raw, format, oid) {
                (None, ..) => Some(None),
                (Some(raw), 0, _) => (parse_i64_fast(raw))
                    .filter(|&n| check_int_range(n, &DataType::from_pg_oid(oid)).is_ok())
                    .map(Some),
                (Some(&[a, b]), 1, 21) => Some(Some(i16::from_be_bytes([a, b]).into())),
                (Some(&[a, b, c, d]), 1, 23) => Some(Some(i32::from_be_bytes([a, b, c, d]).into())),
                (Some(raw), 1, 20) => raw.try_into().ok().map(|b| Some(i64::from_be_bytes(b))),
                _ => None,
            };
            if let Some(int) = int {
                portal.fast_i64_params[i] = int;
                continue;
            }
            // Not just integers after all.
            portal.fast_i64_valid = false;
            let ints = portal.fast_i64_params[..i].iter();
            (portal.params).extend(ints.map(|n| n.map_or(Value::Null, Value::Int64)));
        }
        portal.params.push(decode_param(raw, format, oid)?);
    }
    let results = msg.formats()?;
    msg.end()?;
    if results.len() > 1 {
        // They are for the columns that the client knows.
        ps.check_columns(session, &ps.cols)?;
        let columns = ps.columns(session).len();
        if columns > 0 && results.len() != columns {
            return Err(protocol_violation(format!(
                "bind message has {} result formats but query has {columns} columns",
                results.len()
            )));
        }
    }
    portal.result_formats.clear();
    portal
        .result_formats
        .extend((0..results.len()).map(|i| results.get(i)));
    portal.run = Run::New;
    Ok(())
}

/// Can only be used where they are, not as a part of a transaction that spans several messages.
fn ends_or_needs_no_transaction(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Begin { .. }
            | Statement::Commit
            | Statement::Rollback { .. }
            | Statement::Savepoint(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::Empty
    )
}

fn is_copy(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::CopyFromStdin { .. } | Statement::CopyToStdout { .. }
    )
}

/// Does it send rows after it has changed something?
fn returns_written_rows(stmt: &Statement) -> bool {
    match stmt {
        Statement::Insert(s) => !s.returning.is_empty(),
        Statement::Update(s) => !s.returning.is_empty(),
        Statement::Delete(s) => !s.returning.is_empty(),
        Statement::Query(q) => q
            .with
            .iter()
            .any(|cte| !matches!(cte.body, CteBody::Query(_))),
        _ => false,
    }
}

fn runs_outside_transactions(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Vacuum
            | Statement::DiscardAll
            | Statement::CreateDatabase { .. }
            | Statement::DropDatabase { .. }
    )
}

fn check_can_run(session: &Session, stmt: &Statement) -> SqlResult<()> {
    match stmt {
        Statement::Commit | Statement::Rollback { .. } => Ok(()),
        _ => session.check_not_aborted(),
    }
}

fn undefined_statement(name: &str) -> SqlError {
    SqlError::Pg {
        code: "26000",
        message: format!("prepared statement \"{name}\" does not exist"),
    }
}

fn undefined_portal(name: &str) -> SqlError {
    SqlError::Pg {
        code: "34000",
        message: format!("portal \"{name}\" does not exist"),
    }
}

/// Clients can't read more columns than this.
const MAX_COLUMNS: usize = 1664;

fn check_columns(cols: &[ColumnInfo]) -> SqlResult<()> {
    if cols.len() <= MAX_COLUMNS {
        return Ok(());
    }
    Err(SqlError::Pg {
        code: "54011",
        message: format!("target lists can have at most {MAX_COLUMNS} entries"),
    })
}

struct Connection {
    link: Link,
    session: Session,
    listener: Listener,
    prepared: HashMap<String, Arc<PreparedStmt>>,
    /// The statement of the last Bind, which is likely that of the next one.
    last_stmt: Option<(String, Arc<PreparedStmt>)>,
    portals: HashMap<String, Portal>,
    /// Kept for its buffers when it can't be used any longer.
    unnamed_portal: Option<Portal>,
    /// How many portals there were so far.
    portal_count: u64,
    /// The savepoints of the transaction, and `portal_count` when they were made.
    savepoints: Vec<(String, u64)>,
    /// The transaction ends at this time if the client says nothing until then.
    idle_deadline: Option<Instant>,
    /// After an error in the extended protocol.
    skip_until_sync: bool,
}

async fn handle_connection(
    client: Client,
    hub: NotifyHub,
    shutdown: watch::Receiver<bool>,
    epoch: Option<watch::Receiver<u64>>,
    telemetry: Option<Arc<BranchTelemetry>>,
) -> std::io::Result<()> {
    let Client {
        stream,
        read_buf,
        session,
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

    let revocation = Revocation {
        shutdown,
        epoch,
        login_epoch,
    };
    // Cancel any running query immediately if this session is revoked (rotation or listener stop).
    let _revoke_canceller = {
        let interrupt = session.interrupt();
        let mut revocation = revocation.clone();
        AbortOnDrop(tokio::spawn(async move {
            revocation.wait().await;
            interrupt.cancel();
        }))
    };
    let stream = ClientStream::new(stream);
    session.interrupt().watch_client(stream.watch());
    let mut conn = Connection {
        link: Link {
            stream,
            read_buf,
            read_pos: 0,
            out,
            revocation,
            tracker,
        },
        session,
        listener: Listener {
            hub,
            pid,
            channels: HashSet::new(),
            subscription: None,
        },
        prepared: HashMap::new(),
        last_stmt: None,
        portals: HashMap::new(),
        unnamed_portal: None,
        portal_count: 0,
        savepoints: Vec::new(),
        idle_deadline: None,
        skip_until_sync: false,
    };
    match conn.serve().await {
        Ok(()) | Err(Stop::Closed) => Ok(()),
        Err(Stop::Io(e)) => Err(e),
        Err(Stop::Sql(e)) => Err(std::io::Error::other(e)),
        Err(Stop::Fatal(code, message)) => {
            let Connection { link, session, .. } = conn;
            // Release its locks before telling anyone.
            drop(session);
            let Link {
                mut stream,
                mut out,
                tracker,
                ..
            } = link;
            drop(tracker);
            if code == "57P01" {
                // These could be rows of a branch that was replaced.
                out.clear();
            }
            write_fatal_error_response(&mut out, code, &message);
            let _ = tokio::time::timeout(GOODBYE_TIMEOUT, stream.write_all(&out)).await;
            let _ = tokio::time::timeout(GOODBYE_TIMEOUT, stream.shutdown()).await;
            Ok(())
        }
    }
}

/// How long to wait for a client to read why it is disconnected.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(5);

impl Connection {
    async fn serve(&mut self) -> Result<(), Stop> {
        self.link.flush().await?;
        loop {
            let (kind, body) = self.next_message().await?;
            if kind == b'X' {
                return Ok(());
            }
            // `out` can hold rows read by an earlier message, possibly after the branch was
            // replaced or its password was rotated.
            self.check_revoked()?;
            if !b"QPBDECHSdcfF".contains(&kind) {
                let message = format!("invalid frontend message type {kind}");
                return Err(Stop::Fatal("08P01", message));
            }
            if self.skip_until_sync && kind != b'S' {
                continue;
            }
            let res = match kind {
                b'Q' => self.simple_query(body).await,
                b'P' => self.parse(body).map_err(Stop::Sql),
                b'B' => self.bind(body).map_err(Stop::Sql),
                b'D' => self.describe(body).map_err(Stop::Sql),
                b'E' => self.execute(body).await,
                b'C' => self.close(body).map_err(Stop::Sql),
                b'H' if body.is_empty() => self.link.flush().await,
                b'S' if body.is_empty() => self.sync().await,
                b'H' => Err(protocol_violation("invalid message format").into()),
                b'S' => {
                    self.fail(&protocol_violation("invalid message format"));
                    self.ready().await
                }
                b'F' => {
                    self.fail(&SqlError::feature_not_supported("function calls"));
                    self.ready().await
                }
                // Data of a COPY that has failed already.
                _ => Ok(()),
            };
            match res {
                Ok(()) if self.link.out.len() <= MAX_BUFFERED_ANSWERS => {}
                Ok(()) => self.link.flush().await?,
                // Only messages of the extended protocol get here.
                Err(Stop::Sql(e)) => {
                    // It may have failed because the session has to end.
                    self.check_revoked()?;
                    self.fail(&e);
                    self.skip_until_sync = true;
                    // The client may wait for it before it sends Sync.
                    self.link.flush().await?;
                }
                Err(stop) => return Err(stop),
            }
        }
    }

    /// Wait for a message, and send notifications in the meantime.
    async fn next_message(&mut self) -> Result<(u8, Range<usize>), Stop> {
        loop {
            // A transaction does not hear of anything until it ends.
            let sub = (self.listener.subscription.as_mut())
                .filter(|_| self.session.tx_status_byte() == b'I');
            let Some(sub) = sub else {
                let Some(deadline) = self.idle_deadline.take() else {
                    return self.link.read_frame().await;
                };
                let frame = tokio::time::timeout_at(deadline.into(), self.link.read_frame());
                return frame.await.unwrap_or_else(|_| {
                    let message = "terminating connection due to idle-in-transaction timeout";
                    Err(Stop::Fatal("25P03", message.into()))
                });
            };
            let notification = tokio::select! {
                biased;
                frame = self.link.read_frame() => return frame,
                notification = sub.rx.recv() => notification,
            };
            self.check_revoked()?;
            (self.listener).write(notification, &self.session, &mut self.link.out);
            self.link.flush().await?;
        }
    }

    fn check_revoked(&self) -> Result<(), Stop> {
        self.link.check_revoked(&self.session)
    }

    /// Report an error and end the implicit transaction, if any.
    fn fail(&mut self, e: &SqlError) {
        if self.session.in_implicit_transaction() {
            let rollback = Statement::Rollback { to_savepoint: None };
            let _ = self.session.execute_stmt(&rollback, &[]);
            self.link.tracker.transaction_ended(false);
            self.drop_portals();
        } else {
            self.session.fail_transaction();
        }
        self.session.take_channel_actions();
        self.write_notices();
        write_sql_error(&mut self.link.out, e);
    }

    /// What functions had to say while the last statement ran.
    fn write_notices(&mut self) {
        for notice in self.session.take_notices() {
            write_notice(&mut self.link.out, &notice);
        }
    }

    /// Portals do not outlive their transaction.
    fn drop_portals(&mut self) {
        self.savepoints.clear();
        self.portals.clear();
        if let Some(portal) = &mut self.unnamed_portal {
            portal.run = Run::Dropped;
        }
    }

    async fn ready(&mut self) -> Result<(), Stop> {
        let status = self.session.tx_status_byte();
        if status == b'I' {
            self.drop_portals();
            while let Some(sub) = &mut self.listener.subscription {
                let notification = match sub.rx.try_recv() {
                    Ok(msg) => Ok(msg),
                    Err(broadcast::error::TryRecvError::Lagged(n)) => {
                        Err(broadcast::error::RecvError::Lagged(n))
                    }
                    Err(broadcast::error::TryRecvError::Closed) => {
                        Err(broadcast::error::RecvError::Closed)
                    }
                    Err(broadcast::error::TryRecvError::Empty) => break,
                };
                (self.listener).write(notification, &self.session, &mut self.link.out);
            }
        }
        self.check_revoked()?;
        self.link.tracker.ready(&self.session);
        write_ready_for_query(&mut self.link.out, status);
        self.link.flush().await?;
        self.idle_deadline = match status {
            b'I' => None,
            _ => (self.session.idle_in_transaction_timeout())
                .and_then(|timeout| Instant::now().checked_add(timeout)),
        };
        Ok(())
    }

    async fn sync(&mut self) -> Result<(), Stop> {
        self.skip_until_sync = false;
        if self.session.in_implicit_transaction()
            && let Err(e) = self.commit_implicit().await
        {
            self.fail(&e);
        }
        self.ready().await
    }

    async fn commit_implicit(&mut self) -> SqlResult<()> {
        let res = commit(&mut self.session).await;
        if !self.session.in_implicit_transaction() {
            let committed = matches!(res, Ok("COMMIT"));
            self.link.tracker.transaction_ended(committed);
        }
        res?;
        self.listener.apply(&mut self.session);
        Ok(())
    }

    /// Report a statement that has run, unless the connection ends with it.
    fn finish<T>(
        &self,
        running: Option<Running>,
        query: Option<&TrackedQuery>,
        stmt: &Statement,
        res: Result<T, Stop>,
        affected: impl Fn(&T) -> Affected,
    ) -> Result<T, Stop> {
        let (done, res) = match res {
            Ok(v) => (Ok(affected(&v)), Ok(v)),
            Err(Stop::Sql(e)) => (Err(e), Err(())),
            Err(stop) => return Err(stop),
        };
        (self.link.tracker).end(running, query, &self.session, stmt, &done);
        match (res, done) {
            (Ok(v), _) => Ok(v),
            (_, Err(e)) => Err(Stop::Sql(e)),
            (Err(()), Ok(_)) => unreachable!("a failed statement has an error"),
        }
    }

    async fn simple_query(&mut self, body: Range<usize>) -> Result<(), Stop> {
        match self.run_simple_query(body).await {
            Err(Stop::Sql(e)) => self.fail(&e),
            res => res?,
        }
        self.ready().await
    }

    async fn run_simple_query(&mut self, body: Range<usize>) -> Result<(), Stop> {
        self.forget_statement("");
        let mut msg = Fields {
            buf: &self.link.read_buf[body],
        };
        let sql = msg.text()?;
        msg.end()?;
        let mut stmts =
            kvist_sql::parse_sql(sql).inspect_err(|e| self.link.tracker.parse_failed(sql, e))?;
        let queries = match stmts.len() {
            0 => Vec::new(),
            n => self.link.tracker.queries(sql, n),
        };
        if stmts.is_empty() {
            stmts.push(Statement::Empty);
        }
        if let Some(portal) = &mut self.unnamed_portal {
            portal.run = Run::Dropped;
        }
        // Several statements are one transaction.
        let several = stmts.len() > 1;
        for (i, stmt) in stmts.iter().enumerate() {
            self.check_revoked()?;
            let query = queries.get(i);
            let running = self.link.tracker.begin(query, &self.session);
            let is_copy = is_copy(stmt);
            let is_upload = matches!(stmt, Statement::CopyFromStdin { .. });
            // Statements that came before it without a Sync still wait for theirs.
            let needs_transaction = self.session.needs_transaction(stmt);
            let commits = several
                || (is_upload || needs_transaction) && self.session.tx_status_byte() == b'I';
            if needs_transaction || several && !ends_or_needs_no_transaction(stmt) {
                self.session.begin_implicit()?;
            }
            let res = match is_copy {
                true => self.copy(stmt).await.map(Cow::from),
                false => self.run_simple(stmt).await,
            };
            let tag = self.finish(running, query, stmt, res, |tag| Affected::from_tag(tag))?;
            self.end_statement(stmt)?;
            if commits && i + 1 == stmts.len() && self.session.in_implicit_transaction() {
                self.commit_implicit().await?;
            }
            self.link.write_tag(&tag);
        }
        Ok(())
    }

    fn end_statement(&mut self, stmt: &Statement) -> Result<(), Stop> {
        self.check_revoked()?;
        self.write_notices();
        self.listener.apply(&mut self.session);
        match stmt {
            Statement::Commit | Statement::Rollback { to_savepoint: None } => self.drop_portals(),
            Statement::Savepoint(name) => {
                self.savepoints.push((name.clone(), self.portal_count));
            }
            Statement::ReleaseSavepoint(name) => {
                if let Some(at) = self.savepoint(name) {
                    self.savepoints.truncate(at);
                }
            }
            Statement::Rollback {
                to_savepoint: Some(name),
            } => {
                if let Some(at) = self.savepoint(name) {
                    self.savepoints.truncate(at + 1);
                    self.drop_portals_since(self.savepoints[at].1);
                }
            }
            Statement::Deallocate(Some(name)) => {
                if !self.prepared.contains_key(name) {
                    return Err(undefined_statement(name).into());
                }
                self.forget_statement(name);
            }
            Statement::Deallocate(None) => self.forget_all_statements(),
            Statement::DiscardAll => {
                self.forget_all_statements();
                self.drop_portals();
            }
            _ => {}
        }
        Ok(())
    }

    /// Position of the newest savepoint with this name.
    fn savepoint(&self, name: &str) -> Option<usize> {
        (self.savepoints.iter()).rposition(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// Drop the portals that are newer than the first `count`.
    fn drop_portals_since(&mut self, count: u64) {
        self.portals.retain(|_, portal| portal.number <= count);
        if let Some(portal) = &mut self.unnamed_portal
            && portal.number > count
        {
            portal.run = Run::Dropped;
        }
    }

    /// The unnamed statement stays, as in PostgreSQL: it is that of the driver.
    fn forget_all_statements(&mut self) {
        self.prepared.retain(|name, _| name.is_empty());
        self.last_stmt = None;
    }

    /// Run one statement of a simple query and write its rows as text.
    async fn run_simple(&mut self, stmt: &Statement) -> Result<Cow<'static, str>, Stop> {
        if let Statement::Update(upd) = stmt
            && self.session.allows_fast_path()
            && let Some(plan) = compile_pk_update(&self.session, upd)
            && let Some(n) = plan.run(&mut self.session, None).await?
        {
            return Ok(format!("UPDATE {n}").into());
        }
        let (qr, rest) = match stmt {
            stmt if self.session.can_stream(stmt) => {
                let session = &mut self.session;
                run_sync(|| session.execute_in_parts(stmt, &[], Vec::new(), |_| Ok(())))?
            }
            _ => (
                run_statement(&mut self.session, stmt, &[], &[]).await?,
                None,
            ),
        };
        self.check_revoked()?;
        if !qr.columns.is_empty() || !qr.rows.is_empty() || qr.command_tag.starts_with("SELECT") {
            check_columns(&qr.columns)?;
            write_row_description(&mut self.link.out, &qr.columns, &[0]);
        }
        let mut sent = qr.rows.len();
        let rows = qr.rows.into_iter();
        self.link.write_rows(rows, &qr.columns, &[0]).await?;
        let Some((mut stream, running)) = rest else {
            return Ok(qr.command_tag.into());
        };
        while !stream.is_done() {
            let part = (self.link)
                .next_part(&mut self.session, Some(&running), &mut stream, sent)
                .await?;
            sent += part.len();
            (self.link.write_rows(part.into_iter(), &qr.columns, &[0])).await?;
        }
        Ok(format!("SELECT {sent}").into())
    }

    fn forget_statement(&mut self, name: &str) {
        self.prepared.remove(name);
        if self
            .last_stmt
            .as_ref()
            .is_some_and(|(last, _)| last == name)
        {
            self.last_stmt = None;
        }
    }

    fn parse(&mut self, body: Range<usize>) -> SqlResult<()> {
        let res = self.prepare(body.clone());
        if let Err(e) = &res {
            let mut msg = Fields {
                buf: &self.link.read_buf[body],
            };
            if let (Ok(_), Ok(sql)) = (msg.text(), msg.text()) {
                self.link.tracker.parse_failed(sql, e);
            }
        }
        res
    }

    fn prepare(&mut self, body: Range<usize>) -> SqlResult<()> {
        let mut msg = Fields {
            buf: &self.link.read_buf[body],
        };
        let name = msg.text()?.to_string();
        let sql = msg.text()?;
        let mut oids = Vec::new();
        for _ in 0..msg.u16()? {
            oids.push(msg.i32()?);
        }
        msg.end()?;
        let stmt = parse_one(sql);
        let tracked = stmt
            .as_ref()
            .ok()
            .and_then(|_| self.link.tracker.query(sql));
        if name.is_empty() {
            self.forget_statement("");
        }
        let stmt = stmt?;
        if !matches!(stmt, Statement::Empty) {
            check_can_run(&self.session, &stmt)?;
        }
        self.session.refresh_catalog();
        let known: Vec<_> = oids.iter().map(|&oid| param_type(oid)).collect();
        let param_types = self.session.parameter_types(&stmt, &known)?;
        oids.resize(param_types.len(), 0);
        for (oid, t) in oids.iter_mut().zip(&param_types) {
            if *oid == 0 {
                // Drivers need to know how to encode it.
                *oid = t.as_ref().unwrap_or(&DataType::Text).pg_oid();
            }
        }
        if self.prepared.contains_key(&name) {
            return Err(SqlError::Pg {
                code: "42P05",
                message: format!("prepared statement \"{name}\" already exists"),
            });
        }
        let source = Prepared {
            stmt,
            tracked,
            param_oids: oids,
            param_types,
        };
        let ps = Arc::new(PreparedStmt::new(&self.session, source.into()));
        self.prepared.insert(name.clone(), Arc::clone(&ps));
        self.last_stmt = Some((name, ps));
        write_parse_complete(&mut self.link.out);
        Ok(())
    }

    fn bind(&mut self, body: Range<usize>) -> SqlResult<()> {
        let mut msg = Fields {
            buf: &self.link.read_buf[body],
        };
        let portal_name = msg.text()?;
        let name = msg.text()?;
        if self.last_stmt.as_ref().is_none_or(|(last, _)| last != name) {
            let ps = self
                .prepared
                .get(name)
                .ok_or_else(|| undefined_statement(name))?;
            self.last_stmt = Some((name.to_string(), Arc::clone(ps)));
        }
        let Some((_, ps)) = &mut self.last_stmt else {
            return Err(undefined_statement(name));
        };
        if !ps.is_current(&self.session)
            && let Some(new) = ps.renewed(&self.session, false)
        {
            *ps = new;
            self.prepared.insert(name.to_string(), Arc::clone(ps));
        }
        let failed = |e: &SqlError| self.link.tracker.bind_failed(ps.tracked.as_ref(), e);
        if portal_name.is_empty() {
            // Its buffers are used again, so this allocates nothing.
            let portal = self.unnamed_portal.get_or_insert_with(|| Portal::new(ps));
            bind(&self.session, portal, ps, name, &mut msg, &self.portals, "")
                .inspect_err(failed)?;
            self.portal_count += 1;
            portal.number = self.portal_count;
        } else {
            let mut portal = Portal::new(ps);
            bind(
                &self.session,
                &mut portal,
                ps,
                name,
                &mut msg,
                &self.portals,
                portal_name,
            )
            .inspect_err(failed)?;
            self.portal_count += 1;
            portal.number = self.portal_count;
            self.portals.insert(portal_name.to_string(), portal);
        }
        write_bind_complete(&mut self.link.out);
        Ok(())
    }

    fn describe(&mut self, body: Range<usize>) -> SqlResult<()> {
        let mut msg = Fields {
            buf: &self.link.read_buf[body],
        };
        let kind = msg.bytes(1)?[0];
        let name = msg.text()?;
        msg.end()?;
        self.session.refresh_catalog();
        let out = &mut self.link.out;
        match kind {
            b'S' => {
                let ps = (self.prepared.get_mut(name)).ok_or_else(|| undefined_statement(name))?;
                ps.check_describe(&self.session)?;
                if !ps.is_current(&self.session)
                    && let Some(new) = ps.renewed(&self.session, true)
                {
                    *ps = new;
                    self.last_stmt = None;
                }
                write_parameter_description(out, &ps.param_oids);
                ps.describe(&self.session, &[0], out);
            }
            b'P' => {
                let portal = match name {
                    "" => self.unnamed_portal.as_mut(),
                    _ => self.portals.get_mut(name),
                };
                let portal = (portal.filter(|p| !matches!(p.run, Run::Dropped)))
                    .ok_or_else(|| undefined_portal(name))?;
                portal.ps.check_describe(&self.session)?;
                portal.told = (!portal.ps.is_current(&self.session))
                    .then(|| portal.ps.columns(&self.session).into_owned());
                portal
                    .ps
                    .describe(&self.session, &portal.result_formats, out);
            }
            other => {
                return Err(protocol_violation(format!(
                    "invalid DESCRIBE message subtype {other}"
                )));
            }
        }
        Ok(())
    }

    fn close(&mut self, body: Range<usize>) -> SqlResult<()> {
        let mut msg = Fields {
            buf: &self.link.read_buf[body],
        };
        match msg.close_target()? {
            (true, name) => {
                let name = name.to_string();
                self.forget_statement(&name);
            }
            (false, "") => self.unnamed_portal = None,
            (false, name) => {
                self.portals.remove(name);
            }
        }
        write_close_complete(&mut self.link.out);
        Ok(())
    }

    async fn execute(&mut self, body: Range<usize>) -> Result<(), Stop> {
        let mut msg = Fields {
            buf: &self.link.read_buf[body.clone()],
        };
        let name = msg.text()?;
        let max_rows = usize::try_from(msg.i32()?).unwrap_or(0);
        msg.end()?;
        let portal = match name {
            "" => self.unnamed_portal.as_mut(),
            _ => self.portals.get_mut(name),
        };
        let portal = (portal.filter(|p| !matches!(p.run, Run::Dropped)))
            .ok_or_else(|| undefined_portal(name))?;
        let ps = Arc::clone(&portal.ps);
        match &portal.run {
            Run::New => {}
            Run::Rows { is_large, rest, .. } => {
                self.session.check_not_aborted()?;
                let running = match rest {
                    Some(_) => Some(self.session.wait_for_client()?),
                    None => None,
                };
                let (is_large, started) = (*is_large, Instant::now());
                let res = portal
                    .write_rows(
                        &mut self.link,
                        &mut self.session,
                        running.as_ref(),
                        max_rows,
                    )
                    .await;
                let done = match &res {
                    Ok(sent) => Some(Ok(*sent)),
                    Err(Stop::Sql(e)) => Some(Err(e)),
                    Err(_) => None,
                };
                if let Some(done) = done.filter(|_| is_large) {
                    let took = started.elapsed();
                    (self.link.tracker).fetched(ps.tracked.as_ref(), took, done);
                }
                return res.map(drop);
            }
            Run::Done(_) | Run::Dropped => {
                self.session.check_not_aborted()?;
                let Run::Done(Some(tag)) = portal.run else {
                    return Err(Stop::Sql(SqlError::Pg {
                        code: "55000",
                        message: format!("portal \"{name}\" cannot be run"),
                    }));
                };
                self.link.write_tag(tag);
                return Ok(());
            }
        }
        // Everything up to the next Sync is one transaction. If that is only this statement, it
        // commits on its own, and runs again by itself after a lost race (40001).
        let shares_transaction = match &ps.stmt {
            stmt if ends_or_needs_no_transaction(stmt) || runs_outside_transactions(stmt) => false,
            // The client may wait for `CopyInResponse` before it sends anything else.
            Statement::CopyFromStdin { .. } => true,
            _ if self.session.tx_status_byte() != b'I' => true,
            stmt if self.session.needs_transaction(stmt) => true,
            _ => !self.link.sync_follows().await?,
        };
        self.check_revoked()?;
        // Fetching more rows of a portal, as above, is not another call of its query.
        let running = self.link.tracker.begin(ps.tracked.as_ref(), &self.session);
        let res = self
            .run_portal(body, &ps, max_rows, shares_transaction)
            .await;
        self.finish(running, ps.tracked.as_ref(), &ps.stmt, res, |done| *done)
            .map(drop)
    }

    /// Run a portal for the first time.
    async fn run_portal(
        &mut self,
        body: Range<usize>,
        ps: &PreparedStmt,
        max_rows: usize,
        shares_transaction: bool,
    ) -> Result<Affected, Stop> {
        let mut msg = Fields {
            buf: &self.link.read_buf[body],
        };
        let portal = match msg.text()? {
            "" => self.unnamed_portal.as_mut(),
            name => self.portals.get_mut(name),
        };
        let portal = portal.ok_or_else(|| undefined_portal(""))?;
        if shares_transaction {
            self.session.begin_implicit()?;
        }
        if let Some(plan) = &ps.fast_plan
            && max_rows == 0
            && portal.told.is_none()
            && portal
                .result_formats
                .iter()
                .all(|&f| check_format(f).is_ok())
            && let Some(done) = plan
                .run(&mut self.session, portal, &mut self.link.out)
                .await?
        {
            portal.run = Run::Done(matches!(plan, FastPlan::PkSelect(_)).then_some("SELECT 0"));
            self.check_revoked()?;
            return Ok(done);
        }
        if is_copy(&ps.stmt) {
            portal.run = Run::Done(None);
            let tag = self.copy(&ps.stmt).await?;
            self.link.write_tag(&tag);
            return Ok(Affected::from_tag(&tag));
        }
        let told = portal.told.as_deref().unwrap_or(&ps.cols);
        let formats = &portal.result_formats;
        let mut rest = None;
        let qr = if !shares_transaction
            && formats.iter().any(|&f| f != 0)
            && returns_written_rows(&ps.stmt)
        {
            let params = portal.params();
            run_sync(|| run_encodable_write(&mut self.session, ps, &params, formats, told))?
        } else if self.session.can_stream(&ps.stmt) {
            let (params, types) = (portal.params(), ps.param_types.clone());
            let (session, check) = (&mut self.session, |s: &Session| match told {
                [] => Ok(()),
                told => ps.check_columns(s, told),
            });
            let qr;
            (qr, rest) = run_sync(|| session.execute_in_parts(&ps.stmt, &params, types, check))?;
            qr
        } else if told.is_empty() {
            let params = portal.params();
            run_statement(&mut self.session, &ps.stmt, &params, &ps.param_types).await?
        } else {
            let (params, types) = (portal.params(), ps.param_types.clone());
            let (session, check) = (&mut self.session, |s: &Session| ps.check_columns(s, told));
            run_sync(|| session.execute_checked(&ps.stmt, &params, types, check))?
        };
        for notice in self.session.take_notices() {
            write_notice(&mut self.link.out, &notice);
        }
        self.listener.apply(&mut self.session);
        let tag = qr.command_tag;
        let done = Affected::from_tag(&tag);
        if qr.columns.is_empty() && qr.rows.is_empty() && !tag.starts_with("SELECT") {
            portal.run = Run::Done(tag.is_empty().then_some(""));
            self.end_statement(&ps.stmt)?;
            self.link.write_tag(&tag);
            return Ok(done);
        }
        check_columns(&qr.columns)?;
        for &format in &portal.result_formats {
            check_format(format)?;
        }
        let cols = encoded_columns(&self.session, ps, told, qr.columns, formats);
        let (stream, running) = rest.unzip();
        let is_large = stream.is_some();
        portal.run = Run::Rows {
            cols,
            rows: qr.rows.into_iter(),
            rest: stream.map(Box::new),
            is_large,
            tag,
        };
        let sent = portal
            .write_rows(
                &mut self.link,
                &mut self.session,
                running.as_ref(),
                max_rows,
            )
            .await?;
        self.check_revoked()?;
        // Nobody knows how many more there are.
        Ok(match is_large {
            true => Affected::returned(sent),
            false => done,
        })
    }

    /// `COPY`. Returns the tag.
    async fn copy(&mut self, stmt: &Statement) -> Result<String, Stop> {
        match stmt {
            Statement::CopyToStdout { .. } => self.copy_out(stmt).await,
            _ => self.copy_in(stmt).await,
        }
    }

    /// `COPY ... TO STDOUT`. Rows are read and sent in parts.
    async fn copy_out(&mut self, stmt: &Statement) -> Result<String, Stop> {
        let session = &mut self.session;
        let mut copy = run_sync(|| session.begin_copy_out(stmt))?;
        check_columns(&copy.columns)?;
        // It can be cancelled until the last row is sent.
        let running = self.session.wait_for_client()?;
        self.check_revoked()?;
        write_copy_out_response(&mut self.link.out, copy.columns.len());
        let mut line = Vec::new();
        if copy.format.header != CopyHeader::None {
            let names = (copy.columns.iter()).map(|c| Some(Cow::Borrowed(c.name.as_bytes())));
            write_record(&mut line, &copy.format, names, |_| false);
            write_copy_data(&mut self.link.out, &line);
        }
        let forced: Vec<bool> = (copy.columns.iter())
            .map(|c| (copy.format.csv.as_ref()).is_some_and(|f| f.force_quote.includes(&c.name)))
            .collect();
        let mut sent = 0;
        while let Some(rows) = {
            let session = &self.session;
            run_sync(|| session.copy_out_rows(&mut copy))?
        } {
            for row in rows {
                let fields = (row.iter().zip(&copy.columns)).map(|(v, c)| match v {
                    Value::Text(s) => Some(Cow::Borrowed(s.as_bytes())),
                    v => encode_field(v, &c.data_type, 0).map(Cow::Owned),
                });
                line.clear();
                write_record(&mut line, &copy.format, fields, |i| forced[i]);
                write_copy_data(&mut self.link.out, &line);
                sent += 1;
                if self.link.out.len() > MAX_BUFFERED_ANSWERS {
                    self.link.flush().await?;
                    running.check()?;
                }
            }
            running.check()?;
            self.check_revoked()?;
        }
        write_copy_done(&mut self.link.out);
        Ok(format!("COPY {sent}"))
    }

    /// `COPY ... FROM STDIN`. The rows are written in parts, to keep little of a large upload in
    /// memory, so someone has to commit afterwards.
    async fn copy_in(&mut self, stmt: &Statement) -> Result<String, Stop> {
        let mut copy = self.session.begin_copy_in(stmt)?;
        // Kept to the end, so that no cancel gets lost between two parts.
        let upload = self.session.wait_for_client()?;
        self.session.begin_implicit()?;
        write_copy_in_response(&mut self.link.out, copy.column_count());
        self.link.flush().await?;

        let mut look = tokio::time::interval(COPY_CHECK_EVERY);
        let max_bytes = max_copy_bytes();
        let (mut received, mut copied, mut at_end) = (0, 0, false);
        while !at_end {
            let (kind, body) = tokio::select! {
                biased;
                _ = look.tick() => {
                    upload.check()?;
                    continue;
                }
                frame = self.link.read_frame() => frame?,
            };
            self.check_revoked()?;
            match kind {
                b'd' => {
                    received += body.len();
                    if received > max_bytes {
                        return Err(Stop::Sql(SqlError::Pg {
                            code: "54000",
                            message: format!(
                                "COPY from stdin payload exceeds maximum size of {max_bytes} \
                                 bytes (set KVIST_MAX_COPY_BYTES to raise)"
                            ),
                        }));
                    }
                    copy.push(&self.link.read_buf[body]);
                }
                b'c' => {
                    copy.finish();
                    at_end = true;
                }
                b'f' => {
                    let mut msg = Fields {
                        buf: &self.link.read_buf[body],
                    };
                    return Err(Stop::Sql(SqlError::Pg {
                        code: "57014",
                        message: format!("{COPY_FAILED}: {}", msg.text()?),
                    }));
                }
                // Extended protocol clients send Sync right after Execute.
                b'S' | b'H' => continue,
                other => {
                    self.fail(&protocol_violation(format!(
                        "unexpected message type 0x{other:02X} during COPY from stdin"
                    )));
                    let message = "terminating connection because protocol synchronization was \
                                   lost";
                    return Err(Stop::Fatal("08P01", message.into()));
                }
            }
            if at_end || copy.ready_bytes().is_none_or(|n| n >= COPY_CHUNK_BYTES) {
                let session = &mut self.session;
                copied += run_sync(|| session.copy_rows(&mut copy))?;
            }
        }
        upload.check()?;
        self.check_revoked()?;
        Ok(format!("COPY {copied}"))
    }
}

/// How often a `COPY` that waits for its client looks if it was cancelled.
const COPY_CHECK_EVERY: Duration = Duration::from_millis(100);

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
const STARTUP_SETTINGS: [&str; 5] = [
    "statement_timeout",
    "lock_timeout",
    "idle_in_transaction_session_timeout",
    "client_connection_check_interval",
    "application_name",
];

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
            _ if code >> 16 != PROTOCOL_MAJOR => {
                let (major, minor) = (code >> 16, code & 0xffff);
                let message = format!(
                    "unsupported frontend protocol {major}.{minor}: server supports 3.0 to 3.0"
                );
                return refuse(stream, "0A000", &message).await;
            }
            _ if body.last() != Some(&0) => {
                let message = "invalid startup packet layout: expected terminator as last byte";
                return refuse(stream, "08P01", message).await;
            }
            _ => {
                let mut unknown = Vec::new();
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
                        k if k.starts_with("_pq_.") => unknown.push(k.to_string()),
                        _ => {}
                    }
                }
                if code & 0xffff > 0 || !unknown.is_empty() {
                    // The client decides whether 3.0 without these options is enough.
                    let mut out = BytesMut::new();
                    write_negotiate_protocol_version(&mut out, 0, &unknown);
                    stream.write_all(&out).await?;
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
        }
    }
    Ok(None)
}

async fn refuse(
    mut stream: WireStream,
    code: &str,
    message: &str,
) -> std::io::Result<Option<Startup>> {
    let mut out = BytesMut::new();
    write_fatal_error_response(&mut out, code, message);
    stream.write_all(&out).await?;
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

#[cfg(test)]
mod tests {
    use kvist_store::{SimIo, StoreConfig, SystemClock};

    use super::*;

    /// `prepared_inserts_store_the_same_bytes_as_other_inserts` checks what such a plan writes.
    #[test]
    fn inserts_of_integers_and_times_without_a_key_need_no_planning() {
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let clock = Arc::new(SystemClock);
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();
        let mut session = Session::new(store, "main");
        let create = "CREATE TABLE t (local TIMESTAMP, zoned TIMESTAMPTZ, a INT2, b INT4, c INT8,
                                      no_param INT, no_time TIMESTAMP, omitted TEXT, last INT)";
        session.execute_sql(create).unwrap();
        let insert = "INSERT INTO t (local, zoned, a, b, c, no_param, no_time, last)
                      VALUES (now(), now(), 7, $1, 9000000000, $2, NULL, 9)";
        let plan = FastPlan::compile(&session, &parse_one(insert).unwrap());
        assert!(matches!(plan, Some(FastPlan::KeylessInsert(_))));
    }

    #[test]
    fn sync_is_found_behind_close_however_it_is_split() {
        let close = b"C\0\0\0\x06P\0";
        let sync = b"S\0\0\0\x04";
        for closes in 0..3 {
            let buf = [close.repeat(closes).as_slice(), sync].concat();
            for end in 0..buf.len() {
                assert_eq!(sync_follows(&buf[..end]), None, "{end}");
            }
            assert_eq!(sync_follows(&buf), Some(true));
        }
        assert_eq!(sync_follows(b"H\0\0\0\x04"), Some(false));
        assert_eq!(
            sync_follows(&[close.as_slice(), b"B"].concat()),
            Some(false)
        );
        // Broken messages are left to the main loop, and endless Close messages are not buffered.
        assert_eq!(sync_follows(b"C\0\0\0\0S"), Some(false));
        assert_eq!(sync_follows(b"C\x7f\0\0\0"), Some(false));
        assert_eq!(sync_follows(b"C\0\0\0\x06X\0S\0\0\0\x04"), Some(false));
        assert_eq!(sync_follows(b"S\0\0\0\x05"), Some(false));
        assert_eq!(sync_follows(&close.repeat(1000)), Some(false));
    }
}
