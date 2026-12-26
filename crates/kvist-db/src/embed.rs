//! Clean embeddable Rust API for KvistDB (`KvistDb::open(dir)` or `KvistDb::open_in_memory()`).

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use kvist_sql::ast::Statement;
use kvist_sql::{QueryResult, Session, SqlMergeReport, SqlResult, parse_sql};
use kvist_store::{
    BranchInfo, CommitId, DiffEntry, DiffStats, KvistStore, MergeStrategy, SimIo, SnapshotInfo,
    StoreConfig, StoreStats, SystemClock, VacuumReport,
};
use kvist_wire::PgWireServer;
use tokio::sync::watch;

/// Embeddable KvistDB handle (like SQLite, with 200ns branching, and a PG wire server).
#[derive(Clone)]
pub struct KvistDb {
    store: KvistStore,
}

impl KvistDb {
    /// Open or create a persistent on-disk KvistDB database in `dir`.
    pub fn open(dir: impl AsRef<Path>) -> kvist_store::Result<Self> {
        let store = KvistStore::open(dir, StoreConfig::default())?;
        Ok(Self { store })
    }

    pub fn open_with_config(
        dir: impl AsRef<Path>,
        config: StoreConfig,
    ) -> kvist_store::Result<Self> {
        let store = KvistStore::open(dir, config)?;
        Ok(Self { store })
    }

    /// Open a zero-disk in-memory KvistDB instance (ideal for unit tests and ephemeral agent sandboxes).
    pub fn open_in_memory() -> kvist_store::Result<Self> {
        let data = Arc::new(SimIo::new());
        let wal = Arc::new(SimIo::new());
        let clock = Arc::new(SystemClock);
        let store = KvistStore::open_with_io(
            data,
            wal,
            clock,
            StoreConfig {
                sync_wal_on_commit: false,
                ..StoreConfig::default()
            },
        )?;
        Ok(Self { store })
    }

    pub fn store(&self) -> &KvistStore {
        &self.store
    }

    pub fn session(&self) -> Session {
        Session::new(self.store.clone(), "main")
    }

    pub fn session_on(&self, branch: &str) -> kvist_store::Result<Session> {
        let _ = self.store.branch_head(branch)?;
        Ok(Session::new(self.store.clone(), branch))
    }

    /// Run SQL on `main` in a session of its own. Several statements are one transaction, like
    /// when a client sends them at once: if one fails, none of them has changed anything.
    pub fn execute(&self, sql: &str) -> SqlResult<Vec<QueryResult>> {
        run_together(self.session(), sql)
    }

    /// [`Self::execute`] on another branch.
    pub fn execute_on(&self, branch: &str, sql: &str) -> SqlResult<Vec<QueryResult>> {
        run_together(self.session_on(branch)?, sql)
    }

    pub fn create_branch(&self, name: &str, from: &str) -> kvist_store::Result<CommitId> {
        self.store.create_branch(name, from)
    }

    pub fn delete_branch(&self, name: &str) -> kvist_store::Result<()> {
        self.store.delete_branch(name)
    }

    pub fn list_branches(&self) -> Vec<BranchInfo> {
        self.store.list_branches()
    }

    pub fn create_snapshot(&self, name: &str, branch: &str) -> kvist_store::Result<CommitId> {
        self.store.create_snapshot(name, branch)
    }

    pub fn restore_snapshot(&self, snapshot: &str, branch: &str) -> kvist_store::Result<CommitId> {
        self.store.restore_snapshot(snapshot, branch)
    }

    pub fn list_snapshots(&self) -> Vec<SnapshotInfo> {
        self.store.list_snapshots()
    }

    pub fn diff_branches(
        &self,
        a: &str,
        b: &str,
    ) -> kvist_store::Result<(Vec<DiffEntry>, DiffStats)> {
        self.store.diff_branches(a, b)
    }

    pub fn merge_branch(
        &self,
        source: &str,
        target: &str,
        strategy: MergeStrategy,
    ) -> SqlResult<SqlMergeReport> {
        kvist_sql::sql_three_way_merge(&self.store, source, target, strategy)
    }

    pub fn checkpoint(&self) -> kvist_store::Result<()> {
        self.store.checkpoint()
    }

    pub fn gc_pages(&self, prune_history: bool) -> kvist_store::Result<usize> {
        self.store.gc_pages(prune_history)
    }

    /// Drop history older than [`StoreConfig::history_retention`] and reuse its space.
    pub fn vacuum(&self) -> kvist_store::Result<VacuumReport> {
        self.store.vacuum()
    }

    pub fn stats(&self) -> StoreStats {
        self.store.stats()
    }

    /// Serve this database over standard PostgreSQL Wire Protocol v3 on `addr`.
    ///
    /// Use [`crate::server_runtime`] if more than 500 clients may wait for locks at the same time.
    pub async fn serve_pgwire(
        &self,
        addr: SocketAddr,
        shutdown: watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        let srv = PgWireServer::new(self.store.clone());
        srv.bind_and_serve(addr, shutdown).await
    }
}

/// Same rules as a simple query over the wire. Dropping the session rolls back what is still open.
fn run_together(mut session: Session, sql: &str) -> SqlResult<Vec<QueryResult>> {
    let stmts = parse_sql(sql)?;
    let several = stmts.len() > 1;
    let mut results = Vec::with_capacity(stmts.len());
    for stmt in &stmts {
        let controls_transaction = matches!(
            stmt,
            Statement::Begin { .. }
                | Statement::Commit
                | Statement::Rollback { .. }
                | Statement::Savepoint(_)
                | Statement::ReleaseSavepoint(_)
                | Statement::Empty
        );
        if several && !controls_transaction {
            session.begin_implicit()?;
        }
        results.push(session.execute_stmt(stmt, &[])?);
    }
    if session.in_implicit_transaction() {
        session.execute_stmt(&Statement::Commit, &[])?;
    }
    Ok(results)
}
