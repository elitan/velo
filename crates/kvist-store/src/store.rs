use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::btree::{
    BTreeCursor, DiffEntry, DiffStats, MergeConflict, PageAlloc, btree_bulk_put_sorted,
    btree_collect_range_subtrees, btree_delete, btree_diff, btree_for_each_range, btree_get,
    btree_get_with, btree_put, btree_range_limit, btree_three_way_merge, collect_reachable_pages,
    read_meta_blob,
};
use crate::cache::PageCache;
use crate::dag::{BranchInfo, CommitId, CommitNode, DagState, MergeStrategy, SnapshotInfo};
use crate::error::{Result, StoreError};
use crate::io::{Clock, OsFileIo, StorageIo, SystemClock};
use crate::page::PageId;
use crate::reactive::{CommitEvent, ReactiveRegistry};
use crate::superblock::{FIRST_DATA_PAGE, Superblock};
use crate::wal::{KvOp, Wal, WalOp};

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub cache_pages: usize,
    pub sync_wal_on_commit: bool,
    pub auto_checkpoint_wal_bytes: u64,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            cache_pages: 16_384, // 64 MB default page cache
            sync_wal_on_commit: true,
            auto_checkpoint_wal_bytes: 64 * 1024 * 1024, // 64 MB WAL auto-checkpoint
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoreStats {
    pub branches: usize,
    pub snapshots: usize,
    pub commits: usize,
    pub next_page_id: PageId,
    pub free_pages: usize,
    pub dirty_pages: usize,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cached_pages: usize,
    pub wal_bytes: u64,
    pub wal_lsn: u64,
    pub checkpoint_generation: u64,
}

#[derive(Debug, Clone)]
pub struct MergeReport {
    pub new_commit: CommitId,
    pub applied: usize,
    pub conflicts: Vec<MergeConflict>,
}

/// Write-side state protected by a mutex ONLY for writers/checkpoints (never blocks MVCC readers!).
struct WriteState {
    superblock: Superblock,
    wal: Wal,
    next_tx_id: u64,
    current_meta_page: PageId,
}

const ROW_LOCK_SHARDS: usize = 64;

/// 64-shard per-row lock table enabling PostgreSQL-style `READ COMMITTED` concurrent updates
/// without false `40001` aborts (with 2-second deadlock detection -> SQLSTATE `40P01`).
struct RowLockTable {
    shards: [Mutex<HashSet<Vec<u8>>>; ROW_LOCK_SHARDS],
    cvar: [Condvar; ROW_LOCK_SHARDS],
}

impl RowLockTable {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashSet::new())),
            cvar: std::array::from_fn(|_| Condvar::new()),
        }
    }

    #[inline]
    fn shard_idx(key: &[u8]) -> usize {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        (h.finish() as usize) & (ROW_LOCK_SHARDS - 1)
    }

    fn lock(self: &Arc<Self>, lock_key: Vec<u8>) -> Result<RowLockGuard> {
        let idx = Self::shard_idx(&lock_key);
        let mut set = self.shards[idx].lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while set.contains(&lock_key) {
            let now = Instant::now();
            if now >= deadline {
                return Err(StoreError::Deadlock);
            }
            let (guard, timeout_res) = self.cvar[idx]
                .wait_timeout(set, deadline.saturating_duration_since(now))
                .unwrap();
            set = guard;
            if timeout_res.timed_out() && set.contains(&lock_key) {
                return Err(StoreError::Deadlock);
            }
        }
        set.insert(lock_key.clone());
        Ok(RowLockGuard {
            table: Arc::clone(self),
            shard: idx,
            key: lock_key,
        })
    }

    fn try_lock(self: &Arc<Self>, lock_key: Vec<u8>) -> Option<RowLockGuard> {
        let idx = Self::shard_idx(&lock_key);
        let mut set = self.shards[idx].lock().unwrap();
        if set.contains(&lock_key) {
            return None;
        }
        set.insert(lock_key.clone());
        Some(RowLockGuard {
            table: Arc::clone(self),
            shard: idx,
            key: lock_key,
        })
    }
}

/// Returns `true` if `key` is a catalog key (`0x01` prefix, or `[0x10, db..., 0x00, 0x01, ...]`).
#[inline]
fn is_catalog_key(key: &[u8]) -> bool {
    let inner = if key.first() == Some(&0x10) {
        match key[1..].iter().position(|&b| b == 0x00) {
            Some(pos) => &key[pos + 2..],
            None => key,
        }
    } else {
        key
    };
    inner.first() == Some(&0x01)
}

type AdvisoryLockMap = HashMap<(String, bool, i64), (u64, u32, u32)>;

/// Re-entrant PostgreSQL advisory lock table keyed by `(database, is_two_key, key: i64)`
/// with per-session owner tracking and separate session/transaction reference counts.
struct AdvisoryLockTable {
    state: Mutex<AdvisoryLockMap>,
    cvar: Condvar,
}

impl AdvisoryLockTable {
    fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            cvar: Condvar::new(),
        }
    }

    fn lock(
        &self,
        owner: u64,
        database: &str,
        is_two_key: bool,
        key: i64,
        is_xact: bool,
    ) -> Result<()> {
        let lk = (database.to_ascii_lowercase(), is_two_key, key);
        let mut map = self.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match map.get_mut(&lk) {
                None => {
                    let counts = if is_xact { (0, 1) } else { (1, 0) };
                    map.insert(lk, (owner, counts.0, counts.1));
                    return Ok(());
                }
                Some((cur_owner, sess_cnt, xact_cnt)) if *cur_owner == owner => {
                    if is_xact {
                        *xact_cnt = xact_cnt.saturating_add(1);
                    } else {
                        *sess_cnt = sess_cnt.saturating_add(1);
                    }
                    return Ok(());
                }
                Some(_) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(StoreError::Deadlock);
                    }
                    let (guard, timeout_res) = self
                        .cvar
                        .wait_timeout(map, deadline.saturating_duration_since(now))
                        .unwrap();
                    map = guard;
                    if timeout_res.timed_out()
                        && let Some((cur_owner, _, _)) = map.get(&lk)
                        && *cur_owner != owner
                    {
                        return Err(StoreError::Deadlock);
                    }
                }
            }
        }
    }

    fn try_lock(
        &self,
        owner: u64,
        database: &str,
        is_two_key: bool,
        key: i64,
        is_xact: bool,
    ) -> bool {
        let lk = (database.to_ascii_lowercase(), is_two_key, key);
        let mut map = self.state.lock().unwrap();
        match map.get_mut(&lk) {
            None => {
                let counts = if is_xact { (0, 1) } else { (1, 0) };
                map.insert(lk, (owner, counts.0, counts.1));
                true
            }
            Some((cur_owner, sess_cnt, xact_cnt)) if *cur_owner == owner => {
                if is_xact {
                    *xact_cnt = xact_cnt.saturating_add(1);
                } else {
                    *sess_cnt = sess_cnt.saturating_add(1);
                }
                true
            }
            Some(_) => false,
        }
    }

    fn unlock_session(&self, owner: u64, database: &str, is_two_key: bool, key: i64) -> bool {
        let lk = (database.to_ascii_lowercase(), is_two_key, key);
        let mut map = self.state.lock().unwrap();
        if let Some((cur_owner, sess_cnt, xact_cnt)) = map.get_mut(&lk)
            && *cur_owner == owner
            && *sess_cnt > 0
        {
            *sess_cnt -= 1;
            if *sess_cnt == 0 && *xact_cnt == 0 {
                map.remove(&lk);
                self.cvar.notify_all();
            }
            return true;
        }
        false
    }

    fn unlock_session_all(&self, owner: u64) {
        let mut map = self.state.lock().unwrap();
        let mut freed = false;
        map.retain(|_, (cur_owner, sess_cnt, xact_cnt)| {
            if *cur_owner == owner {
                *sess_cnt = 0;
                if *xact_cnt == 0 {
                    freed = true;
                    return false;
                }
            }
            true
        });
        if freed {
            self.cvar.notify_all();
        }
    }

    fn unlock_xact_all(&self, owner: u64) {
        let mut map = self.state.lock().unwrap();
        let mut freed = false;
        map.retain(|_, (cur_owner, sess_cnt, xact_cnt)| {
            if *cur_owner == owner {
                *xact_cnt = 0;
                if *sess_cnt == 0 {
                    freed = true;
                    return false;
                }
            }
            true
        });
        if freed {
            self.cvar.notify_all();
        }
    }

    fn unlock_everything(&self, owner: u64) {
        let mut map = self.state.lock().unwrap();
        let before = map.len();
        map.retain(|_, (cur_owner, _, _)| *cur_owner != owner);
        if map.len() != before {
            self.cvar.notify_all();
        }
    }
}

