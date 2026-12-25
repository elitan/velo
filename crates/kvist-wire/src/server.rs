use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Buf, BytesMut};
use kvist_sql::ast::{BinaryOp, Expr, InsertSource, SelectItem, SetExpr, Statement, TableFactor};
use kvist_sql::catalog::{
    PREFIX_CAT_ENUM, PREFIX_CAT_TABLE, PREFIX_CAT_VIEW, PREFIX_ROW, encode_row_key_i64_stack,
};
use kvist_sql::types::{check_int_range, decode_row_into_mask, decode_row_single};
use kvist_sql::{
    ColumnInfo, DataType, Session, SqlError, Value, list_tables, load_table, parse_one,
};
use kvist_store::{CommitEvent, KvistStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use crate::auth::{
    AuthMode, ScramServerState, write_auth_sasl, write_auth_sasl_continue, write_auth_sasl_final,
};
use crate::codec::*;

const SSL_REQUEST_CODE: u32 = 80877103;
const GSS_REQUEST_CODE: u32 = 80877104;
const CANCEL_REQUEST_CODE: u32 = 80877102;
const PROTOCOL_V3_0: u32 = 196608;
const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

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

/// Plaintext or `rustls` TLS 1.3 connection stream.
enum WireStream {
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
            WireStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            WireStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            WireStream::Plain(s) => Pin::new(s).poll_flush(cx),
            WireStream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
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

/// Reusable, cycle-free broadcast hub attached once per `KvistStore` and shared across all
/// `PgWireServer` branch listeners for that store (zero `Arc` cycles, zero O(branches) amplification!).
#[derive(Clone)]
pub struct NotifyHub {
    tx: broadcast::Sender<NotifyMsg>,
}

impl NotifyHub {
    pub fn for_store(store: &KvistStore) -> Self {
        let (tx, _) = broadcast::channel(4096);
        attach_store_notifications(store, &tx);
        Self { tx }
    }
}

fn extract_changed_tables_and_ddl(store: &KvistStore, ev: &CommitEvent) -> (Vec<String>, bool) {
    if ev.full_branch_invalidation || ev.written_keys.is_empty() {
        return (Vec::new(), false);
    }
    let mut table_ids: HashSet<u32> = HashSet::new();
    let mut table_names: HashSet<String> = HashSet::new();
    let mut ddl = false;
    for key in &ev.written_keys {
        if key.first() == Some(&PREFIX_ROW) && key.len() >= 5 {
            let tid = u32::from_be_bytes(key[1..5].try_into().unwrap());
            table_ids.insert(tid);
        } else if key.starts_with(PREFIX_CAT_TABLE) {
            ddl = true;
            let name = String::from_utf8_lossy(&key[PREFIX_CAT_TABLE.len()..]).to_string();
            if !name.is_empty() {
                table_names.insert(name);
            }
        } else if key.starts_with(PREFIX_CAT_VIEW) || key.starts_with(PREFIX_CAT_ENUM) {
            ddl = true;
        }
    }
    if !table_ids.is_empty()
        && let Ok(snap) = store.read_commit(ev.commit_id)
        && let Ok(tables) = list_tables(&snap)
    {
        for t in tables {
            if table_ids.contains(&t.id) {
                table_names.insert(t.name);
            }
        }
    }
    let mut out: Vec<String> = table_names.into_iter().collect();
    out.sort();
    (out, ddl)
}

fn attach_store_notifications(store: &KvistStore, notify_tx: &broadcast::Sender<NotifyMsg>) {
    let tx_hook = notify_tx.clone();
    // Uses `on_commit_event_with_store` so the closure never captures `KvistStore` (zero `Arc` cycle!).
    store.on_commit_event_with_store(move |store_ref, ev| {
        // Fast-path skip: if no PG wire client is listening, pay ZERO catalog/ReadSet overhead!
        if tx_hook.receiver_count() == 0 {
            return;
        }

        let (tables, ddl) = extract_changed_tables_and_ddl(store_ref, ev);
        let branch_lower = ev.branch.to_ascii_lowercase();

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
        let _ = tx_hook.send(NotifyMsg {
            channel: format!("kvist_branch_{branch_lower}"),
            payload: branch_payload,
            pid: 0,
        });

        // 2. Convex-grade ReadSet reactive invalidation (`kvist_reactive` & `kvist_reactive_<branch>`).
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
            let _ = tx_hook.send(NotifyMsg {
                channel: "kvist_reactive".into(),
                payload: reactive_payload.clone(),
                pid: 0,
            });
            let _ = tx_hook.send(NotifyMsg {
                channel: format!("kvist_reactive_{branch_lower}"),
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
    notify_tx: broadcast::Sender<NotifyMsg>,
}

impl PgWireServer {
    pub fn new(store: KvistStore) -> Self {
        let (notify_tx, _) = broadcast::channel(4096);
        attach_store_notifications(&store, &notify_tx);
        Self {
            resolver: Arc::new(SingleStoreResolver {
                store,
                default_branch: "main".into(),
            }),
            auth: AuthMode::Trust,
            tls: None,
            notify_tx,
        }
    }

    pub fn with_resolver(resolver: Arc<dyn StoreResolver>) -> Self {
        let (notify_tx, _) = broadcast::channel(4096);
        Self {
            resolver,
            auth: AuthMode::Trust,
            tls: None,
            notify_tx,
        }
    }

    /// Wire a shared per-store `NotifyHub` onto this server (avoids duplicate listeners per branch).
    pub fn with_notify_hub(mut self, hub: &NotifyHub) -> Self {
        self.notify_tx = hub.tx.clone();
        self
    }

    /// Wire durable CoW commit & reactive ReadSet invalidation notifications from `store`
    /// onto this server's `LISTEN`/`NOTIFY` hub (`kvist_branch_<branch>` and `kvist_reactive`).
    pub fn with_store_notifications(self, store: &KvistStore) -> Self {
        attach_store_notifications(store, &self.notify_tx);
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
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let (stream, peer) = accept_res?;
                    let _ = stream.set_nodelay(true);
                    let resolver = Arc::clone(&self.resolver);
                    let auth = self.auth.clone();
                    let tls = self.tls.clone();
                    let notify_tx = self.notify_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            handle_connection(stream, resolver, auth, tls, notify_tx).await
                        {
                            debug!(%peer, error = %e, "pgwire connection closed");
                        }
                    });
                }
            }
        }
        Ok(())
    }
}

/// Pre-compiled physical plan for zero-alloc OLTP prepared PK point lookups!
/// Validated against `(KvistStore::catalog_version(), session.branch())` in 1 ns on every `Execute`.
#[derive(Clone)]
struct FastPkSelectPlan {
    catalog_ver: u64,
    branch: String,
    table_id: u32,
    num_cols: usize,
    /// 0-based parameter index (`$1` => `0`) for integer PK equality, or fixed literal PK.
    pk_param_idx: Option<usize>,
    pk_literal: Option<i64>,
    expected_params: usize,
    proj_cols: Vec<(usize, DataType)>,
    col_infos: Vec<ColumnInfo>,
}

/// Pre-compiled physical plan for zero-decode OLTP PK integer `UPDATE` (`SET col = col +/- $p1 WHERE pk = $p2`).
#[derive(Clone)]
struct FastPkUpdateI64Plan {
    catalog_ver: u64,
    branch: String,
    table_id: u32,
    pk_param_idx: Option<usize>,
    pk_literal: Option<i64>,
    col_idx: usize,
    col_dt: DataType,
    rhs_param_idx: Option<usize>,
    rhs_literal: Option<i64>,
    expected_params: usize,
    is_add: bool,
    negate_rhs: bool,
}

#[derive(Clone)]
enum InsertColSource {
    ParamI64 {
        param_idx: usize,
        nullable: bool,
        dt: DataType,
    },
    LiteralI64(i64),
    NowTimestamp,
    Null,
}

/// Pre-compiled physical plan for keyless append-only `INSERT` (e.g. `pgbench_history`).
#[derive(Clone)]
struct FastKeylessInsertPlan {
    catalog_ver: u64,
    branch: String,
    table_id: u32,
    expected_params: usize,
    col_sources: Vec<InsertColSource>,
}

#[derive(Clone)]
enum FastPlan {
    PkSelect(FastPkSelectPlan),
    PkUpdateI64(FastPkUpdateI64Plan),
    KeylessInsert(FastKeylessInsertPlan),
    BeginDefault,
    Commit,
}

struct PreparedStmt {
    stmt: Arc<Statement>,
    param_oids: Vec<i32>,
    fast_plan: Option<Arc<FastPlan>>,
    /// Pre-encoded `'T'` (RowDescription) or `'n'` (NoData) for default text format (`[0]`),
    /// validated in 1 ns via `describe_cat_ver == session.store().catalog_version()` and `describe_branch == session.branch()`.
    describe_cat_ver: u64,
    describe_branch: String,
    describe_text_wire: Vec<u8>,
    describe_cols: Vec<ColumnInfo>,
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
}

fn compile_fast_pk_update(session: &Session, stmt: &Statement) -> Option<FastPkUpdateI64Plan> {
    if session.has_staged_ddl() || session.is_as_of_pinned() {
        return None;
    }
    let Statement::Update(upd) = stmt else {
        return None;
    };
    if !upd.returning.is_empty() || upd.assignments.len() != 1 {
        return None;
    }
    let schema = session.load_table_cached(&upd.table).ok()??;
    if schema.primary_key.len() != 1
        || !schema.indexes.is_empty()
        || !schema.unique_constraints.is_empty()
        || !schema.foreign_keys.is_empty()
        || !schema.check_constraints.is_empty()
    {
        return None;
    }
    let pk_idx = schema.primary_key[0];
    let pk_col = &schema.columns[pk_idx];
    if !matches!(
        pk_col.data_type,
        DataType::Int2 | DataType::Int4 | DataType::Int8
    ) {
        return None;
    }
    let Some(Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    }) = &upd.where_clause
    else {
        return None;
    };
    let qual = upd.alias.as_deref().unwrap_or(&schema.name);
    let is_pk_ref = |e: &Expr| match e {
        Expr::Identifier(c) => c.eq_ignore_ascii_case(&pk_col.name),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            parts[0].eq_ignore_ascii_case(qual) && parts[1].eq_ignore_ascii_case(&pk_col.name)
        }
        _ => false,
    };
    let val_expr = if is_pk_ref(left) {
        right.as_ref()
    } else if is_pk_ref(right) {
        left.as_ref()
    } else {
        return None;
    };
    let (pk_param_idx, pk_literal) = match val_expr {
        Expr::Param(n) if *n >= 1 && *n <= 8 => (Some(*n - 1), None),
        Expr::Literal(Value::Int64(v)) => (None, Some(*v)),
        _ => return None,
    };

    let (cname, expr) = &upd.assignments[0];
    let col_idx = schema.col_index(cname)?;
    if col_idx == pk_idx
        || !matches!(
            schema.columns[col_idx].data_type,
            DataType::Int2 | DataType::Int4 | DataType::Int8
        )
    {
        return None;
    }
    let col_name = &schema.columns[col_idx].name;
    let (rhs_param_idx, rhs_literal, is_add, negate_rhs) = match expr {
        Expr::Binary {
            left,
            op: op @ (BinaryOp::Add | BinaryOp::Sub),
            right,
        } if matches!(left.as_ref(), Expr::Identifier(c) if c.eq_ignore_ascii_case(col_name)) => {
            let neg = matches!(op, BinaryOp::Sub);
            match right.as_ref() {
                Expr::Param(n) if *n >= 1 && *n <= 8 => (Some(*n - 1), None, true, neg),
                Expr::Literal(Value::Int64(v)) => (None, Some(*v), true, neg),
                _ => return None,
            }
        }
        Expr::Param(n) if *n >= 1 && *n <= 8 => (Some(*n - 1), None, false, false),
        Expr::Literal(Value::Int64(v)) => (None, Some(*v), false, false),
        _ => return None,
    };

    let expected_params = pk_param_idx
        .map(|i| i + 1)
        .unwrap_or(0)
        .max(rhs_param_idx.map(|i| i + 1).unwrap_or(0));

    Some(FastPkUpdateI64Plan {
        catalog_ver: session.store().catalog_version(),
        branch: session.branch().to_string(),
        table_id: schema.id,
        pk_param_idx,
        pk_literal,
        col_idx,
        col_dt: schema.columns[col_idx].data_type.clone(),
        rhs_param_idx,
        rhs_literal,
        expected_params,
        is_add,
        negate_rhs,
    })
}