/// RAII exclusive per-row lock held by a `READ COMMITTED` transaction until `COMMIT`/`ROLLBACK`.
pub struct RowLockGuard {
    table: Arc<RowLockTable>,
    shard: usize,
    key: Vec<u8>,
}

impl Drop for RowLockGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.table.shards[self.shard].lock() {
            set.remove(&self.key);
            self.table.cvar[self.shard].notify_all();
        }
    }
}

/// Callback invoked in nanoseconds whenever a new `CommitId` lands on a branch.
pub type CommitListener = Arc<dyn Fn(&str, CommitId) + Send + Sync>;

/// Rich callback invoked after the WAL `fsync` barrier completes with full `CommitEvent` metadata.
pub type CommitEventListener = Arc<dyn Fn(&CommitEvent) + Send + Sync>;

/// Store-aware commit event listener that receives `&KvistStore` without creating an `Arc` cycle!
pub type CommitStoreEventListener = Arc<dyn Fn(&KvistStore, &CommitEvent) + Send + Sync>;

/// Callback invoked with the name of a branch after it was deleted.
pub type BranchDeleteListener = Arc<dyn Fn(&str) + Send + Sync>;

struct PendingNotify {
    branch: String,
    commit_id: CommitId,
    timestamp_ms: u64,
    written_keys: Vec<Vec<u8>>,
    full_branch_invalidation: bool,
}

/// Shared immutable/concurrent resources enabling lock-free parallel MVCC reads!
struct StoreShared {
    data_io: Arc<dyn StorageIo>,
    wal_io: Arc<dyn StorageIo>,
    clock: Arc<dyn Clock>,
    config: StoreConfig,
    /// 64-shard concurrent page cache (parallel readers never block each other or writers).
    cache: Arc<PageCache>,
    /// Commit/Branch/Snapshot DAG behind RwLock: readers take brief shared lock to resolve head.
    dag: RwLock<DagState>,
    /// Active pinned reader commit refcounts for epoch-based GC.
    pinned_readers: Mutex<HashMap<CommitId, usize>>,
    /// Serialized write/checkpoint coordinator.
    write_state: Mutex<WriteState>,
    /// Monotonic version bumped on any catalog/DDL write, branch reset/restore, or merge.
    catalog_version: AtomicU64,
    /// Lock-free cached B+Tree root PageId for `"main"` (1ns Acquire read, zero RwLock contention!).
    main_root_page: AtomicU64,
    /// 64-shard per-row lock table for `READ COMMITTED` EvalPlanQual concurrency.
    row_locks: Arc<RowLockTable>,
    /// PostgreSQL-compatible advisory lock table (`pg_advisory_lock`, `pg_try_advisory_lock`, ...).
    advisory_locks: AdvisoryLockTable,
    /// Monotonic session ID generator for advisory lock ownership.
    session_id_seq: AtomicU64,
    /// Lock-free monotonic counter for keyless table implicit rowids (zero `seq_key` contention!).
    implicit_rowid_seq: AtomicU64,
    /// Reactive commit listeners (powers live CDC, SSE invalidation, and PG `LISTEN`/`NOTIFY`).
    commit_listeners: RwLock<Vec<CommitListener>>,
    /// Rich post-fsync commit event listeners (powers table-level invalidation & ReadSet reactivity).
    commit_event_listeners: RwLock<Vec<CommitEventListener>>,
    /// Store-aware post-fsync commit event listeners (no `Arc<StoreShared>` capture cycle).
    commit_store_event_listeners: RwLock<Vec<CommitStoreEventListener>>,
    /// Pending durable notifications queued by WAL LSN so group-commit callbacks fire in strict order.
    pending_notifies: Mutex<BTreeMap<u64, PendingNotify>>,
    /// Serializes ordered draining of `pending_notifies` after WAL `fsync`.
    notify_dispatch_lock: Mutex<()>,
    /// Lock-free fast-path flags avoiding RwLock contention on hot write paths when no listeners exist.
    has_commit_listeners: AtomicBool,
    has_commit_event_listeners: AtomicBool,
    branch_delete_listeners: RwLock<Vec<BranchDeleteListener>>,
    /// Number of branches deleted since the store was opened.
    branch_deletes: AtomicU64,
    /// In-memory Convex-style ReadSet registry shared across all sessions on this store.
    reactive: Arc<ReactiveRegistry>,
}

impl StoreShared {
    #[inline]
    fn sync_main_root(&self, dag: &DagState) {
        if let Some(mb) = dag.branches.get("main")
            && let Some(c) = dag.commits.get(&mb.head.0)
        {
            self.main_root_page.store(c.root_page, Ordering::Release);
        }
    }

    fn apply_op_locked(
        &self,
        ws: &mut WriteState,
        op: &WalOp,
        validate_conflicts: bool,
    ) -> Result<Option<CommitId>> {
        let mut dag = self.dag.write().unwrap();
        let res = match op {
            WalOp::CommitBatch {
                branch,
                ops,
                timestamp_ms,
                message,
            } => {
                let head = dag.branch(branch)?.head;
                let base_root = dag.commit(head)?.root_page;
                let tx_id = ws.next_tx_id;
                ws.next_tx_id += 1;

                let mut root = base_root;
                let mut alloc = PageAlloc::new(
                    &*self.data_io,
                    &self.cache,
                    &mut ws.superblock.next_page_id,
                    &mut dag.free_pages,
                    tx_id,
                );
                alloc.defer_hashes = true;
                let mut touched_cat = false;
                if ops.len() >= 128 && ops.iter().all(|o| matches!(o, KvOp::Put { .. })) {
                    let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(ops.len());
                    for kv in ops {
                        if let KvOp::Put { key, value } = kv {
                            if is_catalog_key(key) {
                                touched_cat = true;
                            }
                            pairs.push((key.as_slice(), value.as_slice()));
                        }
                    }
                    // Stable sort + keep last value per duplicate key
                    pairs.sort_by(|a, b| a.0.cmp(b.0));
                    let mut dedup: Vec<(&[u8], &[u8])> = Vec::with_capacity(pairs.len());
                    for (k, v) in pairs {
                        if let Some(last) = dedup.last_mut()
                            && last.0 == k
                        {
                            last.1 = v;
                        } else {
                            dedup.push((k, v));
                        }
                    }
                    root = btree_bulk_put_sorted(&mut alloc, root, &dedup)?;
                } else {
                    for kv in ops {
                        match kv {
                            KvOp::Put { key, value } => {
                                if is_catalog_key(key) {
                                    touched_cat = true;
                                }
                                root = btree_put(&mut alloc, root, key, value)?;
                            }
                            KvOp::Delete { key } => {
                                if is_catalog_key(key) {
                                    touched_cat = true;
                                }
                                root = btree_delete(&mut alloc, root, key)?.0;
                            }
                        }
                    }
                }
                alloc.finish_batch(root)?;
                if touched_cat {
                    self.catalog_version.fetch_add(1, Ordering::Release);
                }
                let cid = dag.add_commit(Some(head), None, root, *timestamp_ms, message.clone());
                dag.branches.get_mut(branch).unwrap().head = cid;
                ws.superblock.commit_seq = cid.0;
                Ok(Some(cid))
            }
            WalOp::CommitMergeBatch {
                branch,
                second_parent,
                ops,
                timestamp_ms,
                message,
            } => {
                let head = dag.branch(branch)?.head;
                let base_root = dag.commit(head)?.root_page;
                let tx_id = ws.next_tx_id;
                ws.next_tx_id += 1;

                let mut root = base_root;
                let mut alloc = PageAlloc::new(
                    &*self.data_io,
                    &self.cache,
                    &mut ws.superblock.next_page_id,
                    &mut dag.free_pages,
                    tx_id,
                );
                alloc.defer_hashes = true;
                let mut touched_cat = false;
                for kv in ops {
                    match kv {
                        KvOp::Put { key, value } => {
                            if key.first() == Some(&0x01) {
                                touched_cat = true;
                            }
                            root = btree_put(&mut alloc, root, key, value)?;
                        }
                        KvOp::Delete { key } => {
                            if key.first() == Some(&0x01) {
                                touched_cat = true;
                            }
                            root = btree_delete(&mut alloc, root, key)?.0;
                        }
                    }
                }
                alloc.finish_batch(root)?;
                if touched_cat {
                    self.catalog_version.fetch_add(1, Ordering::Release);
                }
                let cid = dag.add_commit(
                    Some(head),
                    Some(*second_parent),
                    root,
                    *timestamp_ms,
                    message.clone(),
                );
                dag.branches.get_mut(branch).unwrap().head = cid;
                ws.superblock.commit_seq = cid.0;
                Ok(Some(cid))
            }
            WalOp::CreateBranch {
                name,
                from_commit,
                timestamp_ms,
            } => {
                if dag.branches.contains_key(name) {
                    return Err(StoreError::BranchAlreadyExists(name.clone()));
                }
                let _ = dag.commit(*from_commit)?;
                let id = dag.next_branch_id;
                dag.next_branch_id += 1;
                dag.branches.insert(
                    name.clone(),
                    BranchInfo {
                        name: name.clone(),
                        head: *from_commit,
                        created_at_ms: *timestamp_ms,
                        id,
                    },
                );
                Ok(Some(*from_commit))
            }
            WalOp::DeleteBranch { name } => {
                if name == &dag.default_branch {
                    return Err(StoreError::CannotDeleteDefaultBranch(name.clone()));
                }
                if dag.branches.remove(name).is_none() {
                    return Err(StoreError::BranchNotFound(name.clone()));
                }
                self.branch_deletes.fetch_add(1, Ordering::Release);
                Ok(None)
            }
            WalOp::ResetBranch { name, to_commit } => {
                let _ = dag.commit(*to_commit)?;
                let b = dag
                    .branches
                    .get_mut(name)
                    .ok_or_else(|| StoreError::BranchNotFound(name.clone()))?;
                b.head = *to_commit;
                self.catalog_version.fetch_add(1, Ordering::Release);
                Ok(Some(*to_commit))
            }
            WalOp::CreateSnapshot {
                name,
                commit,
                timestamp_ms,
            } => {
                if dag.snapshots.contains_key(name) {
                    return Err(StoreError::SnapshotAlreadyExists(name.clone()));
                }
                let _ = dag.commit(*commit)?;
                dag.snapshots.insert(
                    name.clone(),
                    SnapshotInfo {
                        name: name.clone(),
                        commit: *commit,
                        created_at_ms: *timestamp_ms,
                    },
                );
                Ok(Some(*commit))
            }
            WalOp::DeleteSnapshot { name } => {
                if dag.snapshots.remove(name).is_none() {
                    return Err(StoreError::SnapshotNotFound(name.clone()));
                }
                Ok(None)
            }
            WalOp::RestoreSnapshot {
                snapshot,
                target_branch,
            } => {
                let snap_commit = dag
                    .snapshots
                    .get(snapshot)
                    .ok_or_else(|| StoreError::SnapshotNotFound(snapshot.clone()))?
                    .commit;
                let b = dag
                    .branches
                    .get_mut(target_branch)
                    .ok_or_else(|| StoreError::BranchNotFound(target_branch.clone()))?;
                b.head = snap_commit;
                self.catalog_version.fetch_add(1, Ordering::Release);
                Ok(Some(snap_commit))
            }
            WalOp::MergeBranch {
                source,
                target,
                strategy,
                timestamp_ms,
            } => {
                let src_head = dag.branch(source)?.head;
                let tgt_head = dag.branch(target)?.head;
                let lca = dag.find_lca(tgt_head, src_head)?;
                let base_root = dag.commit(lca)?.root_page;
                let tgt_root = dag.commit(tgt_head)?.root_page;
                let src_root = dag.commit(src_head)?.root_page;

                let tx_id = ws.next_tx_id;
                ws.next_tx_id += 1;
                let mut alloc = PageAlloc::new(
                    &*self.data_io,
                    &self.cache,
                    &mut ws.superblock.next_page_id,
                    &mut dag.free_pages,
                    tx_id,
                );
                let outcome =
                    btree_three_way_merge(&mut alloc, base_root, tgt_root, src_root, *strategy)?;
                if validate_conflicts
                    && !outcome.conflicts.is_empty()
                    && *strategy == MergeStrategy::AbortOnConflict
                {
                    return Err(StoreError::MergeConflict {
                        count: outcome.conflicts.len(),
                    });
                }
                let cid = dag.add_commit(
                    Some(tgt_head),
                    Some(src_head),
                    outcome.merged_root,
                    *timestamp_ms,
                    format!("merge {source} into {target}"),
                );
                dag.branches.get_mut(target).unwrap().head = cid;
                ws.superblock.commit_seq = cid.0;
                self.catalog_version.fetch_add(1, Ordering::Release);
                Ok(Some(cid))
            }
        };
        if res.is_ok() {
            self.sync_main_root(&dag);
        }
        res
    }

    fn checkpoint_locked(&self, ws: &mut WriteState) -> Result<()> {
        let tx_id = ws.next_tx_id;
        ws.next_tx_id += 1;

        let (dag_bytes, meta_page) = {
            let mut dag = self.dag.write().unwrap();
            let bytes = dag.encode();
            let mut alloc = PageAlloc::new(
                &*self.data_io,
                &self.cache,
                &mut ws.superblock.next_page_id,
                &mut dag.free_pages,
                tx_id,
            );
            let mp = alloc.write_meta_blob(&bytes);
            (bytes, mp)
        };

        // 1. Flush all dirty CoW data + meta pages to data file (readers continue uninterrupted!).
        self.cache.flush_dirty(&*self.data_io)?;
        self.data_io.sync()?;

        // 2. Flip inactive dual-superblock atomically.
        let mut next_sb = ws.superblock.clone();
        next_sb.generation += 1;
        next_sb.dag_meta_page = meta_page;
        next_sb.dag_meta_len = dag_bytes.len() as u64;
        next_sb.wal_checkpoint_lsn = ws.wal.current_lsn();
        next_sb.write_to(&*self.data_io)?;
        self.data_io.sync()?;

        ws.superblock = next_sb;
        ws.current_meta_page = meta_page;

        // 3. Truncate WAL now that all records up to `wal_checkpoint_lsn` are durable in data file.
        ws.wal.reset_after_checkpoint(&*self.wal_io)?;
        Ok(())
    }