fn compile_fast_keyless_insert(
    session: &Session,
    stmt: &Statement,
) -> Option<FastKeylessInsertPlan> {
    if session.has_staged_ddl() || session.is_as_of_pinned() {
        return None;
    }
    let Statement::Insert(ins) = stmt else {
        return None;
    };
    if ins.on_conflict.is_some() || !ins.returning.is_empty() {
        return None;
    }
    let InsertSource::Values(rows) = &ins.source else {
        return None;
    };
    if rows.len() != 1 {
        return None;
    }
    let schema = session.load_table_cached(&ins.table).ok()??;
    if !schema.primary_key.is_empty()
        || !schema.indexes.is_empty()
        || !schema.unique_constraints.is_empty()
        || !schema.foreign_keys.is_empty()
        || !schema.check_constraints.is_empty()
        || schema
            .columns
            .iter()
            .any(|c| c.auto_increment || c.default_expr.is_some())
    {
        return None;
    }
    let target_cols: Vec<usize> = if let Some(cols) = &ins.columns {
        let mut out = Vec::with_capacity(cols.len());
        for cname in cols {
            out.push(schema.col_index(cname)?);
        }
        out
    } else {
        (0..schema.columns.len()).collect()
    };
    let exprs = &rows[0];
    if exprs.len() != target_cols.len() {
        return None;
    }
    let mut col_sources = vec![InsertColSource::Null; schema.columns.len()];
    let mut expected_params = 0usize;
    for (&cidx, expr) in target_cols.iter().zip(exprs.iter()) {
        let col = &schema.columns[cidx];
        let src = match expr {
            Expr::Param(n)
                if *n >= 1
                    && *n <= 8
                    && matches!(
                        col.data_type,
                        DataType::Int2 | DataType::Int4 | DataType::Int8
                    ) =>
            {
                expected_params = expected_params.max(*n);
                InsertColSource::ParamI64 {
                    param_idx: *n - 1,
                    nullable: col.nullable,
                    dt: col.data_type.clone(),
                }
            }
            Expr::Literal(Value::Int64(v))
                if matches!(
                    col.data_type,
                    DataType::Int2 | DataType::Int4 | DataType::Int8
                ) && check_int_range(*v, &col.data_type).is_ok() =>
            {
                InsertColSource::LiteralI64(*v)
            }
            Expr::Literal(Value::Null) if col.nullable => InsertColSource::Null,
            Expr::Function {
                name,
                args,
                distinct: false,
                over: None,
            } if name.eq_ignore_ascii_case("now")
                && args.is_empty()
                && matches!(col.data_type, DataType::Timestamp | DataType::Timestamptz) =>
            {
                InsertColSource::NowTimestamp
            }
            _ => return None,
        };
        col_sources[cidx] = src;
    }
    // Verify all unprovided columns are nullable
    for (cidx, col) in schema.columns.iter().enumerate() {
        if matches!(col_sources[cidx], InsertColSource::Null) && !col.nullable {
            return None;
        }
    }
    Some(FastKeylessInsertPlan {
        catalog_ver: session.store().catalog_version(),
        branch: session.branch().to_string(),
        table_id: schema.id,
        expected_params,
        col_sources,
    })
}

fn compile_fast_plan(session: &Session, stmt: &Statement) -> Option<Arc<FastPlan>> {
    match stmt {
        Statement::Begin { isolation: None } => Some(Arc::new(FastPlan::BeginDefault)),
        Statement::Commit => Some(Arc::new(FastPlan::Commit)),
        Statement::Query(_) => {
            compile_fast_pk_select(session, stmt).map(|p| Arc::new(FastPlan::PkSelect(p)))
        }
        Statement::Update(_) => {
            compile_fast_pk_update(session, stmt).map(|p| Arc::new(FastPlan::PkUpdateI64(p)))
        }
        Statement::Insert(_) => {
            compile_fast_keyless_insert(session, stmt).map(|p| Arc::new(FastPlan::KeylessInsert(p)))
        }
        _ => None,
    }
}

fn build_describe_cache(
    session: &Session,
    stmt: &Statement,
) -> (u64, String, Vec<u8>, Vec<ColumnInfo>) {
    let cacheable = !session.has_staged_ddl() && !session.is_as_of_pinned();
    let ver = if cacheable {
        session.store().catalog_version()
    } else {
        u64::MAX
    };
    let branch = if cacheable {
        session.branch().to_string()
    } else {
        String::new()
    };
    let cols = describe_statement_columns(session, stmt);
    let mut wire = BytesMut::with_capacity(if cols.is_empty() { 8 } else { 64 });
    if cols.is_empty() {
        write_no_data(&mut wire);
    } else {
        write_row_description(&mut wire, &cols, &[0]);
    }
    (ver, branch, wire.to_vec(), cols)
}

#[inline]
fn now_epoch_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