    fn maybe_auto_checkpoint(&self, ws: &mut WriteState) -> Result<bool> {
        if self.config.auto_checkpoint_wal_bytes > 0
            && ws.wal.write_offset() >= self.config.auto_checkpoint_wal_bytes
        {
            self.checkpoint_locked(ws)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn gc_pages_locked(
        &self,
        ws: &mut WriteState,
        prune_unreachable_commits: bool,
    ) -> Result<usize> {
        let pinned: Vec<CommitId> = {
            let pr = self.pinned_readers.lock().unwrap();
            pr.iter()
                .filter_map(|(&cid, &cnt)| if cnt > 0 { Some(cid) } else { None })
                .collect()
        };

        let (roots, existing_free) = {
            let mut dag = self.dag.write().unwrap();
            if prune_unreachable_commits {
                let live_commits = dag.reachable_commits(&pinned);
                dag.commits
                    .retain(|id, _| live_commits.contains(&CommitId(*id)));
            }
            let roots: Vec<PageId> = dag.commits.values().map(|c| c.root_page).collect();
            let existing: HashSet<PageId> = dag.free_pages.iter().copied().collect();
            (roots, existing)
        };

        let mut reachable: HashSet<PageId> = HashSet::new();
        for r in roots {
            collect_reachable_pages(&*self.data_io, &self.cache, r, &mut reachable)?;
        }
        if ws.current_meta_page != 0 {
            collect_reachable_pages(
                &*self.data_io,
                &self.cache,
                ws.current_meta_page,
                &mut reachable,
            )?;
        }

        let mut newly_freed = Vec::new();
        for pid in FIRST_DATA_PAGE..ws.superblock.next_page_id {
            if !reachable.contains(&pid) && !existing_free.contains(&pid) {
                newly_freed.push(pid);
            }
        }
        // Checkpoint BEFORE adding `newly_freed` into `free_pages` so dual-superblock atomicity holds!
        self.checkpoint_locked(ws)?;
        let reclaimed = newly_freed.len();
        if reclaimed > 0 {
            let mut dag = self.dag.write().unwrap();
            for pid in newly_freed {
                dag.free_pages.push(pid);
                self.cache.remove(pid);
            }
            drop(dag);
            self.checkpoint_locked(ws)?;
        }
        Ok(reclaimed)
    }
}

/// Pipelined WAL `fsync` barrier for Early Lock Release (ELR) + Group Commit!
/// Multiple transactions apply + `pwrite` sequentially (microseconds), release row locks immediately,
/// and coalesce all pending LSNs into ONE `fsync()` before any client receives `COMMIT`!
#[derive(Default)]
struct FsyncState {
    written_lsn: u64,
    synced_lsn: u64,
    syncing: bool,
    last_error: Option<String>,
}

/// High-concurrency, crash-safe Copy-on-Write branching key-value storage engine.
/// Parallel MVCC readers never block each other or writers; concurrent writers coalesce
/// through a pipelined WAL `fsync` group-commit barrier with Early Lock Release!
#[derive(Clone)]
pub struct KvistStore {
    shared: Arc<StoreShared>,
    fsync_coord: Arc<(Mutex<FsyncState>, Condvar)>,
}

/// Pinned MVCC snapshot reader. Fully parallel-safe (`Send + Sync`): reads hit the 16-shard
/// `PageCache` directly without touching any writer lock!
pub struct ReadSnapshot {
    shared: Arc<StoreShared>,
    commit_id: CommitId,
    root_page: PageId,
}

impl ReadSnapshot {
    pub fn commit_id(&self) -> CommitId {
        self.commit_id
    }

    pub fn root_page(&self) -> PageId {
        self.root_page
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        btree_get(
            &*self.shared.data_io,
            &self.shared.cache,
            self.root_page,
            key,
        )
    }

    pub fn range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        btree_range_limit(
            &*self.shared.data_io,
            &self.shared.cache,
            self.root_page,
            start,
            end,
            None,
            &mut out,
        )?;
        Ok(out)
    }

    pub fn range_limit(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        btree_range_limit(
            &*self.shared.data_io,
            &self.shared.cache,
            self.root_page,
            start,
            end,
            limit,
            &mut out,
        )?;
        Ok(out)
    }

    /// Zero-copy streaming prefix scan directly from 4KB leaf pages (zero `Vec` clones!).
    pub fn for_each_prefix<E>(
        &self,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), std::result::Result<StoreError, E>> {
        let end = next_prefix(prefix);
        let _ = btree_for_each_range(
            &*self.shared.data_io,
            &self.shared.cache,
            self.root_page,
            if prefix.is_empty() {
                None
            } else {
                Some(prefix)
            },
            end.as_deref(),
            &mut f,
        )?;
        Ok(())
    }

    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix.is_empty() {
            return self.range(None, None);
        }
        let end = next_prefix(prefix);
        self.range(Some(prefix), end.as_deref())
    }

    /// Open a lazy O(log N)-memory streaming cursor for vectorized chunked execution!
    pub fn cursor(&self, start: Option<&[u8]>, end: Option<Vec<u8>>) -> Result<BTreeCursor> {
        BTreeCursor::new(
            Arc::clone(&self.shared.data_io),
            Arc::clone(&self.shared.cache),
            self.root_page,
            start,
            end,
        )
    }

    pub fn cursor_prefix(&self, prefix: &[u8]) -> Result<BTreeCursor> {
        if prefix.is_empty() {
            self.cursor(None, None)
        } else {
            self.cursor(Some(prefix), next_prefix(prefix))
        }
    }
}

impl Drop for ReadSnapshot {
    fn drop(&mut self) {
        if let Ok(mut pr) = self.shared.pinned_readers.lock()
            && let Some(cnt) = pr.get_mut(&self.commit_id)
        {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                pr.remove(&self.commit_id);
            }
        }
    }
}

/// Write batch builder targeting a branch.
pub struct WriteBatch {
    branch: String,
    branch_id: Option<u64>,
    second_parent: Option<CommitId>,
    ops: Vec<KvOp>,
    message: String,
}

impl WriteBatch {
    pub fn new(branch: impl Into<String>) -> Self {
        Self {
            branch: branch.into(),
            branch_id: None,
            second_parent: None,
            ops: Vec::new(),
            message: String::new(),
        }
    }

    /// Fail the commit if the branch was deleted, even if a new one has the same name.
    pub fn for_branch_id(mut self, id: Option<u64>) -> Self {
        self.branch_id = id;
        self
    }

    pub fn with_second_parent(mut self, second_parent: CommitId) -> Self {
        self.second_parent = Some(second_parent);
        self
    }

    pub fn with_message(mut self, msg: impl Into<String>) -> Self {
        self.message = msg.into();
        self
    }

    pub fn with_key_prefix(mut self, prefix: &[u8]) -> Self {
        if prefix.is_empty() {
            return self;
        }
        for op in &mut self.ops {
            let key = match op {
                KvOp::Put { key, .. } | KvOp::Delete { key } => key,
            };
            let mut prefixed = Vec::with_capacity(prefix.len() + key.len());
            prefixed.extend_from_slice(prefix);
            prefixed.extend_from_slice(key);
            *key = prefixed;
        }
        self
    }

    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(KvOp::Put {
            key: key.into(),
            value: value.into(),
        });
        self
    }

    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(KvOp::Delete { key: key.into() });
        self
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn ops(&self) -> &[KvOp] {
        &self.ops
    }
}

impl KvistStore {
    pub fn open(dir: impl AsRef<Path>, config: StoreConfig) -> Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let data_io: Arc<dyn StorageIo> = Arc::new(OsFileIo::open(dir.join("kvist.data"))?);
        let wal_io: Arc<dyn StorageIo> = Arc::new(OsFileIo::open(dir.join("kvist.wal"))?);
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        Self::open_with_io(data_io, wal_io, clock, config)
    }

    pub fn open_with_io(
        data_io: Arc<dyn StorageIo>,
        wal_io: Arc<dyn StorageIo>,
        clock: Arc<dyn Clock>,
        config: StoreConfig,
    ) -> Result<Self> {
        let cache = Arc::new(PageCache::new(config.cache_pages));
        let (mut superblock, mut dag, current_meta_page) =
            if let Some(sb) = Superblock::load_latest(&*data_io)? {
                let dag = if sb.dag_meta_page != 0 && sb.dag_meta_len > 0 {
                    let bytes = read_meta_blob(
                        &*data_io,
                        &cache,
                        sb.dag_meta_page,
                        sb.dag_meta_len as usize,
                    )?;
                    DagState::decode(&bytes)?
                } else {
                    DagState::initial(clock.now_ms())
                };
                let mp = sb.dag_meta_page;
                (sb, dag, mp)
            } else {
                let sb = Superblock::initial();
                let dag = DagState::initial(clock.now_ms());
                (sb, dag, 0)
            };

        let (wal_records, wal_offset) = Wal::recover(&*wal_io)?;
        let max_wal_lsn = wal_records
            .last()
            .map(|r| r.lsn)
            .unwrap_or(superblock.wal_checkpoint_lsn)
            .max(superblock.wal_checkpoint_lsn);
        let wal = Wal::new(max_wal_lsn + 1, wal_offset);

        let is_brand_new = superblock.generation == 0 && wal_records.is_empty();
        if superblock.next_page_id < FIRST_DATA_PAGE {
            superblock.next_page_id = FIRST_DATA_PAGE;
        }
        if dag.branches.is_empty() {
            dag = DagState::initial(clock.now_ms());
        }

        let ckpt_lsn = superblock.wal_checkpoint_lsn;
        let ws = WriteState {
            superblock,
            wal,
            next_tx_id: 1,
            current_meta_page,
        };

        let init_main_root = dag
            .branches
            .get("main")
            .and_then(|b| dag.commits.get(&b.head.0))
            .map(|c| c.root_page)
            .unwrap_or(0);
        let init_rowid = ((clock.now_ms() & 0x0000_FFFF_FFFF_FFFF) << 16) | 1;
        let shared = Arc::new(StoreShared {
            data_io,
            wal_io,
            clock,
            config,
            cache,
            dag: RwLock::new(dag),
            pinned_readers: Mutex::new(HashMap::new()),
            write_state: Mutex::new(ws),
            catalog_version: AtomicU64::new(1),
            main_root_page: AtomicU64::new(init_main_root),
            row_locks: Arc::new(RowLockTable::new()),
            advisory_locks: AdvisoryLockTable::new(),
            session_id_seq: AtomicU64::new(1),
            implicit_rowid_seq: AtomicU64::new(init_rowid),
            commit_listeners: RwLock::new(Vec::new()),
            commit_event_listeners: RwLock::new(Vec::new()),
            commit_store_event_listeners: RwLock::new(Vec::new()),
            pending_notifies: Mutex::new(BTreeMap::new()),
            notify_dispatch_lock: Mutex::new(()),
            has_commit_listeners: AtomicBool::new(false),
            has_commit_event_listeners: AtomicBool::new(false),
            branch_delete_listeners: RwLock::new(Vec::new()),
            branch_deletes: AtomicU64::new(0),
            reactive: Arc::new(ReactiveRegistry::new()),
        });

        {
            let mut guard = shared.write_state.lock().unwrap();
            for rec in wal_records {
                if rec.lsn > ckpt_lsn {
                    shared.apply_op_locked(&mut guard, &rec.op, false)?;
                }
            }
            if is_brand_new {
                shared.checkpoint_locked(&mut guard)?;
            }
        }

        let init_synced = shared.write_state.lock().unwrap().wal.current_lsn();
        Ok(Self {
            shared,
            fsync_coord: Arc::new((
                Mutex::new(FsyncState {
                    written_lsn: init_synced,
                    synced_lsn: init_synced,
                    syncing: false,
                    last_error: None,
                }),
                Condvar::new(),
            )),
        })
    }

    /// Two-phase Pipelined WAL Group Commit with Early Lock Release (ELR):
    /// 1. Apply op to CoW B+Tree + sequential `pwrite` to WAL (microseconds), then invoke `on_applied`
    ///    (releasing row locks so waiting writers proceed immediately!).
    /// 2. Wait on the shared `fsync` barrier so ALL concurrent writers coalesce into ONE `fsync()`,
    ///    guaranteeing no client ever sees `COMMIT` until its LSN (and all prior LSNs) are durable!
    ///
    /// `expect_branch` makes the op fail unless that branch still has that id.
    fn execute_wal_op_elr<F>(
        &self,
        op: WalOp,
        expect_branch: Option<(String, u64)>,
        on_applied: F,
    ) -> Result<Option<CommitId>>
    where
        F: FnOnce(),
    {
        let has_simple_listeners = self.shared.has_commit_listeners.load(Ordering::Relaxed);
        let has_event_listeners = self
            .shared
            .has_commit_event_listeners
            .load(Ordering::Relaxed);
        let notify_meta: Option<(String, u64, Vec<Vec<u8>>, bool)> =
            if !has_simple_listeners && !has_event_listeners {
                None
            } else {
                match &op {
                    WalOp::CommitBatch {
                        branch,
                        ops,
                        timestamp_ms,
                        ..
                    }
                    | WalOp::CommitMergeBatch {
                        branch,
                        ops,
                        timestamp_ms,
                        ..
                    } => {
                        let mut written = Vec::new();
                        if has_event_listeners {
                            written.reserve(ops.len());
                            for kv in ops {
                                match kv {
                                    KvOp::Put { key, .. } | KvOp::Delete { key } => {
                                        written.push(key.clone());
                                    }
                                }
                            }
                            written.sort();
                            written.dedup();
                        }
                        Some((branch.clone(), *timestamp_ms, written, false))
                    }
                    WalOp::MergeBranch {
                        target,
                        timestamp_ms,
                        ..
                    } => Some((target.clone(), *timestamp_ms, Vec::new(), true)),
                    WalOp::RestoreSnapshot { target_branch, .. } => Some((
                        target_branch.clone(),
                        self.shared.clock.now_ms(),
                        Vec::new(),
                        true,
                    )),
                    WalOp::ResetBranch { name, .. } => {
                        Some((name.clone(), self.shared.clock.now_ms(), Vec::new(), true))
                    }
                    _ => None,
                }
            };

        let (cid, my_lsn, need_sync) = {
            let mut ws = self.shared.write_state.lock().unwrap();
            if let Some((name, id)) = expect_branch
                && self.branch_id(&name) != Some(id)
            {
                return Err(StoreError::BranchNotFound(name));
            }
            let cid = self.shared.apply_op_locked(&mut ws, &op, true)?;
            let lsn = ws.wal.append_batch(&*self.shared.wal_io, &[op], false)?;
            let sync = self.shared.config.sync_wal_on_commit;
            let did_ckpt = self.shared.maybe_auto_checkpoint(&mut ws)?;
            // Enqueue durable notification under `write_state` so LSN ordering is exact!
            if let (
                Some((branch, timestamp_ms, written_keys, full_branch_invalidation)),
                Some(new_cid),
            ) = (notify_meta, cid)
            {
                self.shared.pending_notifies.lock().unwrap().insert(
                    lsn,
                    PendingNotify {
                        branch,
                        commit_id: new_cid,
                        timestamp_ms,
                        written_keys,
                        full_branch_invalidation,
                    },
                );
            }
            let (lock, _) = &*self.fsync_coord;
            let mut fs = lock.lock().unwrap();
            if lsn > fs.written_lsn {
                fs.written_lsn = lsn;
            }
            if did_ckpt && lsn > fs.synced_lsn {
                fs.synced_lsn = lsn;
            }
            (cid, lsn, sync && !did_ckpt)
        };

        // Early Lock Release: op is applied & WAL-buffered at `my_lsn`, so waiting writers
        // can immediately read our version and append at `LSN > my_lsn` while we fsync!
        on_applied();

        if need_sync {
            let (lock, cv) = &*self.fsync_coord;
            let mut fs = lock.lock().unwrap();
            while fs.synced_lsn < my_lsn {
                if !fs.syncing {
                    fs.syncing = true;
                    drop(fs);
                    // Adaptive group-commit coalescing: if another writer is actively inside
                    // `write_state` right now, yield briefly so its WAL `pwrite` piggybacks on our fsync!
                    for _ in 0..4 {
                        if self.shared.write_state.try_lock().is_ok() {
                            break;
                        }
                        std::thread::yield_now();
                    }
                    let target = lock.lock().unwrap().written_lsn;
                    let sync_res = self.shared.wal_io.sync();
                    fs = lock.lock().unwrap();
                    fs.syncing = false;
                    match sync_res {
                        Ok(()) => {
                            fs.last_error = None;
                            if target > fs.synced_lsn {
                                fs.synced_lsn = target;
                            }
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            fs.last_error = Some(msg.clone());
                            cv.notify_all();
                            drop(fs);
                            // Memory already mutated via ELR: trigger full-branch resync so subscribers never go stale.
                            self.drain_pending_notifies(my_lsn, true);
                            return Err(StoreError::Io(std::io::Error::other(msg)));
                        }
                    }
                    cv.notify_all();
                } else {
                    fs = cv.wait(fs).unwrap();
                    if let Some(err) = &fs.last_error
                        && fs.synced_lsn < my_lsn
                    {
                        let err_cloned = err.clone();
                        drop(fs);
                        self.drain_pending_notifies(my_lsn, true);
                        return Err(StoreError::Io(std::io::Error::other(err_cloned)));
                    }
                }
            }
        }

        // Fire reactive commit listeners AFTER the durable WAL fsync barrier in strict LSN order!
        if has_simple_listeners || has_event_listeners {
            self.drain_pending_notifies(my_lsn, false);
        }

        Ok(cid)
    }

    fn drain_pending_notifies(&self, up_to_lsn: u64, force_resync: bool) {
        let _dispatch_guard = self.shared.notify_dispatch_lock.lock().unwrap();
        let ready: Vec<PendingNotify> = {
            let mut map = self.shared.pending_notifies.lock().unwrap();
            let split_key = up_to_lsn.saturating_add(1);
            let rest = map.split_off(&split_key);
            let ready_map = std::mem::replace(&mut *map, rest);
            ready_map.into_values().collect()
        };
        if ready.is_empty() {
            return;
        }
        let has_simple = self.shared.has_commit_listeners.load(Ordering::Acquire);
        let has_ev = self
            .shared
            .has_commit_event_listeners
            .load(Ordering::Acquire);

        for item in ready {
            if has_simple {
                let listeners = self.shared.commit_listeners.read().unwrap();
                for cb in listeners.iter() {
                    cb(&item.branch, item.commit_id);
                }
            }
            if has_ev {
                let ev = CommitEvent {
                    branch: item.branch,
                    commit_id: item.commit_id,
                    timestamp_ms: item.timestamp_ms,
                    written_keys: if force_resync {
                        Vec::new()
                    } else {
                        item.written_keys
                    },
                    full_branch_invalidation: item.full_branch_invalidation || force_resync,
                };
                let ev_listeners = self.shared.commit_event_listeners.read().unwrap();
                for cb in ev_listeners.iter() {
                    cb(&ev);
                }
                drop(ev_listeners);

                let store_listeners = self.shared.commit_store_event_listeners.read().unwrap();
                for cb in store_listeners.iter() {
                    cb(self, &ev);
                }
            }
        }
    }

    fn execute_wal_op(&self, op: WalOp) -> Result<Option<CommitId>> {
        self.execute_wal_op_elr(op, None, || {})
    }

    // ---- Lock-Free Parallel MVCC Read API ----

    pub fn read_branch(&self, branch: &str) -> Result<ReadSnapshot> {
        let (head, root_page) = {
            let dag = self.shared.dag.read().unwrap();
            let head = dag.branch(branch)?.head;
            let root = dag.commit(head)?.root_page;
            (head, root)
        };
        *self
            .shared
            .pinned_readers
            .lock()
            .unwrap()
            .entry(head)
            .or_insert(0) += 1;
        Ok(ReadSnapshot {
            shared: Arc::clone(&self.shared),
            commit_id: head,
            root_page,
        })
    }

    pub fn read_commit(&self, commit: CommitId) -> Result<ReadSnapshot> {
        let root_page = {
            let dag = self.shared.dag.read().unwrap();
            dag.commit(commit)?.root_page
        };
        *self
            .shared
            .pinned_readers
            .lock()
            .unwrap()
            .entry(commit)
            .or_insert(0) += 1;
        Ok(ReadSnapshot {
            shared: Arc::clone(&self.shared),
            commit_id: commit,
            root_page,
        })
    }

    pub fn read_snapshot(&self, snapshot_name: &str) -> Result<ReadSnapshot> {
        let cid = {
            let dag = self.shared.dag.read().unwrap();
            dag.snapshots
                .get(snapshot_name)
                .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_name.to_string()))?
                .commit
        };
        self.read_commit(cid)
    }

    pub fn read_branch_as_of(&self, branch: &str, timestamp_ms: u64) -> Result<ReadSnapshot> {
        let cid = {
            let dag = self.shared.dag.read().unwrap();
            dag.commit_at(branch, timestamp_ms)?
        };
        self.read_commit(cid)
    }

    /// Lock-free parallel point lookup (zero `pinned_readers` Mutex contention across threads!).
    pub fn get(&self, branch: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let root_page = {
            let dag = self.shared.dag.read().unwrap();
            let head = dag.branch(branch)?.head;
            dag.commit(head)?.root_page
        };
        btree_get(&*self.shared.data_io, &self.shared.cache, root_page, key)
    }

    /// Zero-copy lock-free point lookup passing `&[u8]` straight from the 4KB leaf page!
    pub fn get_with<R>(
        &self,
        branch: &str,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let root_page = if branch == "main" {
            self.shared.main_root_page.load(Ordering::Acquire)
        } else {
            let dag = self.shared.dag.read().unwrap();
            let head = dag.branch(branch)?.head;
            dag.commit(head)?.root_page
        };
        btree_get_with(&*self.shared.data_io, &self.shared.cache, root_page, key, f)
    }

    /// Zero-copy lock-free streaming prefix scan on a branch's current head!
    pub fn for_each_prefix_on<E>(
        &self,
        branch: &str,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), std::result::Result<StoreError, E>> {
        let root_page = if branch == "main" {
            self.shared.main_root_page.load(Ordering::Acquire)
        } else {
            let dag = self.shared.dag.read().unwrap();
            let head = dag.branch(branch).map_err(Ok)?.head;
            dag.commit(head).map_err(Ok)?.root_page
        };
        let end = next_prefix(prefix);
        let _ = btree_for_each_range(
            &*self.shared.data_io,
            &self.shared.cache,
            root_page,
            if prefix.is_empty() {
                None
            } else {
                Some(prefix)
            },
            end.as_deref(),
            &mut f,
        )?;
        Ok(())
    }

    /// Lock-free multi-core parallel prefix scan over disjoint B+Tree subtrees!
    /// Distributes subtrees across up to `available_parallelism()` CPU cores using `std::thread::scope`.
    pub fn parallel_for_each_prefix_on<Acc, E, Init, Fold>(
        &self,
        branch: &str,
        prefix: &[u8],
        init: Init,
        fold: Fold,
    ) -> std::result::Result<Vec<Acc>, std::result::Result<StoreError, E>>
    where
        Acc: Send,
        E: Send,
        Init: Fn() -> Acc + Sync,
        Fold: Fn(&mut Acc, &[u8], &[u8]) -> std::result::Result<bool, E> + Sync,
    {
        let root_page = if branch == "main" {
            self.shared.main_root_page.load(Ordering::Acquire)
        } else {
            let dag = self.shared.dag.read().unwrap();
            let head = dag.branch(branch).map_err(Ok)?.head;
            dag.commit(head).map_err(Ok)?.root_page
        };
        if root_page == 0 {
            return Ok(Vec::new());
        }
        let start = if prefix.is_empty() {
            None
        } else {
            Some(prefix)
        };
        let end = next_prefix(prefix);
        let max_workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 8))
            .unwrap_or(4);
        let subtrees = btree_collect_range_subtrees(
            &*self.shared.data_io,
            &self.shared.cache,
            root_page,
            start,
            end.as_deref(),
            max_workers * 2,
        )
        .map_err(Ok)?;
        if subtrees.len() < 4 || max_workers <= 1 {
            let mut acc = init();
            let _ = btree_for_each_range(
                &*self.shared.data_io,
                &self.shared.cache,
                root_page,
                start,
                end.as_deref(),
                &mut |k, v| fold(&mut acc, k, v),
            )?;
            return Ok(vec![acc]);
        }

        let num_workers = max_workers.min(subtrees.len());
        let chunk_size = subtrees.len().div_ceil(num_workers);
        let io = &*self.shared.data_io;
        let cache = &self.shared.cache;
        let end_ref = end.as_deref();
        let init_ref = &init;
        let fold_ref = &fold;

        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(num_workers);
            for chunk in subtrees.chunks(chunk_size) {
                handles.push(s.spawn(move || {
                    let mut acc = init_ref();
                    for &sub_root in chunk {
                        let _ = btree_for_each_range(
                            io,
                            cache,
                            sub_root,
                            start,
                            end_ref,
                            &mut |k, v| fold_ref(&mut acc, k, v),
                        )?;
                    }
                    Ok::<Acc, std::result::Result<StoreError, E>>(acc)
                }));
            }
            let mut out = Vec::with_capacity(handles.len());
            for h in handles {
                out.push(h.join().unwrap()?);
            }
            Ok(out)
        })
    }

    // ---- Write API ----

    /// Register a reactive commit listener invoked after durable WAL `fsync` whenever a branch advances.
    pub fn on_commit(&self, cb: impl Fn(&str, CommitId) + Send + Sync + 'static) {
        self.shared
            .commit_listeners
            .write()
            .unwrap()
            .push(Arc::new(cb));
        self.shared
            .has_commit_listeners
            .store(true, Ordering::Release);
    }

    /// Register a listener invoked after a branch is deleted.
    pub fn on_branch_delete(&self, cb: impl Fn(&str) + Send + Sync + 'static) {
        let mut listeners = self.shared.branch_delete_listeners.write().unwrap();
        listeners.push(Arc::new(cb));
    }

    /// Register a rich durable commit listener receiving written keys and branch invalidation metadata.
    pub fn on_commit_event(&self, cb: impl Fn(&CommitEvent) + Send + Sync + 'static) {
        self.shared
            .commit_event_listeners
            .write()
            .unwrap()
            .push(Arc::new(cb));
        self.shared
            .has_commit_event_listeners
            .store(true, Ordering::Release);
    }

    /// Register a store-aware durable commit listener (receives `&KvistStore` with zero `Arc` cycle!).
    pub fn on_commit_event_with_store(
        &self,
        cb: impl Fn(&KvistStore, &CommitEvent) + Send + Sync + 'static,
    ) {
        self.shared
            .commit_store_event_listeners
            .write()
            .unwrap()
            .push(Arc::new(cb));
        self.shared
            .has_commit_event_listeners
            .store(true, Ordering::Release);
    }

    /// Access the store's shared Convex-style reactive `ReadSet` registry.
    pub fn reactive(&self) -> &Arc<ReactiveRegistry> {
        &self.shared.reactive
    }

    /// Lookup commit metadata (timestamp, parents, message) for `commit`.
    pub fn commit_node(&self, commit: CommitId) -> Result<CommitNode> {
        self.shared.dag.read().unwrap().commit(commit).cloned()
    }

    /// Lookup a commit's timestamp in milliseconds since Unix epoch.
    pub fn commit_timestamp_ms(&self, commit: CommitId) -> Option<u64> {
        self.shared
            .dag
            .read()
            .unwrap()
            .commits
            .get(&commit.0)
            .map(|c| c.timestamp_ms)
    }

    /// Lock-free unique monotonic implicit rowid for tables without an explicit PRIMARY KEY.
    #[inline]
    pub fn next_implicit_rowid(&self) -> u64 {
        self.shared
            .implicit_rowid_seq
            .fetch_add(1, Ordering::Relaxed)
    }

    /// Acquire an exclusive per-row lock for `READ COMMITTED` EvalPlanQual updates.
    /// Released automatically when the returned `RowLockGuard` is dropped (on `COMMIT`/`ROLLBACK`).
    pub fn lock_row(&self, branch: &str, key: &[u8]) -> Result<RowLockGuard> {
        let mut lk = Vec::with_capacity(branch.len() + 1 + key.len());
        lk.extend_from_slice(branch.as_bytes());
        lk.push(0);
        lk.extend_from_slice(key);
        self.shared.row_locks.lock(lk)
    }

    /// Non-blocking attempt to acquire an exclusive per-row lock (`FOR UPDATE NOWAIT` / `SKIP LOCKED`).
    pub fn try_lock_row(&self, branch: &str, key: &[u8]) -> Option<RowLockGuard> {
        let mut lk = Vec::with_capacity(branch.len() + 1 + key.len());
        lk.extend_from_slice(branch.as_bytes());
        lk.push(0);
        lk.extend_from_slice(key);
        self.shared.row_locks.try_lock(lk)
    }

    /// Allocate a unique monotonic owner ID for session/transaction advisory locks.
    pub fn next_session_id(&self) -> u64 {
        self.shared.session_id_seq.fetch_add(1, Ordering::Relaxed)
    }

    pub fn advisory_lock(
        &self,
        owner: u64,
        database: &str,
        is_two_key: bool,
        key: i64,
    ) -> Result<()> {
        self.shared
            .advisory_locks
            .lock(owner, database, is_two_key, key, false)
    }

    pub fn try_advisory_lock(
        &self,
        owner: u64,
        database: &str,
        is_two_key: bool,
        key: i64,
    ) -> bool {
        self.shared
            .advisory_locks
            .try_lock(owner, database, is_two_key, key, false)
    }

    pub fn advisory_lock_xact(
        &self,
        owner: u64,
        database: &str,
        is_two_key: bool,
        key: i64,
    ) -> Result<()> {
        self.shared
            .advisory_locks
            .lock(owner, database, is_two_key, key, true)
    }

    pub fn try_advisory_lock_xact(
        &self,
        owner: u64,
        database: &str,
        is_two_key: bool,
        key: i64,
    ) -> bool {
        self.shared
            .advisory_locks
            .try_lock(owner, database, is_two_key, key, true)
    }

    pub fn advisory_unlock(&self, owner: u64, database: &str, is_two_key: bool, key: i64) -> bool {
        self.shared
            .advisory_locks
            .unlock_session(owner, database, is_two_key, key)
    }

    pub fn advisory_unlock_all(&self, owner: u64) {
        self.shared.advisory_locks.unlock_session_all(owner);
    }

    pub fn advisory_unlock_xact_all(&self, owner: u64) {
        self.shared.advisory_locks.unlock_xact_all(owner);
    }

    pub fn advisory_release_session(&self, owner: u64) {
        self.shared.advisory_locks.unlock_everything(owner);
    }

    pub fn commit(&self, batch: WriteBatch) -> Result<CommitId> {
        self.commit_with_elr(batch, || {})
    }

    /// Commit `batch` with Early Lock Release: `on_applied` runs immediately after the CoW B+Tree
    /// mutation and WAL `pwrite` succeed, BEFORE waiting for the coalesced group-commit `fsync`!
    pub fn commit_with_elr(
        &self,
        batch: WriteBatch,
        on_applied: impl FnOnce(),
    ) -> Result<CommitId> {
        let ts = self.shared.clock.now_ms();
        let expect_branch = batch.branch_id.map(|id| (batch.branch.clone(), id));
        let wal_op = match batch.second_parent {
            Some(second_parent) => WalOp::CommitMergeBatch {
                branch: batch.branch,
                second_parent,
                ops: batch.ops,
                timestamp_ms: ts,
                message: batch.message,
            },
            None => WalOp::CommitBatch {
                branch: batch.branch,
                ops: batch.ops,
                timestamp_ms: ts,
                message: batch.message,
            },
        };
        let cid = self.execute_wal_op_elr(wal_op, expect_branch, on_applied)?;
        Ok(cid.unwrap())
    }

    pub fn put(
        &self,
        branch: &str,
        key: impl Into<Vec<u8>>,
        value: impl Into<Vec<u8>>,
    ) -> Result<CommitId> {
        let mut b = WriteBatch::new(branch);
        b.put(key, value);
        self.commit(b)
    }

    pub fn delete(&self, branch: &str, key: impl Into<Vec<u8>>) -> Result<CommitId> {
        let mut b = WriteBatch::new(branch);
        b.delete(key);
        self.commit(b)
    }

    // ---- Branching / Snapshot / Time-Travel / Diff / Merge API ----

    pub fn create_branch(&self, name: &str, from_branch: &str) -> Result<CommitId> {
        let from_commit = self.shared.dag.read().unwrap().branch(from_branch)?.head;
        let ts = self.shared.clock.now_ms();
        self.create_branch_at_commit(name, from_commit, ts)
    }

    pub fn create_branch_at_time(
        &self,
        name: &str,
        from_branch: &str,
        timestamp_ms: u64,
    ) -> Result<CommitId> {
        let from_commit = {
            let dag = self.shared.dag.read().unwrap();
            let found = dag.commit_at(from_branch, timestamp_ms)?;
            // `commit_at` falls back to the oldest commit, which is usually an empty database.
            let oldest_ms = dag.commit(found)?.timestamp_ms;
            if oldest_ms > timestamp_ms {
                return Err(StoreError::BeforeHistory {
                    branch: from_branch.to_string(),
                    oldest_ms,
                });
            }
            found
        };
        let ts = self.shared.clock.now_ms();
        self.create_branch_at_commit(name, from_commit, ts)
    }

    pub fn create_branch_at_commit(
        &self,
        name: &str,
        from_commit: CommitId,
        ts: u64,
    ) -> Result<CommitId> {
        let cid = self.execute_wal_op(WalOp::CreateBranch {
            name: name.to_string(),
            from_commit,
            timestamp_ms: ts,
        })?;
        Ok(cid.unwrap())
    }

    pub fn delete_branch(&self, name: &str) -> Result<()> {
        self.execute_wal_op(WalOp::DeleteBranch {
            name: name.to_string(),
        })?;
        self.shared.reactive.remove_branch(name);
        for cb in self.shared.branch_delete_listeners.read().unwrap().iter() {
            cb(name);
        }
        Ok(())
    }

    pub fn reset_branch(&self, name: &str, to_commit: CommitId) -> Result<()> {
        self.execute_wal_op(WalOp::ResetBranch {
            name: name.to_string(),
            to_commit,
        })?;
        Ok(())
    }

    pub fn reset_branch_to_branch(&self, name: &str, source_branch: &str) -> Result<()> {
        let to_commit = self.shared.dag.read().unwrap().branch(source_branch)?.head;
        self.reset_branch(name, to_commit)
    }

    pub fn create_snapshot(&self, name: &str, branch: &str) -> Result<CommitId> {
        let commit = self.shared.dag.read().unwrap().branch(branch)?.head;
        let ts = self.shared.clock.now_ms();
        let cid = self.execute_wal_op(WalOp::CreateSnapshot {
            name: name.to_string(),
            commit,
            timestamp_ms: ts,
        })?;
        Ok(cid.unwrap())
    }

    pub fn delete_snapshot(&self, name: &str) -> Result<()> {
        self.execute_wal_op(WalOp::DeleteSnapshot {
            name: name.to_string(),
        })?;
        Ok(())
    }

    pub fn restore_snapshot(&self, snapshot: &str, target_branch: &str) -> Result<CommitId> {
        let cid = self.execute_wal_op(WalOp::RestoreSnapshot {
            snapshot: snapshot.to_string(),
            target_branch: target_branch.to_string(),
        })?;
        Ok(cid.unwrap())
    }

    pub fn diff_branches(
        &self,
        branch_a: &str,
        branch_b: &str,
    ) -> Result<(Vec<DiffEntry>, DiffStats)> {
        let (ra, rb) = {
            let dag = self.shared.dag.read().unwrap();
            let ha = dag.branch(branch_a)?.head;
            let hb = dag.branch(branch_b)?.head;
            (dag.commit(ha)?.root_page, dag.commit(hb)?.root_page)
        };
        btree_diff(&*self.shared.data_io, &self.shared.cache, ra, rb)
    }

    pub fn diff_commits(&self, a: CommitId, b: CommitId) -> Result<(Vec<DiffEntry>, DiffStats)> {
        let (ra, rb) = {
            let dag = self.shared.dag.read().unwrap();
            (dag.commit(a)?.root_page, dag.commit(b)?.root_page)
        };
        btree_diff(&*self.shared.data_io, &self.shared.cache, ra, rb)
    }

    pub fn preview_merge(
        &self,
        source: &str,
        target: &str,
    ) -> Result<(CommitId, Vec<DiffEntry>, Vec<MergeConflict>)> {
        let (lca, base_root, tgt_root, src_root) = {
            let dag = self.shared.dag.read().unwrap();
            let src_head = dag.branch(source)?.head;
            let tgt_head = dag.branch(target)?.head;
            let lca = dag.find_lca(tgt_head, src_head)?;
            (
                lca,
                dag.commit(lca)?.root_page,
                dag.commit(tgt_head)?.root_page,
                dag.commit(src_head)?.root_page,
            )
        };

        let (diff_tgt, _) = btree_diff(
            &*self.shared.data_io,
            &self.shared.cache,
            base_root,
            tgt_root,
        )?;
        let (diff_src, _) = btree_diff(
            &*self.shared.data_io,
            &self.shared.cache,
            base_root,
            src_root,
        )?;

        let mut tgt_map = HashMap::new();
        for d in diff_tgt {
            match d {
                DiffEntry::Added { key, value } => {
                    tgt_map.insert(key, Some(value));
                }
                DiffEntry::Removed { key, .. } => {
                    tgt_map.insert(key, None);
                }
                DiffEntry::Modified { key, new_value, .. } => {
                    tgt_map.insert(key, Some(new_value));
                }
            }
        }
        let mut conflicts = Vec::new();
        for d in &diff_src {
            let (k, base_v, src_v) = match d {
                DiffEntry::Added { key, value } => (key, None, Some(value.clone())),
                DiffEntry::Removed { key, old_value } => (key, Some(old_value.clone()), None),
                DiffEntry::Modified {
                    key,
                    old_value,
                    new_value,
                } => (key, Some(old_value.clone()), Some(new_value.clone())),
            };
            if let Some(tgt_v) = tgt_map.get(k)
                && tgt_v != &src_v
            {
                conflicts.push(MergeConflict {
                    key: k.clone(),
                    base: base_v,
                    target: tgt_v.clone(),
                    source: src_v,
                });
            }
        }
        Ok((lca, diff_src, conflicts))
    }

    pub fn merge_branch(
        &self,
        source: &str,
        target: &str,
        strategy: MergeStrategy,
    ) -> Result<MergeReport> {
        let (_, diff_src, conflicts) = self.preview_merge(source, target)?;
        if !conflicts.is_empty() && strategy == MergeStrategy::AbortOnConflict {
            return Err(StoreError::MergeConflict {
                count: conflicts.len(),
            });
        }
        let ts = self.shared.clock.now_ms();
        let new_commit = self
            .execute_wal_op(WalOp::MergeBranch {
                source: source.to_string(),
                target: target.to_string(),
                strategy,
                timestamp_ms: ts,
            })?
            .unwrap();
        Ok(MergeReport {
            new_commit,
            applied: diff_src.len(),
            conflicts,
        })
    }

    // ---- Introspection, Checkpointing & Epoch GC ----

    #[inline]
    pub fn catalog_version(&self) -> u64 {
        self.shared.catalog_version.load(Ordering::Acquire)
    }

    pub fn list_branches(&self) -> Vec<BranchInfo> {
        self.shared
            .dag
            .read()
            .unwrap()
            .branches
            .values()
            .cloned()
            .collect()
    }

    pub fn list_snapshots(&self) -> Vec<SnapshotInfo> {
        self.shared
            .dag
            .read()
            .unwrap()
            .snapshots
            .values()
            .cloned()
            .collect()
    }

    pub fn commit_history(&self, branch: &str, limit: usize) -> Result<Vec<CommitNode>> {
        let dag = self.shared.dag.read().unwrap();
        let mut out = Vec::new();
        let mut cur = Some(dag.branch(branch)?.head);
        while let Some(cid) = cur {
            if out.len() >= limit {
                break;
            }
            let node = dag.commit(cid)?.clone();
            cur = node.parent;
            out.push(node);
        }
        Ok(out)
    }

    /// Id of `branch`, or `None` if it does not exist. Ids are never reused.
    pub fn branch_id(&self, branch: &str) -> Option<u64> {
        let dag = self.shared.dag.read().unwrap();
        dag.branches.get(branch).map(|b| b.id)
    }

    /// Changes whenever a branch is deleted: a cheap way to skip looking up [`Self::branch_id`].
    pub fn branch_deletes(&self) -> u64 {
        self.shared.branch_deletes.load(Ordering::Acquire)
    }

    /// True if `commit` is the head of `branch` or one of its ancestors.
    pub fn branch_contains_commit(&self, branch: &str, commit: CommitId) -> Result<bool> {
        let dag = self.shared.dag.read().unwrap();
        let mut stack = vec![dag.branch(branch)?.head];
        let mut seen = HashSet::new();
        while let Some(cid) = stack.pop() {
            if cid == commit {
                return Ok(true);
            }
            // Parents always have lower ids, so nothing below `commit` can lead back to it.
            if cid < commit || !seen.insert(cid) {
                continue;
            }
            let node = dag.commit(cid)?;
            stack.extend(node.parent);
            stack.extend(node.second_parent);
        }
        Ok(false)
    }

    pub fn all_commits(&self) -> Vec<CommitNode> {
        self.shared
            .dag
            .read()
            .unwrap()
            .commits
            .values()
            .cloned()
            .collect()
    }

    pub fn branch_head(&self, branch: &str) -> Result<CommitId> {
        Ok(self.shared.dag.read().unwrap().branch(branch)?.head)
    }

    pub fn checkpoint(&self) -> Result<()> {
        let mut ws = self.shared.write_state.lock().unwrap();
        self.shared.checkpoint_locked(&mut ws)
    }

    pub fn gc_pages(&self, prune_unreachable_commits: bool) -> Result<usize> {
        let mut ws = self.shared.write_state.lock().unwrap();
        self.shared
            .gc_pages_locked(&mut ws, prune_unreachable_commits)
    }

    pub fn stats(&self) -> StoreStats {
        let dag = self.shared.dag.read().unwrap();
        let ws = self.shared.write_state.lock().unwrap();
        let (hits, misses, cached) = self.shared.cache.stats();
        StoreStats {
            branches: dag.branches.len(),
            snapshots: dag.snapshots.len(),
            commits: dag.commits.len(),
            next_page_id: ws.superblock.next_page_id,
            free_pages: dag.free_pages.len(),
            dirty_pages: self.shared.cache.dirty_count(),
            cache_hits: hits,
            cache_misses: misses,
            cached_pages: cached,
            wal_bytes: ws.wal.write_offset(),
            wal_lsn: ws.wal.current_lsn(),
            checkpoint_generation: ws.superblock.generation,
        }
    }
}

/// Compute the exclusive upper bound for a prefix scan.
pub fn next_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for i in (0..end.len()).rev() {
        if end[i] < 0xFF {
            end[i] += 1;
            end.truncate(i + 1);
            return Some(end);
        }
    }
    None
}