fn compile_fast_pk_select(session: &Session, stmt: &Statement) -> Option<FastPkSelectPlan> {
    if session.has_staged_ddl() || session.is_as_of_pinned() {
        return None;
    }
    let Statement::Query(q) = stmt else {
        return None;
    };
    if !q.with.is_empty() || !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() {
        return None;
    }
    let SetExpr::Select(sel) = &q.body else {
        return None;
    };
    if sel.distinct
        || !sel.group_by.is_empty()
        || sel.having.is_some()
        || sel.from.len() != 1
        || !sel.joins.is_empty()
    {
        return None;
    }
    let TableFactor::Table {
        schema: None,
        name: tbl_name,
        branch: None,
        as_of: None,
        alias,
    } = &sel.from[0]
    else {
        return None;
    };
    let Some(Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    }) = &sel.where_clause
    else {
        return None;
    };
    let schema = session.load_table_cached(tbl_name).ok()??;
    if schema.primary_key.len() != 1 {
        return None;
    }
    let pk_idx = schema.primary_key[0];
    let pk_col = &schema.columns[pk_idx];
    if !matches!(
        pk_col.data_type,
        DataType::Int2 | DataType::Int4 | DataType::Int8
    ) {
        return None;
    }
    let qual = alias.as_deref().unwrap_or(&schema.name);
    let is_pk_ref = |e: &Expr| match e {
        Expr::Identifier(c) => c.eq_ignore_ascii_case(&pk_col.name),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            parts[0].eq_ignore_ascii_case(qual) && parts[1].eq_ignore_ascii_case(&pk_col.name)
        }
        _ => false,
    };
    let val_expr = if is_pk_ref(left) {
        right.as_ref()
    } else if is_pk_ref(right) {
        left.as_ref()
    } else {
        return None;
    };
    let (pk_param_idx, pk_literal) = match val_expr {
        Expr::Param(n) if *n >= 1 && *n <= 8 => (Some(*n - 1), None),
        Expr::Literal(Value::Int64(v)) => (None, Some(*v)),
        _ => return None,
    };

    let mut proj_cols = Vec::with_capacity(sel.projection.len());
    let mut col_infos = Vec::with_capacity(sel.projection.len());
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => {
                for (i, c) in schema.columns.iter().enumerate() {
                    proj_cols.push((i, c.data_type.clone()));
                    col_infos.push(ColumnInfo {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                    });
                }
            }
            SelectItem::Expr {
                expr: Expr::Identifier(c),
                alias: col_alias,
            } => {
                let ci = schema.col_index(c)?;
                let dt = schema.columns[ci].data_type.clone();
                proj_cols.push((ci, dt.clone()));
                col_infos.push(ColumnInfo {
                    name: col_alias
                        .clone()
                        .unwrap_or_else(|| schema.columns[ci].name.clone()),
                    data_type: dt,
                });
            }
            SelectItem::Expr {
                expr: Expr::CompoundIdent(parts),
                alias: col_alias,
            } if parts.len() == 2 && parts[0].eq_ignore_ascii_case(qual) => {
                let ci = schema.col_index(&parts[1])?;
                let dt = schema.columns[ci].data_type.clone();
                proj_cols.push((ci, dt.clone()));
                col_infos.push(ColumnInfo {
                    name: col_alias
                        .clone()
                        .unwrap_or_else(|| schema.columns[ci].name.clone()),
                    data_type: dt,
                });
            }
            _ => return None,
        }
    }

    let expected_params = pk_param_idx.map(|i| i + 1).unwrap_or(0);
    Some(FastPkSelectPlan {
        catalog_ver: session.store().catalog_version(),
        branch: session.branch().to_string(),
        table_id: schema.id,
        num_cols: schema.columns.len(),
        pk_param_idx,
        pk_literal,
        expected_params,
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
            if !(4..=MAX_MESSAGE_LEN).contains(&msg_len) {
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

async fn read_pg_message(
    stream: &mut WireStream,
    read_buf: &mut BytesMut,
) -> std::io::Result<Option<(u8, BytesMut)>> {
    let mut pos = 0usize;
    match next_pg_frame(stream, read_buf, &mut pos).await? {
        Some((t, start, end)) => {
            let mut frame = read_buf.split_to(end);
            let _ = frame.split_to(start);
            Ok(Some((t, frame)))
        }
        None => Ok(None),
    }
}

async fn handle_connection(
    tcp: TcpStream,
    resolver: Arc<dyn StoreResolver>,
    auth: AuthMode,
    tls: Option<TlsAcceptor>,
    notify_tx: broadcast::Sender<NotifyMsg>,
) -> std::io::Result<()> {
    let Some((mut stream, database, user, route_token)) = read_startup(tcp, tls).await? else {
        return Ok(());
    };

    let mut out = BytesMut::with_capacity(4096);
    let mut read_buf = BytesMut::with_capacity(16 * 1024);

    // Optional SCRAM-SHA-256 authentication challenge-response (RFC 5802 / PostgreSQL wire standard)
    if let AuthMode::ScramSha256(users) = &auth {
        let Some(expected_pw) = users.get(&user) else {
            write_error_response(
                &mut out,
                "28P01",
                &format!("password authentication failed for user \"{user}\""),
            );
            stream.write_all(&out).await?;
            return Ok(());
        };
        write_auth_sasl(&mut out);
        stream.write_all(&out).await?;
        out.clear();

        let Some((b'p', init_body)) = read_pg_message(&mut stream, &mut read_buf).await? else {
            return Ok(());
        };
        let (scram, server_first) = match ScramServerState::handle_initial(expected_pw, &init_body)
        {
            Ok(pair) => pair,
            Err(msg) => {
                write_error_response(&mut out, "28P01", &msg);
                stream.write_all(&out).await?;
                return Ok(());
            }
        };
        write_auth_sasl_continue(&mut out, &server_first);
        stream.write_all(&out).await?;
        out.clear();

        let Some((b'p', final_body)) = read_pg_message(&mut stream, &mut read_buf).await? else {
            return Ok(());
        };
        let server_final = match scram.handle_final(&final_body) {
            Ok(sf) => sf,
            Err(_) => {
                write_error_response(
                    &mut out,
                    "28P01",
                    &format!("password authentication failed for user \"{user}\""),
                );
                stream.write_all(&out).await?;
                return Ok(());
            }
        };
        write_auth_sasl_final(&mut out, &server_final);
    }

    let (store, branch) = match resolver.resolve(&database, &user, route_token.as_deref()) {
        Ok(pair) => pair,
        Err(msg) => {
            write_error_response(&mut out, "3D000", &msg);
            stream.write_all(&out).await?;
            return Ok(());
        }
    };

    let mut session = Session::new(store, branch);

    // Send standard PostgreSQL v3 startup sequence
    write_auth_ok(&mut out);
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
    let pid = NEXT_BACKEND_PID.fetch_add(1, Ordering::Relaxed);
    write_backend_key_data(&mut out, pid, 0x4b56_5354);
    write_ready_for_query(&mut out, b'I');
    stream.write_all(&out).await?;
    out.clear();

    let mut prepared: HashMap<String, Arc<PreparedStmt>> = HashMap::new();
    let mut last_stmt_name = String::new();
    let mut last_stmt: Option<Arc<PreparedStmt>> = None;
    let mut portals: HashMap<String, Portal> = HashMap::new();
    let mut unnamed_portal: Option<Portal> = None;
    let mut listened_channels: HashSet<String> = HashSet::new();
    let mut notify_rx: Option<broadcast::Receiver<NotifyMsg>> = None;
    let mut skip_until_sync = false;
    let mut read_pos: usize = 0;

    loop {
        let (msg_type, body_start, body_end) = if listened_channels.is_empty() {
            match next_pg_frame(&mut stream, &mut read_buf, &mut read_pos).await {
                Ok(Some(msg)) => msg,
                Ok(None) => break,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    write_error_response(&mut out, "08P01", "invalid message length");
                    stream.write_all(&out).await?;
                    break;
                }
                Err(e) => return Err(e),
            }
        } else {
            let rx = notify_rx.get_or_insert_with(|| notify_tx.subscribe());
            tokio::select! {
                biased;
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
                notif = rx.recv() => {
                    match notif {
                        Ok(n) if listened_channels.contains(&n.channel) => {
                            write_notification_response(&mut out, n.pid, &n.channel, &n.payload);
                            stream.write_all(&out).await?;
                            out.clear();
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // Slow LISTEN consumer overflowed the 4096-event ring: emit a synthetic
                            // resync notification per channel (including `allBranches: true` on global
                            // `kvist_reactive` so multi-branch listeners catch up on EVERY branch!).
                            let mut channels: Vec<String> = listened_channels
                                .iter()
                                .filter(|c| {
                                    c.starts_with("kvist_branch_") || c.starts_with("kvist_reactive")
                                })
                                .cloned()
                                .collect();
                            channels.sort();
                            for ch in channels {
                                let (target_branch, all_branches) =
                                    if let Some(b) = ch.strip_prefix("kvist_branch_") {
                                        (b.to_string(), false)
                                    } else if let Some(b) = ch.strip_prefix("kvist_reactive_") {
                                        (b.to_string(), false)
                                    } else {
                                        ("*".to_string(), true)
                                    };
                                let head_cid = if all_branches {
                                    session
                                        .store()
                                        .branch_head(session.branch())
                                        .map(|c| c.0)
                                        .unwrap_or(0)
                                } else {
                                    session
                                        .store()
                                        .branch_head(&target_branch)
                                        .map(|c| c.0)
                                        .unwrap_or(0)
                                };
                                let payload = serde_json::json!({
                                    "branch": target_branch,
                                    "allBranches": all_branches,
                                    "commit": head_cid,
                                    "commitId": head_cid,
                                    "resync": true,
                                    "skipped": skipped,
                                    "invalidated": [],
                                    "tables": [],
                                    "ddl": false,
                                })
                                .to_string();
                                write_notification_response(&mut out, 0, &ch, &payload);
                            }
                            if !out.is_empty() {
                                stream.write_all(&out).await?;
                                out.clear();
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
            }
        };

        if skip_until_sync && msg_type != b'S' && msg_type != b'X' && msg_type != b'Q' {
            continue;
        }

        match msg_type {
            // Terminate
            b'X' => break,

            // Simple Query
            b'Q' => {
                skip_until_sync = false;
                let (sql_ref, _) = read_cstr_ref(&read_buf[body_start..body_end], 0);
                let trimmed = sql_ref.trim_start();
                if trimmed.is_empty() {
                    write_empty_query(&mut out);
                } else {
                    let is_copy_prefix = trimmed.len() >= 4
                        && trimmed[..4].eq_ignore_ascii_case("COPY")
                        && trimmed
                            .as_bytes()
                            .get(4)
                            .is_none_or(|b| b.is_ascii_whitespace());
                    if is_copy_prefix
                        && let Ok(Statement::CopyFromStdin {
                            table,
                            columns,
                            delimiter,
                        }) = parse_one(sql_ref)
                    {
                        // Native PostgreSQL Wire Protocol v3 `COPY ... FROM STDIN` streaming ingest!
                        match session.load_table_cached(&table) {
                            Ok(Some(schema)) => {
                                let ncols = columns
                                    .as_ref()
                                    .map(|c| c.len())
                                    .unwrap_or(schema.columns.len());
                                write_copy_in_response(&mut out, ncols);
                                stream.write_all(&out).await?;
                                out.clear();

                                let mut copy_buf = Vec::with_capacity(64 * 1024);
                                let mut failed_msg: Option<String> = None;
                                loop {
                                    let Some((ctype, cs, ce)) =
                                        next_pg_frame(&mut stream, &mut read_buf, &mut read_pos)
                                            .await?
                                    else {
                                        break;
                                    };
                                    match ctype {
                                        b'd' => copy_buf.extend_from_slice(&read_buf[cs..ce]),
                                        b'c' => break,
                                        b'f' => {
                                            failed_msg = Some(read_cstr(&read_buf[cs..ce], 0).0);
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                if let Some(msg) = failed_msg {
                                    write_error_response(&mut out, "57014", &msg);
                                } else {
                                    let text = String::from_utf8_lossy(&copy_buf);
                                    match run_sync(|| {
                                        session.exec_copy_from_text(
                                            &table,
                                            columns.as_deref(),
                                            delimiter,
                                            &text,
                                        )
                                    }) {
                                        Ok(n) => {
                                            write_command_complete(&mut out, &format!("COPY {n}"))
                                        }
                                        Err(e) => write_error_response(
                                            &mut out,
                                            e.sqlstate(),
                                            &e.to_string(),
                                        ),
                                    }
                                }
                            }
                            Ok(None) => write_error_response(
                                &mut out,
                                "42P01",
                                &format!("relation \"{table}\" does not exist"),
                            ),
                            Err(e) => write_error_response(&mut out, e.sqlstate(), &e.to_string()),
                        }
                    } else {
                        // Parse ONCE (instead of 3x!) and avoid `block_in_place` on non-blocking statements!
                        match kvist_sql::parse_sql(sql_ref) {
                            Ok(stmts) if stmts.is_empty() => write_empty_query(&mut out),
                            Ok(stmts) => {
                                for st in stmts {
                                    match st {
                                        Statement::Empty => write_empty_query(&mut out),
                                        Statement::Listen { channel } => {
                                            if session.tx_status_byte() == b'E' {
                                                write_error_response(
                                                    &mut out,
                                                    "25P02",
                                                    "current transaction is aborted, commands ignored until end of transaction block",
                                                );
                                                break;
                                            }
                                            listened_channels.insert(channel.to_ascii_lowercase());
                                            let _ = notify_rx
                                                .get_or_insert_with(|| notify_tx.subscribe());
                                            write_command_complete(&mut out, "LISTEN");
                                        }
                                        Statement::Unlisten { channel } => {
                                            if session.tx_status_byte() == b'E' {
                                                write_error_response(
                                                    &mut out,
                                                    "25P02",
                                                    "current transaction is aborted, commands ignored until end of transaction block",
                                                );
                                                break;
                                            }
                                            match channel {
                                                Some(ch) => {
                                                    listened_channels
                                                        .remove(&ch.to_ascii_lowercase());
                                                }
                                                None => listened_channels.clear(),
                                            }
                                            if listened_channels.is_empty() {
                                                notify_rx = None;
                                            }
                                            write_command_complete(&mut out, "UNLISTEN");
                                        }
                                        Statement::Notify { channel, payload } => {
                                            if session.tx_status_byte() == b'E' {
                                                write_error_response(
                                                    &mut out,
                                                    "25P02",
                                                    "current transaction is aborted, commands ignored until end of transaction block",
                                                );
                                                break;
                                            }
                                            let _ = notify_tx.send(NotifyMsg {
                                                channel: channel.to_ascii_lowercase(),
                                                payload: payload.unwrap_or_default(),
                                                pid,
                                            });
                                            write_command_complete(&mut out, "NOTIFY");
                                        }
                                        Statement::Commit => match session.commit_stage_async() {
                                            Ok((tag, Some(fut))) => match fut.await {
                                                Ok(cid) => {
                                                    session.record_last_commit_id(cid);
                                                    write_command_complete(&mut out, tag);
                                                }
                                                Err(e) => {
                                                    let se = SqlError::from(e);
                                                    write_error_response(
                                                        &mut out,
                                                        se.sqlstate(),
                                                        &se.to_string(),
                                                    );
                                                    break;
                                                }
                                            },
                                            Ok((tag, None)) => {
                                                write_command_complete(&mut out, tag);
                                            }
                                            Err(e) => {
                                                write_error_response(
                                                    &mut out,
                                                    e.sqlstate(),
                                                    &e.to_string(),
                                                );
                                                break;
                                            }
                                        },
                                        other => {
                                            // Async zero-`block_in_place` fast path for Simple Query PK integer UPDATE!
                                            if matches!(other, Statement::Update(_))
                                                && session.is_fast_read_committed_or_idle()
                                                && !session.has_staged_ddl()
                                                && let Some(plan) =
                                                    compile_fast_pk_update(&session, &other)
                                                && let (Some(pk_i64), Some(raw_rhs)) =
                                                    (plan.pk_literal, plan.rhs_literal)
                                            {
                                                let rk =
                                                    encode_row_key_i64_stack(plan.table_id, pk_i64);
                                                let in_tx = session.tx_status_byte() == b'T';
                                                let acquired_lock = if in_tx
                                                    && session.tx_holds_row_lock(&rk)
                                                {
                                                    Ok(None)
                                                } else if let Some(g) = session
                                                    .store()
                                                    .try_lock_row(session.branch(), &rk)
                                                {
                                                    Ok(Some(g))
                                                } else {
                                                    match tokio::time::timeout(
                                                        Duration::from_secs(2),
                                                        session
                                                            .store()
                                                            .lock_row_async(session.branch(), &rk),
                                                    )
                                                    .await
                                                    {
                                                        Ok(Ok(g)) => Ok(Some(g)),
                                                        Ok(Err(e)) => Err(SqlError::from(e)),
                                                        Err(_) => Err(SqlError::from(
                                                            kvist_store::StoreError::Deadlock,
                                                        )),
                                                    }
                                                };
                                                match acquired_lock {
                                                    Ok(guard_opt) => {
                                                        let upd_res = if in_tx {
                                                            session.fast_pk_update_i64_with_lock(
                                                                plan.table_id,
                                                                pk_i64,
                                                                plan.col_idx,
                                                                raw_rhs,
                                                                plan.is_add,
                                                                plan.negate_rhs,
                                                                &plan.col_dt,
                                                                guard_opt,
                                                            )
                                                        } else {
                                                            run_sync(|| {
                                                                session
                                                                    .fast_pk_update_i64_with_lock(
                                                                        plan.table_id,
                                                                        pk_i64,
                                                                        plan.col_idx,
                                                                        raw_rhs,
                                                                        plan.is_add,
                                                                        plan.negate_rhs,
                                                                        &plan.col_dt,
                                                                        guard_opt,
                                                                    )
                                                            })
                                                        };
                                                        match upd_res {
                                                            Ok(Some(n)) => {
                                                                write_command_complete(
                                                                    &mut out,
                                                                    &format!("UPDATE {n}"),
                                                                );
                                                                continue;
                                                            }
                                                            Err(e) => {
                                                                session.mark_tx_aborted();
                                                                write_error_response(
                                                                    &mut out,
                                                                    e.sqlstate(),
                                                                    &e.to_string(),
                                                                );
                                                                break;
                                                            }
                                                            Ok(None) => {}
                                                        }
                                                    }
                                                    Err(e) => {
                                                        session.mark_tx_aborted();
                                                        write_error_response(
                                                            &mut out,
                                                            e.sqlstate(),
                                                            &e.to_string(),
                                                        );
                                                        break;
                                                    }
                                                }
                                            }

                                            let needs_blocking =
                                                matches!(
                                                    other,
                                                    Statement::Commit
                                                        | Statement::CommitMerge
                                                        | Statement::CreateTable(_)
                                                        | Statement::DropTable { .. }
                                                        | Statement::DropTables { .. }
                                                        | Statement::AlterTable { .. }
                                                        | Statement::CreateIndex(_)
                                                        | Statement::DropIndex { .. }
                                                        | Statement::Truncate { .. }
                                                        | Statement::MergeBranch { .. }
                                                        | Statement::Update(_)
                                                        | Statement::Delete(_)
                                                ) || (matches!(other, Statement::Insert(_))
                                                    && session.tx_status_byte() == b'I');
                                            let res = if needs_blocking {
                                                run_sync(|| session.execute_stmt(&other, &[]))
                                            } else {
                                                session.execute_stmt(&other, &[])
                                            };
                                            match res {
                                                Ok(qr) => {
                                                    if qr.command_tag.is_empty()
                                                        && qr.columns.is_empty()
                                                    {
                                                        write_empty_query(&mut out);
                                                        continue;
                                                    }
                                                    if !qr.columns.is_empty() {
                                                        write_row_description(
                                                            &mut out,
                                                            &qr.columns,
                                                            &[0],
                                                        );
                                                        for row in &qr.rows {
                                                            write_data_row(
                                                                &mut out,
                                                                row,
                                                                &qr.columns,
                                                                &[0],
                                                            );
                                                        }
                                                    }
                                                    if !qr.command_tag.is_empty() {
                                                        write_command_complete(
                                                            &mut out,
                                                            &qr.command_tag,
                                                        );
                                                    }
                                                }
                                                Err(e) => {
                                                    write_error_response(
                                                        &mut out,
                                                        e.sqlstate(),
                                                        &e.to_string(),
                                                    );
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                write_error_response(&mut out, e.sqlstate(), &e.to_string());
                            }
                        }
                    }
                }
                write_ready_for_query(&mut out, session.tx_status_byte());
                stream.write_all(&out).await?;
                out.clear();
            }

            // Extended Query: Parse ('P')
            b'P' => {
                let body = &read_buf[body_start..body_end];
                let (stmt_name, pos) = read_cstr(body, 0);
                let (sql, pos) = read_cstr(body, pos);
                let n_oids = if pos + 2 <= body.len() {
                    i16::from_be_bytes([body[pos], body[pos + 1]]) as usize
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
                        let fast_plan = compile_fast_plan(&session, &stmt);
                        let (describe_cat_ver, describe_branch, describe_text_wire, describe_cols) =
                            build_describe_cache(&session, &stmt);
                        let ps = Arc::new(PreparedStmt {
                            stmt: Arc::new(stmt),
                            param_oids: oids,
                            fast_plan,
                            describe_cat_ver,
                            describe_branch,
                            describe_text_wire,
                            describe_cols,
                        });
                        prepared.insert(stmt_name.clone(), Arc::clone(&ps));
                        last_stmt_name = stmt_name;
                        last_stmt = Some(ps);
                        write_parse_complete(&mut out);
                    }
                    Err(e) => {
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

                    let n_params = read_i16(body, &mut pos)?.max(0) as usize;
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
                        return Ok(old);
                    }

                    Ok(Portal {
                        ps: Arc::clone(ps),
                        params,
                        param_count: n_params,
                        result_formats: rfmts,
                        fast_i64_params,
                        fast_i64_valid,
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
                let cur_cat_ver = session.store().catalog_version();
                let cur_branch = session.branch();
                let can_use_desc_cache = !session.has_staged_ddl() && !session.is_as_of_pinned();
                if kind == b'S' {
                    if let Some(ps) = prepared.get(name) {
                        write_parameter_description(&mut out, &ps.param_oids);
                        if can_use_desc_cache
                            && ps.describe_cat_ver == cur_cat_ver
                            && ps.describe_branch == cur_branch
                        {
                            out.extend_from_slice(&ps.describe_text_wire);
                        } else {
                            let cols = describe_statement_columns(&session, &ps.stmt);
                            if cols.is_empty() {
                                write_no_data(&mut out);
                            } else {
                                write_row_description(&mut out, &cols, &[0]);
                            }
                        }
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
                        let ps = &portal.ps;
                        let all_text = portal.result_formats.is_empty()
                            || portal.result_formats.iter().all(|&f| f == 0);
                        let cache_valid = can_use_desc_cache
                            && ps.describe_cat_ver == cur_cat_ver
                            && ps.describe_branch == cur_branch;
                        if cache_valid && all_text {
                            out.extend_from_slice(&ps.describe_text_wire);
                        } else if cache_valid {
                            if ps.describe_cols.is_empty() {
                                write_no_data(&mut out);
                            } else {
                                write_row_description(
                                    &mut out,
                                    &ps.describe_cols,
                                    &portal.result_formats,
                                );
                            }
                        } else {
                            let cols = describe_statement_columns(&session, &ps.stmt);
                            if cols.is_empty() {
                                write_no_data(&mut out);
                            } else {
                                write_row_description(&mut out, &cols, &portal.result_formats);
                            }
                        }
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
                let (portal_name, _) = read_cstr_ref(body, 0);
                let portal_opt = if portal_name.is_empty() {
                    unnamed_portal.as_ref()
                } else {
                    portals.get(portal_name)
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

                let ps = &portal.ps;
                let active_plan: Option<&FastPlan> = ps.fast_plan.as_deref();
                let active_stmt: &Statement = ps.stmt.as_ref();

                // ZERO-ALLOCATION, ZERO-`block_in_place` PRE-COMPILED OLTP FAST PATHS!
                let cur_cat_ver = session.store().catalog_version();
                let can_use_dml_fast =
                    session.is_fast_read_committed_or_idle() && !session.has_staged_ddl();
                if let Some(plan) = active_plan {
                    match plan {
                        FastPlan::BeginDefault => {
                            match session.execute_stmt(active_stmt, &[]) {
                                Ok(qr) => write_command_complete(&mut out, &qr.command_tag),
                                Err(e) => {
                                    write_error_response(&mut out, e.sqlstate(), &e.to_string());
                                    skip_until_sync = true;
                                }
                            }
                            continue;
                        }
                        FastPlan::Commit => {
                            match session.commit_stage_async() {
                                Ok((tag, Some(fut))) => match fut.await {
                                    Ok(cid) => {
                                        session.record_last_commit_id(cid);
                                        write_command_complete(&mut out, tag);
                                    }
                                    Err(e) => {
                                        let se = SqlError::from(e);
                                        write_error_response(
                                            &mut out,
                                            se.sqlstate(),
                                            &se.to_string(),
                                        );
                                        skip_until_sync = true;
                                    }
                                },
                                Ok((tag, None)) => write_command_complete(&mut out, tag),
                                Err(e) => {
                                    write_error_response(&mut out, e.sqlstate(), &e.to_string());
                                    skip_until_sync = true;
                                }
                            }
                            continue;
                        }
                        FastPlan::PkSelect(plan)
                            if can_use_dml_fast
                                && cur_cat_ver == plan.catalog_ver
                                && plan.branch == session.branch()
                                && portal.param_count >= plan.expected_params =>
                        {
                            let pk_i64_opt = if let Some(pidx) = plan.pk_param_idx {
                                if portal.fast_i64_valid {
                                    portal.fast_i64_params[pidx]
                                } else {
                                    match portal.params.get(pidx) {
                                        Some(Value::Int64(n)) => Some(*n),
                                        _ => None,
                                    }
                                }
                            } else {
                                plan.pk_literal
                            };
                            if let Some(pk_i64) = pk_i64_opt {
                                let rk = encode_row_key_i64_stack(plan.table_id, pk_i64);
                                if plan.proj_cols.len() == 1 {
                                    let (cidx, ref cdt) = plan.proj_cols[0];
                                    let fmt = *portal.result_formats.first().unwrap_or(&0);
                                    match session
                                        .get_row_with(&rk, |raw| decode_row_single(raw, cidx))
                                    {
                                        Ok(Some(Ok(val))) => {
                                            write_single_col_data_row(&mut out, &val, cdt, fmt);
                                            write_command_complete(&mut out, "SELECT 1");
                                            continue;
                                        }
                                        Ok(None) => {
                                            write_command_complete(&mut out, "SELECT 0");
                                            continue;
                                        }
                                        Ok(Some(Err(e))) | Err(e) => {
                                            session.mark_tx_aborted();
                                            write_error_response(
                                                &mut out,
                                                e.sqlstate(),
                                                &e.to_string(),
                                            );
                                            skip_until_sync = true;
                                            continue;
                                        }
                                    }
                                } else if plan.num_cols <= 64 {
                                    let res = session.get_row_with(&rk, |raw| {
                                        let mut mask = [false; 64];
                                        let mut max_col = 0usize;
                                        for (ci, _) in &plan.proj_cols {
                                            if *ci < 64 {
                                                mask[*ci] = true;
                                                max_col = max_col.max(*ci + 1);
                                            }
                                        }
                                        let mut buf = vec![Value::Null; plan.num_cols];
                                        decode_row_into_mask(
                                            raw,
                                            &mask[..plan.num_cols],
                                            max_col,
                                            &mut buf,
                                        )?;
                                        let mut row = Vec::with_capacity(plan.proj_cols.len());
                                        for (ci, _) in &plan.proj_cols {
                                            row.push(buf.get(*ci).cloned().unwrap_or(Value::Null));
                                        }
                                        Ok::<Vec<Value>, SqlError>(row)
                                    });
                                    match res {
                                        Ok(Some(Ok(row))) => {
                                            write_data_row(
                                                &mut out,
                                                &row,
                                                &plan.col_infos,
                                                &portal.result_formats,
                                            );
                                            write_command_complete(&mut out, "SELECT 1");
                                            continue;
                                        }
                                        Ok(None) => {
                                            write_command_complete(&mut out, "SELECT 0");
                                            continue;
                                        }
                                        Ok(Some(Err(e))) | Err(e) => {
                                            session.mark_tx_aborted();
                                            write_error_response(
                                                &mut out,
                                                e.sqlstate(),
                                                &e.to_string(),
                                            );
                                            skip_until_sync = true;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        FastPlan::PkUpdateI64(plan)
                            if can_use_dml_fast
                                && cur_cat_ver == plan.catalog_ver
                                && plan.branch == session.branch()
                                && portal.param_count >= plan.expected_params =>
                        {
                            let pk_opt = if let Some(pidx) = plan.pk_param_idx {
                                if portal.fast_i64_valid {
                                    portal.fast_i64_params[pidx]
                                } else {
                                    match portal.params.get(pidx) {
                                        Some(Value::Int64(n)) => Some(*n),
                                        _ => None,
                                    }
                                }
                            } else {
                                plan.pk_literal
                            };
                            let rhs_opt = if let Some(pidx) = plan.rhs_param_idx {
                                if portal.fast_i64_valid {
                                    portal.fast_i64_params[pidx]
                                } else {
                                    match portal.params.get(pidx) {
                                        Some(Value::Int64(n)) => Some(*n),
                                        _ => None,
                                    }
                                }
                            } else {
                                plan.rhs_literal
                            };
                            if let (Some(pk_i64), Some(raw_rhs)) = (pk_opt, rhs_opt) {
                                let in_tx = session.tx_status_byte() == b'T';
                                let rk = encode_row_key_i64_stack(plan.table_id, pk_i64);
                                // Zero-`block_in_place` async lock acquisition!
                                let acquired_lock = if in_tx && session.tx_holds_row_lock(&rk) {
                                    Ok(None)
                                } else if let Some(g) =
                                    session.store().try_lock_row(session.branch(), &rk)
                                {
                                    Ok(Some(g))
                                } else {
                                    match tokio::time::timeout(
                                        Duration::from_secs(2),
                                        session.store().lock_row_async(session.branch(), &rk),
                                    )
                                    .await
                                    {
                                        Ok(Ok(g)) => Ok(Some(g)),
                                        Ok(Err(e)) => Err(SqlError::from(e)),
                                        Err(_) => {
                                            Err(SqlError::from(kvist_store::StoreError::Deadlock))
                                        }
                                    }
                                };
                                let final_res = match acquired_lock {
                                    Ok(guard_opt) => {
                                        if in_tx {
                                            session.fast_pk_update_i64_with_lock(
                                                plan.table_id,
                                                pk_i64,
                                                plan.col_idx,
                                                raw_rhs,
                                                plan.is_add,
                                                plan.negate_rhs,
                                                &plan.col_dt,
                                                guard_opt,
                                            )
                                        } else {
                                            run_sync(|| {
                                                session.fast_pk_update_i64_with_lock(
                                                    plan.table_id,
                                                    pk_i64,
                                                    plan.col_idx,
                                                    raw_rhs,
                                                    plan.is_add,
                                                    plan.negate_rhs,
                                                    &plan.col_dt,
                                                    guard_opt,
                                                )
                                            })
                                        }
                                    }
                                    Err(e) => Err(e),
                                };
                                match final_res {
                                    Ok(Some(1)) => {
                                        write_command_complete(&mut out, "UPDATE 1");
                                        continue;
                                    }
                                    Ok(Some(0)) => {
                                        write_command_complete(&mut out, "UPDATE 0");
                                        continue;
                                    }
                                    Ok(Some(n)) => {
                                        write_command_complete(&mut out, &format!("UPDATE {n}"));
                                        continue;
                                    }
                                    Err(e) => {
                                        session.mark_tx_aborted();
                                        write_error_response(
                                            &mut out,
                                            e.sqlstate(),
                                            &e.to_string(),
                                        );
                                        skip_until_sync = true;
                                        continue;
                                    }
                                    Ok(None) => {} // Fall through to general executor
                                }
                            }
                        }
                        FastPlan::KeylessInsert(plan)
                            if can_use_dml_fast
                                && cur_cat_ver == plan.catalog_ver
                                && plan.branch == session.branch()
                                && portal.param_count >= plan.expected_params =>
                        {
                            let mut enc = Vec::with_capacity(2 + plan.col_sources.len() * 9);
                            enc.extend_from_slice(&(plan.col_sources.len() as u16).to_le_bytes());
                            let mut ok = true;
                            let mut range_err: Option<SqlError> = None;
                            let mut now_us_cached: Option<i64> = None;
                            for src in &plan.col_sources {
                                match src {
                                    InsertColSource::ParamI64 {
                                        param_idx,
                                        nullable,
                                        dt,
                                    } => {
                                        let v_opt = if portal.fast_i64_valid {
                                            Some(portal.fast_i64_params[*param_idx])
                                        } else {
                                            match portal.params.get(*param_idx) {
                                                Some(Value::Int64(n)) => Some(Some(*n)),
                                                Some(Value::Null) => Some(None),
                                                _ => None,
                                            }
                                        };
                                        match v_opt {
                                            Some(Some(n)) => {
                                                if let Err(e) = check_int_range(n, dt) {
                                                    range_err = Some(e);
                                                    break;
                                                }
                                                enc.push(2);
                                                enc.extend_from_slice(&n.to_le_bytes());
                                            }
                                            Some(None) if *nullable => enc.push(0),
                                            _ => {
                                                ok = false;
                                                break;
                                            }
                                        }
                                    }
                                    InsertColSource::LiteralI64(n) => {
                                        enc.push(2);
                                        enc.extend_from_slice(&n.to_le_bytes());
                                    }
                                    InsertColSource::NowTimestamp => {
                                        let us = *now_us_cached.get_or_insert_with(now_epoch_us);
                                        enc.push(7);
                                        enc.extend_from_slice(&us.to_le_bytes());
                                    }
                                    InsertColSource::Null => enc.push(0),
                                }
                            }
                            if let Some(e) = range_err {
                                session.mark_tx_aborted();
                                write_error_response(&mut out, e.sqlstate(), &e.to_string());
                                skip_until_sync = true;
                                continue;
                            }
                            if ok {
                                let res = if session.tx_status_byte() == b'T' {
                                    session.fast_keyless_insert_row(plan.table_id, enc)
                                } else {
                                    run_sync(|| session.fast_keyless_insert_row(plan.table_id, enc))
                                };
                                match res {
                                    Ok(1) => {
                                        write_command_complete(&mut out, "INSERT 0 1");
                                        continue;
                                    }
                                    Ok(n) => {
                                        write_command_complete(&mut out, &format!("INSERT 0 {n}"));
                                        continue;
                                    }
                                    Err(e) => {
                                        session.mark_tx_aborted();
                                        write_error_response(
                                            &mut out,
                                            e.sqlstate(),
                                            &e.to_string(),
                                        );
                                        skip_until_sync = true;
                                        continue;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }

                let stmt = Arc::clone(&ps.stmt);
                let params: Vec<Value> = if portal.fast_i64_valid {
                    (0..portal.param_count)
                        .map(|i| match portal.fast_i64_params.get(i).copied().flatten() {
                            Some(n) => Value::Int64(n),
                            None => Value::Null,
                        })
                        .collect()
                } else {
                    portal.params.clone()
                };
                let rfmts = portal.result_formats.clone();

                // Intercept Extended Query LISTEN / UNLISTEN / NOTIFY
                match stmt.as_ref() {
                    Statement::Listen { channel } => {
                        if session.tx_status_byte() == b'E' {
                            write_error_response(
                                &mut out,
                                "25P02",
                                "current transaction is aborted, commands ignored until end of transaction block",
                            );
                            skip_until_sync = true;
                            continue;
                        }
                        listened_channels.insert(channel.to_ascii_lowercase());
                        let _ = notify_rx.get_or_insert_with(|| notify_tx.subscribe());
                        write_command_complete(&mut out, "LISTEN");
                        continue;
                    }
                    Statement::Unlisten { channel } => {
                        if session.tx_status_byte() == b'E' {
                            write_error_response(
                                &mut out,
                                "25P02",
                                "current transaction is aborted, commands ignored until end of transaction block",
                            );
                            skip_until_sync = true;
                            continue;
                        }
                        match channel {
                            Some(ch) => {
                                listened_channels.remove(&ch.to_ascii_lowercase());
                            }
                            None => listened_channels.clear(),
                        }
                        if listened_channels.is_empty() {
                            notify_rx = None;
                        }
                        write_command_complete(&mut out, "UNLISTEN");
                        continue;
                    }
                    Statement::Notify { channel, payload } => {
                        if session.tx_status_byte() == b'E' {
                            write_error_response(
                                &mut out,
                                "25P02",
                                "current transaction is aborted, commands ignored until end of transaction block",
                            );
                            skip_until_sync = true;
                            continue;
                        }
                        let _ = notify_tx.send(NotifyMsg {
                            channel: channel.to_ascii_lowercase(),
                            payload: payload.clone().unwrap_or_default(),
                            pid,
                        });
                        write_command_complete(&mut out, "NOTIFY");
                        continue;
                    }
                    _ => {}
                }

                let res = if matches!(stmt.as_ref(), Statement::Query(_)) {
                    session.execute_stmt(&stmt, &params)
                } else {
                    run_sync(|| session.execute_stmt(&stmt, &params))
                };
                match res {
                    Ok(qr) => {
                        if qr.command_tag.is_empty() && qr.columns.is_empty() {
                            write_empty_query(&mut out);
                        } else {
                            let desc_cols = if rfmts.contains(&1) {
                                let d = describe_statement_columns(&session, &stmt);
                                if d.len() == qr.columns.len() {
                                    Some(d)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let encode_cols = desc_cols.as_deref().unwrap_or(&qr.columns);
                            for row in &qr.rows {
                                write_data_row(&mut out, row, encode_cols, &rfmts);
                            }
                            write_command_complete(&mut out, &qr.command_tag);
                        }
                    }
                    Err(e) => {
                        write_error_response(&mut out, e.sqlstate(), &e.to_string());
                        skip_until_sync = true;
                    }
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
                stream.write_all(&out).await?;
                out.clear();
            }

            // Sync ('S')
            b'S' => {
                skip_until_sync = false;
                write_ready_for_query(&mut out, session.tx_status_byte());
                stream.write_all(&out).await?;
                out.clear();
            }

            other => {
                warn!(msg_type = %(other as char), "unsupported pgwire message");
                write_error_response(
                    &mut out,
                    "0A000",
                    &format!("unsupported frontend message '{}'", other as char),
                );
                write_ready_for_query(&mut out, session.tx_status_byte());
                stream.write_all(&out).await?;
                out.clear();
            }
        }
    }

    Ok(())
}

async fn read_startup(
    tcp: TcpStream,
    tls: Option<TlsAcceptor>,
) -> std::io::Result<Option<(WireStream, String, String, Option<String>)>> {
    let mut stream = WireStream::Plain(tcp);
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
                        WireStream::Tls(_) => return Ok(None),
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
            CANCEL_REQUEST_CODE => return Ok(None),
            PROTOCOL_V3_0 => {
                let mut pos = 4;
                let mut user = "postgres".to_string();
                let mut database = "postgres".to_string();
                let mut route: Option<String> = None;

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
                                if let Some(br) = tok
                                    .strip_prefix("endpoint=")
                                    .or_else(|| tok.strip_prefix("kvist.branch="))
                                    && !br.is_empty()
                                {
                                    route = Some(br.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                return Ok(Some((stream, database, user, route)));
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

/// Infer output columns for `Describe` on prepared statements before execution!
fn describe_statement_columns(session: &Session, stmt: &Statement) -> Vec<ColumnInfo> {
    let Ok(snap) = session.store().read_branch(session.branch()) else {
        return Vec::new();
    };
    match stmt {
        Statement::Query(q) => {
            if let SetExpr::Select(sel) = &q.body {
                let mut tbl_cols: Vec<(String, DataType)> = Vec::new();
                for tf in &sel.from {
                    if let kvist_sql::ast::TableFactor::Table { schema, name, .. } = tf {
                        if let Ok(Some(vt)) = kvist_sql::pg_catalog::resolve_virtual_table(
                            &snap,
                            schema.as_deref(),
                            name,
                            session.branch(),
                        ) {
                            for c in vt.columns {
                                tbl_cols.push((c.name, c.data_type));
                            }
                        } else if let Ok(Some(t)) = load_table(&snap, name) {
                            for c in t.columns {
                                tbl_cols.push((c.name, c.data_type));
                            }
                        }
                    }
                }
                for j in &sel.joins {
                    if let kvist_sql::ast::TableFactor::Table { name, .. } = &j.right
                        && let Ok(Some(t)) = load_table(&snap, name)
                    {
                        for c in t.columns {
                            tbl_cols.push((c.name, c.data_type));
                        }
                    }
                }
                return resolve_projection_schema(&sel.projection, &tbl_cols);
            }
            Vec::new()
        }
        Statement::Insert(ins) if !ins.returning.is_empty() => {
            if let Ok(Some(t)) = load_table(&snap, &ins.table) {
                let cols: Vec<(String, DataType)> = t
                    .columns
                    .into_iter()
                    .map(|c| (c.name, c.data_type))
                    .collect();
                resolve_projection_schema(&ins.returning, &cols)
            } else {
                Vec::new()
            }
        }
        Statement::Update(upd) if !upd.returning.is_empty() => {
            if let Ok(Some(t)) = load_table(&snap, &upd.table) {
                let cols: Vec<(String, DataType)> = t
                    .columns
                    .into_iter()
                    .map(|c| (c.name, c.data_type))
                    .collect();
                resolve_projection_schema(&upd.returning, &cols)
            } else {
                Vec::new()
            }
        }
        Statement::Delete(del) if !del.returning.is_empty() => {
            if let Ok(Some(t)) = load_table(&snap, &del.table) {
                let cols: Vec<(String, DataType)> = t
                    .columns
                    .into_iter()
                    .map(|c| (c.name, c.data_type))
                    .collect();
                resolve_projection_schema(&del.returning, &cols)
            } else {
                Vec::new()
            }
        }
        Statement::Show { name } => vec![ColumnInfo {
            name: name.clone(),
            data_type: DataType::Text,
        }],
        Statement::ShowBranches => vec![
            ColumnInfo {
                name: "name".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "head_commit".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "active".into(),
                data_type: DataType::Bool,
            },
            ColumnInfo {
                name: "created_at_ms".into(),
                data_type: DataType::Int8,
            },
        ],
        Statement::ShowSnapshots => vec![
            ColumnInfo {
                name: "name".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "commit_id".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "created_at_ms".into(),
                data_type: DataType::Int8,
            },
        ],
        Statement::ShowCommits { .. } => vec![
            ColumnInfo {
                name: "commit_id".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "parent_id".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "timestamp_ms".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "message".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "is_ddl".into(),
                data_type: DataType::Bool,
            },
        ],
        Statement::DiffBranch { .. } => vec![
            ColumnInfo {
                name: "kind".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "table_name".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "change".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "old_value".into(),
                data_type: DataType::Text,
            },
            ColumnInfo {
                name: "new_value".into(),
                data_type: DataType::Text,
            },
        ],
        Statement::MergeBranch { .. } => vec![
            ColumnInfo {
                name: "new_commit".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "applied_changes".into(),
                data_type: DataType::Int8,
            },
            ColumnInfo {
                name: "conflicts".into(),
                data_type: DataType::Int8,
            },
        ],
        Statement::Explain { .. } => vec![ColumnInfo {
            name: "QUERY PLAN".into(),
            data_type: DataType::Text,
        }],
        _ => Vec::new(),
    }
}

fn infer_describe_type(expr: &Expr, tbl_cols: &[(String, DataType)]) -> DataType {
    match expr {
        Expr::Literal(v) => v.data_type(),
        Expr::Cast { data_type, .. } => data_type.clone(),
        Expr::Identifier(c) => tbl_cols
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(c))
            .map(|(_, d)| d.clone())
            .unwrap_or(DataType::Text),
        Expr::CompoundIdent(p) => p
            .last()
            .and_then(|c| {
                tbl_cols
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(c))
                    .map(|(_, d)| d.clone())
            })
            .unwrap_or(DataType::Text),
        Expr::Binary { op, .. } => match op {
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
            | kvist_sql::ast::BinaryOp::JsonContains => DataType::Bool,
            kvist_sql::ast::BinaryOp::VecL2 | kvist_sql::ast::BinaryOp::VecCosine => {
                DataType::Float8
            }
            kvist_sql::ast::BinaryOp::Add
            | kvist_sql::ast::BinaryOp::Sub
            | kvist_sql::ast::BinaryOp::Mul
            | kvist_sql::ast::BinaryOp::Div
            | kvist_sql::ast::BinaryOp::Mod => DataType::Int8,
            _ => DataType::Text,
        },
        Expr::IsNull { .. } | Expr::Between { .. } | Expr::InList { .. } | Expr::Exists { .. } => {
            DataType::Bool
        }
        Expr::Case {
            when_then,
            else_expr,
            ..
        } => when_then
            .iter()
            .map(|(_, t)| t)
            .chain(else_expr.as_deref())
            .find(|e| !matches!(e, Expr::Literal(Value::Null)))
            .map(|e| infer_describe_type(e, tbl_cols))
            .unwrap_or(DataType::Text),
        Expr::Function { name, args, .. } => match name.to_ascii_lowercase().as_str() {
            "count"
            | "row_number"
            | "rank"
            | "dense_rank"
            | "pg_database_size"
            | "pg_total_relation_size"
            | "pg_relation_size"
            | "pg_table_size"
            | "pg_backend_pid"
            | "length"
            | "kvist_current_commit"
            | "kvist_last_commit"
            | "kvist_unregister_read_sets_by_prefix"
            | "kvist_fork_branch_at_commit" => DataType::Int8,
            "sum" => match args.first().map(|a| infer_describe_type(a, tbl_cols)) {
                Some(DataType::Float4 | DataType::Float8 | DataType::Numeric) => DataType::Float8,
                _ => DataType::Int8,
            },
            "min" | "max" => args
                .first()
                .map(|a| infer_describe_type(a, tbl_cols))
                .unwrap_or(DataType::Text),
            "avg" | "bm25_score" | "rrf_score" | "round" | "sqrt" | "random" => DataType::Float8,
            "pg_is_in_recovery"
            | "pg_table_is_visible"
            | "fts_match"
            | "bool_and"
            | "bool_or"
            | "kvist_unregister_read_set"
            | "kvist_commit_is_ddl" => DataType::Bool,
            "now" | "pg_postmaster_start_time" => DataType::Timestamptz,
            "gen_random_uuid" | "uuidv7" => DataType::Uuid,
            "greatest" | "least" | "coalesce" | "nullif" => args
                .iter()
                .find(|a| !matches!(a, Expr::Literal(Value::Null)))
                .map(|a| infer_describe_type(a, tbl_cols))
                .unwrap_or(DataType::Text),
            _ => DataType::Text,
        },
        _ => DataType::Text,
    }
}

fn resolve_projection_schema(
    items: &[SelectItem],
    tbl_cols: &[(String, DataType)],
) -> Vec<ColumnInfo> {
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                for (name, dt) in tbl_cols {
                    out.push(ColumnInfo {
                        name: name.clone(),
                        data_type: dt.clone(),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| match expr {
                    Expr::Identifier(s) => s.clone(),
                    Expr::CompoundIdent(p) => {
                        p.last().cloned().unwrap_or_else(|| format!("col{i}"))
                    }
                    Expr::Function { name, .. } => name.clone(),
                    _ => format!("column{}", i + 1),
                });
                let dt = infer_describe_type(expr, tbl_cols);
                out.push(ColumnInfo {
                    name,
                    data_type: dt,
                });
            }
        }
    }
    out
}

fn fill_inferred_param_oids(session: &Session, stmt: &Statement, oids: &mut [i32]) {
    let Ok(snap) = session.store().read_branch(session.branch()) else {
        return;
    };
    match stmt {
        Statement::Insert(ins) => {
            if let Ok(Some(t)) = load_table(&snap, &ins.table) {
                let col_idxs: Vec<usize> = if let Some(cols) = &ins.columns {
                    cols.iter().filter_map(|c| t.col_index(c)).collect()
                } else {
                    (0..t.columns.len()).collect()
                };
                if let kvist_sql::ast::InsertSource::Values(rows) = &ins.source {
                    for r in rows {
                        for (ci, expr) in r.iter().enumerate() {
                            if let Expr::Param(p) = expr
                                && let Some(&tci) = col_idxs.get(ci)
                                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                                && *slot == 0
                            {
                                *slot = t.columns[tci].data_type.pg_oid();
                            }
                        }
                    }
                }
            }
        }
        Statement::Query(q) => {
            if let SetExpr::Select(sel) = &q.body
                && let Some(wc) = &sel.where_clause
            {
                let tables = list_tables(&snap).unwrap_or_default();
                infer_where_param_oids(wc, &tables, oids);
            }
        }
        Statement::Update(upd) => {
            if let Ok(Some(t)) = load_table(&snap, &upd.table) {
                let t_slice = std::slice::from_ref(&t);
                for (cname, expr) in &upd.assignments {
                    if let Expr::Param(p) = expr
                        && let Some(cidx) = t.col_index(cname)
                        && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                        && *slot == 0
                    {
                        *slot = t.columns[cidx].data_type.pg_oid();
                    } else {
                        infer_where_param_oids(expr, t_slice, oids);
                    }
                }
                if let Some(wc) = &upd.where_clause {
                    infer_where_param_oids(wc, t_slice, oids);
                }
            }
        }
        Statement::Delete(del) => {
            if let Ok(Some(t)) = load_table(&snap, &del.table)
                && let Some(wc) = &del.where_clause
            {
                infer_where_param_oids(wc, &[t], oids);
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

fn infer_where_param_oids(expr: &Expr, tables: &[kvist_sql::TableSchema], oids: &mut [i32]) {
    match expr {
        Expr::Binary { left, right, .. } => {
            let find_col_oid = |e: &Expr| -> Option<i32> {
                let cname = match e {
                    Expr::Identifier(s) => s.as_str(),
                    Expr::CompoundIdent(p) => p.last()?.as_str(),
                    _ => return None,
                };
                for t in tables {
                    if let Some(idx) = t.col_index(cname) {
                        return Some(t.columns[idx].data_type.pg_oid());
                    }
                }
                None
            };
            if let (Some(oid), Expr::Param(p)) = (find_col_oid(left), right.as_ref())
                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                && *slot == 0
            {
                *slot = oid;
            } else if let (Expr::Param(p), Some(oid)) = (left.as_ref(), find_col_oid(right))
                && let Some(slot) = oids.get_mut(p.saturating_sub(1))
                && *slot == 0
            {
                *slot = oid;
            }
            infer_where_param_oids(left, tables, oids);
            infer_where_param_oids(right, tables, oids);
        }
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => {
            infer_where_param_oids(expr, tables, oids)
        }
        _ => {}
    }
}

fn max_param_index(stmt: &Statement) -> usize {
    let mut m = 0usize;
    match stmt {
        Statement::Query(q) => scan_query_params(q, &mut m),
        Statement::Insert(ins) => {
            if let kvist_sql::ast::InsertSource::Values(rows) = &ins.source {
                for r in rows {
                    for e in r {
                        scan_expr_params(e, &mut m);
                    }
                }
            }
            if let Some(oc) = &ins.on_conflict
                && let kvist_sql::ast::OnConflictAction::DoUpdate {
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
        Statement::Update(upd) => {
            for (_, e) in &upd.assignments {
                scan_expr_params(e, &mut m);
            }
            if let Some(w) = &upd.where_clause {
                scan_expr_params(w, &mut m);
            }
        }
        Statement::Delete(del) => {
            if let Some(w) = &del.where_clause {
                scan_expr_params(w, &mut m);
            }
        }
        _ => {}
    }
    m
}

fn scan_query_params(q: &kvist_sql::ast::Query, max: &mut usize) {
    if let SetExpr::Select(sel) = &q.body {
        for it in &sel.projection {
            if let SelectItem::Expr { expr, .. } = it {
                scan_expr_params(expr, max);
            }
        }
        if let Some(w) = &sel.where_clause {
            scan_expr_params(w, max);
        }
        if let Some(h) = &sel.having {
            scan_expr_params(h, max);
        }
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
        Expr::Function { args, .. } => {
            for a in args {
                scan_expr_params(a, max);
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
