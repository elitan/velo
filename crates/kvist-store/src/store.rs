use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};

use crate::btree::{
    BTreeCursor, DiffEntry, DiffStats, MergeConflict, PageAlloc, btree_bulk_put_sorted,
    btree_collect_range_subtrees, btree_delete, btree_diff, btree_for_each_range, btree_get,
    btree_get_with, btree_put, btree_range_limit, btree_three_way_merge, collect_reachable_pages,
    read_meta_blob,
};
use crate::cache::{FxBuildHasher, FxHashMap, PageCache};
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
            cache_pages: 65_536, // 256 MB default page cache
            sync_wal_on_commit: true,
            auto_checkpoint_wal_bytes: 128 * 1024 * 1024, // 128 MB WAL auto-checkpoint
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
    free_pages: Vec<PageId>,
}

const ROW_LOCK_SHARDS: usize = 64;

/// Inline-capable row lock key: zero heap allocations for keys <= 32 bytes (covers `main\0` + 14B PK!).
#[derive(Clone, PartialEq, Eq)]
enum LockKey {
    Inline { len: u8, buf: [u8; 32] },
    Heap(Vec<u8>),
}

impl LockKey {
    #[inline]
    fn from_branch_key(branch: &str, key: &[u8]) -> Self {
        let total = branch.len() + 1 + key.len();
        if total <= 32 {
            let mut buf = [0u8; 32];
            buf[..branch.len()].copy_from_slice(branch.as_bytes());
            buf[branch.len()] = 0;
            buf[branch.len() + 1..total].copy_from_slice(key);
            LockKey::Inline {
                len: total as u8,
                buf,
            }
        } else {
            let mut lk = Vec::with_capacity(total);
            lk.extend_from_slice(branch.as_bytes());
            lk.push(0);
            lk.extend_from_slice(key);
            LockKey::Heap(lk)
        }
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            LockKey::Inline { len, buf } => &buf[..*len as usize],
            LockKey::Heap(v) => v.as_slice(),
        }
    }
}

impl Hash for LockKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write(self.as_bytes());
    }
}

static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

enum LockWaiter {
    Sync(Arc<Condvar>),
    Async { id: u64, waker: Waker },
}

struct LockEntry {
    locked: bool,
    waiters: VecDeque<LockWaiter>,
}

#[repr(align(64))]
struct RowLockShard(Mutex<FxHashMap<LockKey, LockEntry>>);

/// 64-shard per-key FIFO row lock table supporting BOTH synchronous (`lock`) and zero-blocking
/// async (`lock_async` via `std::task::Waker`) waiters with single-waiter FIFO wakeup!
struct RowLockTable {
    shards: [RowLockShard; ROW_LOCK_SHARDS],
}

impl RowLockTable {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                RowLockShard(Mutex::new(FxHashMap::with_hasher(FxBuildHasher)))
            }),
        }
    }

    #[inline]
    fn shard_idx(key: &LockKey) -> usize {
        (FxBuildHasher.hash_one(key) as usize) & (ROW_LOCK_SHARDS - 1)
    }

    #[inline]
    fn try_lock(self: &Arc<Self>, lock_key: LockKey) -> Option<RowLockGuard> {
        let idx = Self::shard_idx(&lock_key);
        let mut map = self.shards[idx].0.lock();
        if let Some(entry) = map.get_mut(&lock_key) {
            if entry.locked {
                return None;
            }
            entry.locked = true;
            return Some(RowLockGuard {
                table: Arc::clone(self),
                shard: idx,
                key: lock_key,
            });
        }
        map.insert(
            lock_key.clone(),
            LockEntry {
                locked: true,
                waiters: VecDeque::new(),
            },
        );
        Some(RowLockGuard {
            table: Arc::clone(self),
            shard: idx,
            key: lock_key,
        })
    }

    fn lock(self: &Arc<Self>, lock_key: LockKey) -> Result<RowLockGuard> {
        let idx = Self::shard_idx(&lock_key);
        let mut map = self.shards[idx].0.lock();
        if !map.contains_key(&lock_key) {
            map.insert(
                lock_key.clone(),
                LockEntry {
                    locked: true,
                    waiters: VecDeque::new(),
                },
            );
            return Ok(RowLockGuard {
                table: Arc::clone(self),
                shard: idx,
                key: lock_key,
            });
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let cond = Arc::new(Condvar::new());
        {
            let entry = map.get_mut(&lock_key).unwrap();
            if !entry.locked {
                entry.locked = true;
                return Ok(RowLockGuard {
                    table: Arc::clone(self),
                    shard: idx,
                    key: lock_key,
                });
            }
            entry.waiters.push_back(LockWaiter::Sync(Arc::clone(&cond)));
        }

        loop {
            let res = cond.wait_until(&mut map, deadline);
            if let Some(entry) = map.get_mut(&lock_key) {
                if !entry.locked {
                    entry.locked = true;
                    return Ok(RowLockGuard {
                        table: Arc::clone(self),
                        shard: idx,
                        key: lock_key,
                    });
                }
                if res.timed_out() {
                    entry
                        .waiters
                        .retain(|w| !matches!(w, LockWaiter::Sync(c) if Arc::ptr_eq(c, &cond)));
                    if !entry.locked && entry.waiters.is_empty() {
                        map.remove(&lock_key);
                    }
                    return Err(StoreError::Deadlock);
                }
                // Spurious wake or lost race to another acquirer: re-enqueue our condvar
                if !entry
                    .waiters
                    .iter()
                    .any(|w| matches!(w, LockWaiter::Sync(c) if Arc::ptr_eq(c, &cond)))
                {
                    entry.waiters.push_back(LockWaiter::Sync(Arc::clone(&cond)));
                }
            } else {
                map.insert(
                    lock_key.clone(),
                    LockEntry {
                        locked: true,
                        waiters: VecDeque::new(),
                    },
                );
                return Ok(RowLockGuard {
                    table: Arc::clone(self),
                    shard: idx,
                    key: lock_key,
                });
            }
        }
    }

    fn lock_async(self: &Arc<Self>, lock_key: LockKey) -> RowLockFuture {
        let shard = Self::shard_idx(&lock_key);
        RowLockFuture {
            table: Arc::clone(self),
            shard,
            key: lock_key,
            waiter_id: NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed),
            registered: false,
            acquired: false,
        }
    }

    fn wake_next_locked(map: &mut FxHashMap<LockKey, LockEntry>, key: &LockKey) -> Option<Waker> {
        if let Some(entry) = map.get_mut(key) {
            if let Some(w) = entry.waiters.pop_front() {
                match w {
                    LockWaiter::Sync(cv) => {
                        cv.notify_one();
                        return None;
                    }
                    LockWaiter::Async { waker, .. } => {
                        return Some(waker);
                    }
                }
            }
            if !entry.locked {
                map.remove(key);
            }
        }
        None
    }
}

/// Cancellation-safe `std::future::Future` for acquiring a per-row exclusive lock without blocking
/// any Tokio worker thread!
pub struct RowLockFuture {
    table: Arc<RowLockTable>,
    shard: usize,
    key: LockKey,
    waiter_id: u64,
    registered: bool,
    acquired: bool,
}

impl Future for RowLockFuture {
    type Output = Result<RowLockGuard>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut map = this.table.shards[this.shard].0.lock();
        if let Some(entry) = map.get_mut(&this.key) {
            if !entry.locked {
                entry.locked = true;
                if this.registered {
                    entry.waiters.retain(
                        |w| !matches!(w, LockWaiter::Async { id, .. } if *id == this.waiter_id),
                    );
                    this.registered = false;
                }
                this.acquired = true;
                return Poll::Ready(Ok(RowLockGuard {
                    table: Arc::clone(&this.table),
                    shard: this.shard,
                    key: this.key.clone(),
                }));
            }
            // Still locked: update or push our waker
            let mut found = false;
            for w in &mut entry.waiters {
                if let LockWaiter::Async { id, waker } = w
                    && *id == this.waiter_id
                {
                    if !waker.will_wake(cx.waker()) {
                        *waker = cx.waker().clone();
                    }
                    found = true;
                    break;
                }
            }
            if !found {
                entry.waiters.push_back(LockWaiter::Async {
                    id: this.waiter_id,
                    waker: cx.waker().clone(),
                });
            }
            this.registered = true;
            return Poll::Pending;
        }
        map.insert(
            this.key.clone(),
            LockEntry {
                locked: true,
                waiters: VecDeque::new(),
            },
        );
        this.acquired = true;
        Poll::Ready(Ok(RowLockGuard {
            table: Arc::clone(&this.table),
            shard: this.shard,
            key: this.key.clone(),
        }))
    }
}

impl Drop for RowLockFuture {
    fn drop(&mut self) {
        if !self.acquired && self.registered {
            let wake = {
                let mut map = self.table.shards[self.shard].0.lock();
                if let Some(entry) = map.get_mut(&self.key) {
                    entry.waiters.retain(
                        |w| !matches!(w, LockWaiter::Async { id, .. } if *id == self.waiter_id),
                    );
                    if !entry.locked {
                        RowLockTable::wake_next_locked(&mut map, &self.key)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(w) = wake {
                w.wake();
            }
        }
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
    /// Fast-path count of active transaction-scoped advisory locks so OLTP commits avoid locking `state`.
    active_xact_locks: AtomicU64,
}

impl AdvisoryLockTable {
    fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            cvar: Condvar::new(),
            active_xact_locks: AtomicU64::new(0),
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
        let mut map = self.state.lock();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match map.get_mut(&lk) {
                None => {
                    let counts = if is_xact {
                        self.active_xact_locks.fetch_add(1, Ordering::Release);
                        (0, 1)
                    } else {
                        (1, 0)
                    };
                    map.insert(lk, (owner, counts.0, counts.1));
                    return Ok(());
                }
                Some((cur_owner, sess_cnt, xact_cnt)) if *cur_owner == owner => {
                    if is_xact {
                        if *xact_cnt == 0 {
                            self.active_xact_locks.fetch_add(1, Ordering::Release);
                        }
                        *xact_cnt = xact_cnt.saturating_add(1);
                    } else {
                        *sess_cnt = sess_cnt.saturating_add(1);
                    }
                    return Ok(());
                }
                Some(_) => {
                    if Instant::now() >= deadline {
                        return Err(StoreError::Deadlock);
                    }
                    let timeout_res = self.cvar.wait_until(&mut map, deadline);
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
        let mut map = self.state.lock();
        match map.get_mut(&lk) {
            None => {
                let counts = if is_xact {
                    self.active_xact_locks.fetch_add(1, Ordering::Release);
                    (0, 1)
                } else {
                    (1, 0)
                };
                map.insert(lk, (owner, counts.0, counts.1));
                true
            }
            Some((cur_owner, sess_cnt, xact_cnt)) if *cur_owner == owner => {
                if is_xact {
                    if *xact_cnt == 0 {
                        self.active_xact_locks.fetch_add(1, Ordering::Release);
                    }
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
        let mut map = self.state.lock();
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
        let mut map = self.state.lock();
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
        if self.active_xact_locks.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut map = self.state.lock();
        let mut freed = false;
        let mut released_xact = 0u64;
        map.retain(|_, (cur_owner, sess_cnt, xact_cnt)| {
            if *cur_owner == owner && *xact_cnt > 0 {
                *xact_cnt = 0;
                released_xact += 1;
                if *sess_cnt == 0 {
                    freed = true;
                    return false;
                }
            }
            true
        });
        if released_xact > 0 {
            self.active_xact_locks
                .fetch_sub(released_xact, Ordering::Release);
        }
        if freed {
            self.cvar.notify_all();
        }
    }

    fn unlock_everything(&self, owner: u64) {
        let mut map = self.state.lock();
        let before = map.len();
        let mut released_xact = 0u64;
        map.retain(|_, (cur_owner, _, xact_cnt)| {
            if *cur_owner == owner {
                if *xact_cnt > 0 {
                    released_xact += 1;
                }
                return false;
            }
            true
        });
        if released_xact > 0 {
            self.active_xact_locks
                .fetch_sub(released_xact, Ordering::Release);
        }
        if map.len() != before {
            self.cvar.notify_all();
        }
    }
}

/// RAII exclusive per-row lock held by a `READ COMMITTED` transaction until `COMMIT`/`ROLLBACK`.
pub struct RowLockGuard {
    table: Arc<RowLockTable>,
    shard: usize,
    key: LockKey,
}

impl Drop for RowLockGuard {
    #[inline]
    fn drop(&mut self) {
        let wake = {
            let mut map = self.table.shards[self.shard].0.lock();
            if let Some(entry) = map.get_mut(&self.key) {
                entry.locked = false;
                RowLockTable::wake_next_locked(&mut map, &self.key)
            } else {
                None
            }
        };
        if let Some(w) = wake {
            w.wake();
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
    pinned_readers: Mutex<FxHashMap<CommitId, usize>>,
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
        // Fast path for CommitBatch / CommitMergeBatch: perform the entire CoW B+Tree mutation
        // WITHOUT holding `self.dag.write()`, so parallel MVCC readers never stall on writers!
        match op {
            WalOp::CommitBatch {
                branch,
                ops,
                timestamp_ms,
                message,
            } => {
                let (head, base_root) = {
                    let dag = self.dag.read();
                    let head = dag.branch(branch)?.head;
                    let base_root = dag.commit(head)?.root_page;
                    (head, base_root)
                };
                let tx_id = ws.next_tx_id;
                ws.next_tx_id += 1;

                let mut root = base_root;
                let mut alloc = PageAlloc::new(
                    &*self.data_io,
                    &self.cache,
                    &mut ws.superblock.next_page_id,
                    &mut ws.free_pages,
                    tx_id,
                );
                alloc.skip_hashes = true;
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
                let cid = {
                    let mut dag = self.dag.write();
                    let cid =
                        dag.add_commit(Some(head), None, root, *timestamp_ms, message.clone());
                    dag.branches.get_mut(branch).unwrap().head = cid;
                    if branch == "main" {
                        self.main_root_page.store(root, Ordering::Release);
                    }
                    cid
                };
                ws.superblock.commit_seq = cid.0;
                return Ok(Some(cid));
            }
            WalOp::CommitMergeBatch {
                branch,
                second_parent,
                ops,
                timestamp_ms,
                message,
            } => {
                let (head, base_root) = {
                    let dag = self.dag.read();
                    let head = dag.branch(branch)?.head;
                    let base_root = dag.commit(head)?.root_page;
                    (head, base_root)
                };
                let tx_id = ws.next_tx_id;
                ws.next_tx_id += 1;

                let mut root = base_root;
                let mut alloc = PageAlloc::new(
                    &*self.data_io,
                    &self.cache,
                    &mut ws.superblock.next_page_id,
                    &mut ws.free_pages,
                    tx_id,
                );
                alloc.skip_hashes = true;
                let mut touched_cat = false;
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
                alloc.finish_batch(root)?;
                if touched_cat {
                    self.catalog_version.fetch_add(1, Ordering::Release);
                }
                let cid = {
                    let mut dag = self.dag.write();
                    let cid = dag.add_commit(
                        Some(head),
                        Some(*second_parent),
                        root,
                        *timestamp_ms,
                        message.clone(),
                    );
                    dag.branches.get_mut(branch).unwrap().head = cid;
                    if branch == "main" {
                        self.main_root_page.store(root, Ordering::Release);
                    }
                    cid
                };
                ws.superblock.commit_seq = cid.0;
                return Ok(Some(cid));
            }
            _ => {}
        }

        let mut dag = self.dag.write();
        let res = match op {
            WalOp::CommitBatch { .. } | WalOp::CommitMergeBatch { .. } => unreachable!(),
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
                    &mut ws.free_pages,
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
            let mut dag = self.dag.write();
            dag.free_pages.clone_from(&ws.free_pages);
            let bytes = dag.encode();
            let mut alloc = PageAlloc::new(
                &*self.data_io,
                &self.cache,
                &mut ws.superblock.next_page_id,
                &mut ws.free_pages,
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
            let pr = self.pinned_readers.lock();
            pr.iter()
                .filter_map(|(&cid, &cnt)| if cnt > 0 { Some(cid) } else { None })
                .collect()
        };

        let (roots, existing_free) = {
            let mut dag = self.dag.write();
            if prune_unreachable_commits {
                let live_commits = dag.reachable_commits(&pinned);
                dag.commits
                    .retain(|id, _| live_commits.contains(&CommitId(*id)));
            }
            let roots: Vec<PageId> = dag.commits.values().map(|c| c.root_page).collect();
            let existing: HashSet<PageId> = ws.free_pages.iter().copied().collect();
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
            // Remove freed pages from PageCache FIRST, then bump `gc_epoch` BEFORE pushing to
            // `free_pages` so no reader can install a freed page stamped with the new epoch!
            for &pid in &newly_freed {
                self.cache.remove(pid);
            }
            self.cache.bump_gc_epoch();
            for pid in newly_freed {
                ws.free_pages.push(pid);
            }
            self.checkpoint_locked(ws)?;
        }
        Ok(reclaimed)
    }
}

/// Pipelined WAL `pwrite` + `fsync` group-commit coordinator for Early Lock Release (ELR)!
/// Multiple writers encode WAL frames into `pending_bytes` (zero syscalls under `write_state`),
/// release row locks immediately, and let ONE dedicated flusher thread coalesce all pending
/// frames into ONE `pwrite` + ONE `fsync`, waking both sync (`Condvar`) and async (`Waker`) callers!
struct FsyncState {
    written_lsn: u64,
    synced_lsn: u64,
    /// Monotonic WAL generation bumped on every checkpoint truncation (resets prealloc & retry buf).
    wal_gen: u64,
    /// Monotonic wakeup counter bumped on every new commit so errors never cause a 100% CPU busy-spin.
    wake_seq: u64,
    /// File offset where `pending_bytes[0]` should be written.
    pending_start_offset: u64,
    pending_bytes: Vec<u8>,
    /// Last WAL I/O error and the LSN at which it occurred (stale errors never fail newer healthy commits).
    last_error: Option<String>,
    error_lsn: u64,
    /// Deduplicated async waiters `(waiter_id, target_lsn, waker)`.
    async_waiters: Vec<(u64, u64, Waker)>,
    /// Highest LSN of a `WalSyncFuture` that was dropped before completion while listeners were active.
    orphaned_notify_lsn: u64,
    flusher_started: bool,
    shutdown: bool,
}

struct FsyncInner {
    state: Mutex<FsyncState>,
    /// Signaled by writers when new pending bytes arrive (wakes the flusher thread).
    flusher_cv: Condvar,
    /// Signaled by the flusher thread when `synced_lsn` or `last_error` updates (wakes sync callers).
    synced_cv: Condvar,
    /// Serializes `wal_io` writes/syncs between the background flusher and `checkpoint_locked`.
    wal_io_lock: Mutex<()>,
}

/// Owner handle held ONLY by `KvistStore` (never by the background flusher thread!) so dropping
/// the last `KvistStore` reliably signals shutdown and joins the flusher thread with zero leaks!
struct FsyncOwner {
    inner: Arc<FsyncInner>,
    flusher_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl FsyncOwner {
    fn new(init_lsn: u64, init_offset: u64) -> Self {
        Self {
            inner: Arc::new(FsyncInner {
                state: Mutex::new(FsyncState {
                    written_lsn: init_lsn,
                    synced_lsn: init_lsn,
                    wal_gen: 0,
                    wake_seq: 0,
                    pending_start_offset: init_offset,
                    pending_bytes: Vec::with_capacity(16 * 1024),
                    last_error: None,
                    error_lsn: 0,
                    async_waiters: Vec::new(),
                    orphaned_notify_lsn: 0,
                    flusher_started: false,
                    shutdown: false,
                }),
                flusher_cv: Condvar::new(),
                synced_cv: Condvar::new(),
                wal_io_lock: Mutex::new(()),
            }),
            flusher_handle: Mutex::new(None),
        }
    }

    fn reset_after_checkpoint(&self, lsn: u64) {
        let mut to_wake = Vec::new();
        {
            let mut fs = self.inner.state.lock();
            fs.wal_gen = fs.wal_gen.wrapping_add(1);
            fs.wake_seq = fs.wake_seq.wrapping_add(1);
            fs.pending_bytes.clear();
            fs.pending_start_offset = 0;
            fs.last_error = None;
            fs.error_lsn = 0;
            if lsn > fs.synced_lsn {
                fs.synced_lsn = lsn;
            }
            for (_, _, w) in fs.async_waiters.drain(..) {
                to_wake.push(w);
            }
            self.inner.synced_cv.notify_all();
            self.inner.flusher_cv.notify_one();
        }
        for w in to_wake {
            w.wake();
        }
    }

    fn ensure_flusher_started(
        self: &Arc<Self>,
        wal_io: &Arc<dyn StorageIo>,
        shared_weak: Weak<StoreShared>,
    ) {
        let mut st = self.inner.state.lock();
        if st.flusher_started {
            return;
        }
        st.flusher_started = true;
        drop(st);

        let inner = Arc::clone(&self.inner);
        let owner_weak = Arc::downgrade(self);
        let io = Arc::clone(wal_io);
        let handle = std::thread::Builder::new()
            .name("kvist-wal-flush".into())
            .spawn(move || {
                // Retained unwritten bytes on transient write/sync error so we NEVER leave holes
                // or advance `synced_lsn` over unwritten WAL frames!
                let mut retry_buf: Vec<u8> = Vec::with_capacity(16 * 1024);
                let mut retry_start_off: u64 = 0;
                let mut retry_wal_gen: u64 = 0;
                let mut prealloc_len: u64 = 0;
                let mut prealloc_wal_gen: u64 = 0;
                let mut last_seen_wake_seq: u64 = 0;
                const PREALLOC_CHUNK: u64 = 8 * 1024 * 1024;

                loop {
                    let (target_lsn, start_off, batch_wal_gen, has_work) = {
                        let mut st = inner.state.lock();
                        while st.wake_seq == last_seen_wake_seq && !st.shutdown {
                            inner.flusher_cv.wait(&mut st);
                        }
                        if st.shutdown && st.pending_bytes.is_empty() && retry_buf.is_empty() {
                            return;
                        }
                        last_seen_wake_seq = st.wake_seq;

                        // If a checkpoint truncated the WAL, drop any obsolete retry buffer and reset prealloc!
                        if st.wal_gen != prealloc_wal_gen {
                            prealloc_len = 0;
                            prealloc_wal_gen = st.wal_gen;
                        }
                        if !retry_buf.is_empty() && st.wal_gen != retry_wal_gen {
                            retry_buf.clear();
                        }

                        if st.pending_bytes.is_empty()
                            && retry_buf.is_empty()
                            && st.written_lsn <= st.synced_lsn
                        {
                            if st.shutdown {
                                return;
                            }
                            continue;
                        }

                        let off = if !retry_buf.is_empty() {
                            // Append any newly staged contiguous frames onto the retained failed buffer!
                            if !st.pending_bytes.is_empty() {
                                retry_buf.extend_from_slice(&st.pending_bytes);
                                st.pending_start_offset += st.pending_bytes.len() as u64;
                                st.pending_bytes.clear();
                            }
                            retry_start_off
                        } else {
                            let o = st.pending_start_offset;
                            std::mem::swap(&mut retry_buf, &mut st.pending_bytes);
                            st.pending_start_offset = o + retry_buf.len() as u64;
                            retry_start_off = o;
                            retry_wal_gen = st.wal_gen;
                            o
                        };

                        (st.written_lsn, off, st.wal_gen, !retry_buf.is_empty())
                    };

                    let res: Result<()> = {
                        let _io_guard = inner.wal_io_lock.lock();
                        let (already_synced, cur_gen) = {
                            let st = inner.state.lock();
                            (st.synced_lsn >= target_lsn, st.wal_gen)
                        };
                        if already_synced || cur_gen != batch_wal_gen {
                            prealloc_len = 0;
                            prealloc_wal_gen = cur_gen;
                            retry_buf.clear();
                            Ok(())
                        } else if has_work {
                            let end_off = start_off + retry_buf.len() as u64;
                            if end_off > prealloc_len {
                                let target = end_off.div_ceil(PREALLOC_CHUNK) * PREALLOC_CHUNK;
                                let _ = io.preallocate(target);
                                prealloc_len = target;
                            }
                            match io.write_at(start_off, &retry_buf).and_then(|()| io.sync()) {
                                Ok(()) => {
                                    retry_buf.clear();
                                    Ok(())
                                }
                                Err(e) => {
                                    // Keep `retry_buf` & `retry_start_off` intact so unwritten frames
                                    // are NEVER dropped and `synced_lsn` NEVER advances past them!
                                    Err(e)
                                }
                            }
                        } else {
                            io.sync()
                        }
                    };

                    let mut to_wake: Vec<Waker> = Vec::new();
                    let orphan_drain: Option<(u64, bool)> = {
                        let mut st = inner.state.lock();
                        let had_err = match res {
                            Ok(()) => {
                                st.last_error = None;
                                st.error_lsn = 0;
                                if target_lsn > st.synced_lsn {
                                    st.synced_lsn = target_lsn;
                                }
                                false
                            }
                            Err(e) => {
                                st.last_error = Some(e.to_string());
                                if target_lsn > st.error_lsn {
                                    st.error_lsn = target_lsn;
                                }
                                true
                            }
                        };
                        let synced = st.synced_lsn;
                        let err_lsn = st.error_lsn;
                        let mut i = 0;
                        while i < st.async_waiters.len() {
                            let w_lsn = st.async_waiters[i].1;
                            if w_lsn <= synced || (had_err && w_lsn <= err_lsn) {
                                to_wake.push(st.async_waiters.swap_remove(i).2);
                            } else {
                                i += 1;
                            }
                        }
                        let orphan = if st.orphaned_notify_lsn > 0 {
                            if had_err && err_lsn >= st.orphaned_notify_lsn {
                                st.orphaned_notify_lsn = 0;
                                Some((target_lsn, true))
                            } else if synced >= st.orphaned_notify_lsn {
                                st.orphaned_notify_lsn = 0;
                                Some((synced, false))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        inner.synced_cv.notify_all();
                        orphan
                    };
                    for w in to_wake {
                        w.wake();
                    }

                    // Only when a `WalSyncFuture` was cancelled/dropped before completion, dispatch
                    // its durable notifications off the flusher thread so reentrant listeners can
                    // never deadlock `kvist-wal-flush`!
                    if let Some((drain_lsn, force_resync)) = orphan_drain
                        && let (Some(shared), Some(owner)) =
                            (shared_weak.upgrade(), owner_weak.upgrade())
                    {
                        let tmp_store = KvistStore {
                            shared,
                            fsync_coord: owner,
                        };
                        let _ = std::thread::Builder::new()
                            .name("kvist-notify-orphan".into())
                            .spawn(move || {
                                tmp_store.drain_pending_notifies(drain_lsn, force_resync);
                            });
                    }
                }
            })
            .expect("spawn kvist-wal-flush thread");
        *self.flusher_handle.lock() = Some(handle);
    }
}

impl Drop for FsyncOwner {
    fn drop(&mut self) {
        {
            let mut st = self.inner.state.lock();
            st.shutdown = true;
            st.wake_seq = st.wake_seq.wrapping_add(1);
            self.inner.flusher_cv.notify_all();
        }
        if let Some(h) = self.flusher_handle.lock().take()
            && h.thread().id() != std::thread::current().id()
        {
            let _ = h.join();
        }
    }
}

/// Zero-blocking, cancellation-safe `std::future::Future` waiting for a specific WAL LSN to become durable.
pub struct WalSyncFuture {
    store: KvistStore,
    target_lsn: u64,
    cid: Option<CommitId>,
    has_listeners: bool,
    waiter_id: u64,
    registered: bool,
    dispatched: bool,
}

impl Future for WalSyncFuture {
    type Output = Result<CommitId>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let res = {
            let mut st = this.store.fsync_coord.inner.state.lock();
            if st.synced_lsn >= this.target_lsn {
                if this.registered {
                    st.async_waiters.retain(|(id, _, _)| *id != this.waiter_id);
                    this.registered = false;
                }
                Some(Ok(this.cid.unwrap()))
            } else if st.error_lsn >= this.target_lsn
                && let Some(err) = st.last_error.clone()
            {
                if this.registered {
                    st.async_waiters.retain(|(id, _, _)| *id != this.waiter_id);
                    this.registered = false;
                }
                Some(Err(err))
            } else {
                let mut found = false;
                for (id, _, waker) in &mut st.async_waiters {
                    if *id == this.waiter_id {
                        if !waker.will_wake(cx.waker()) {
                            *waker = cx.waker().clone();
                        }
                        found = true;
                        break;
                    }
                }
                if !found {
                    st.async_waiters
                        .push((this.waiter_id, this.target_lsn, cx.waker().clone()));
                }
                this.registered = true;
                None
            }
        };
        match res {
            Some(Ok(cid)) => {
                this.dispatched = true;
                if this.has_listeners {
                    this.store.drain_pending_notifies(this.target_lsn, false);
                }
                Poll::Ready(Ok(cid))
            }
            Some(Err(msg)) => {
                this.dispatched = true;
                if this.has_listeners {
                    this.store.drain_pending_notifies(this.target_lsn, true);
                }
                Poll::Ready(Err(StoreError::Io(std::io::Error::other(msg))))
            }
            None => Poll::Pending,
        }
    }
}

impl Drop for WalSyncFuture {
    fn drop(&mut self) {
        let immediate_drain = {
            let mut st = self.store.fsync_coord.inner.state.lock();
            if self.registered {
                st.async_waiters.retain(|(id, _, _)| *id != self.waiter_id);
            }
            if self.has_listeners && !self.dispatched {
                if st.synced_lsn >= self.target_lsn {
                    Some(false)
                } else if st.error_lsn >= self.target_lsn && st.last_error.is_some() {
                    Some(true)
                } else {
                    st.orphaned_notify_lsn = st.orphaned_notify_lsn.max(self.target_lsn);
                    None
                }
            } else {
                None
            }
        };
        if let Some(force_resync) = immediate_drain {
            self.store
                .drain_pending_notifies(self.target_lsn, force_resync);
        }
    }
}

/// High-concurrency, crash-safe Copy-on-Write branching key-value storage engine.
/// Parallel MVCC readers never block each other or writers; concurrent writers coalesce
/// through a pipelined WAL `pwrite` + `fsync` group-commit flusher with Early Lock Release!
#[derive(Clone)]
pub struct KvistStore {
    shared: Arc<StoreShared>,
    fsync_coord: Arc<FsyncOwner>,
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
        let mut pr = self.shared.pinned_readers.lock();
        if let Some(cnt) = pr.get_mut(&self.commit_id) {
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
        let free_pages = std::mem::take(&mut dag.free_pages);
        let ws = WriteState {
            superblock,
            wal,
            next_tx_id: 1,
            current_meta_page,
            free_pages,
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
            pinned_readers: Mutex::new(FxHashMap::with_hasher(FxBuildHasher)),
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
            let mut guard = shared.write_state.lock();
            for rec in wal_records {
                if rec.lsn > ckpt_lsn {
                    shared.apply_op_locked(&mut guard, &rec.op, false)?;
                }
            }
            if is_brand_new {
                shared.checkpoint_locked(&mut guard)?;
            }
        }

        let (init_synced, init_off) = {
            let ws = shared.write_state.lock();
            (ws.wal.current_lsn(), ws.wal.write_offset())
        };
        Ok(Self {
            shared,
            fsync_coord: Arc::new(FsyncOwner::new(init_synced, init_off)),
        })
    }

    /// Stage an op into the CoW B+Tree + WAL buffer, invoke `on_applied` (Early Lock Release!),
    /// and return `(cid, my_lsn, need_sync, has_listeners)`.
    ///
    /// `expect_branch` makes the op fail unless that branch still has that id.
    fn stage_wal_op_elr<F>(
        &self,
        op: WalOp,
        expect_branch: Option<(String, u64)>,
        on_applied: F,
    ) -> Result<(Option<CommitId>, u64, bool, bool)>
    where
        F: FnOnce(),
    {
        let has_simple_listeners = self.shared.has_commit_listeners.load(Ordering::Acquire);
        let has_event_listeners = self
            .shared
            .has_commit_event_listeners
            .load(Ordering::Acquire);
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

        let sync = self.shared.config.sync_wal_on_commit;
        let (cid, my_lsn, need_sync) = {
            let mut ws = self.shared.write_state.lock();
            if let Some((name, id)) = expect_branch
                && self.branch_id(&name) != Some(id)
            {
                return Err(StoreError::BranchNotFound(name));
            }
            let cid = self.shared.apply_op_locked(&mut ws, &op, true)?;
            let (lsn, did_ckpt) = if sync {
                let lsn = {
                    let mut fs = self.fsync_coord.inner.state.lock();
                    let was_empty = fs.pending_bytes.is_empty();
                    let (lsn, start_off) = ws.wal.encode_op_into(&op, &mut fs.pending_bytes);
                    if was_empty {
                        fs.pending_start_offset = start_off;
                    }
                    if lsn > fs.written_lsn {
                        fs.written_lsn = lsn;
                    }
                    fs.wake_seq = fs.wake_seq.wrapping_add(1);
                    lsn
                };
                // Enqueue durable notification under `write_state` so LSN ordering is exact!
                if let (
                    Some((branch, timestamp_ms, written_keys, full_branch_invalidation)),
                    Some(new_cid),
                ) = (notify_meta, cid)
                {
                    self.shared.pending_notifies.lock().insert(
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
                let did_ckpt = if self.shared.config.auto_checkpoint_wal_bytes > 0
                    && ws.wal.write_offset() >= self.shared.config.auto_checkpoint_wal_bytes
                {
                    let _io_guard = self.fsync_coord.inner.wal_io_lock.lock();
                    self.shared.checkpoint_locked(&mut ws)?;
                    self.fsync_coord.reset_after_checkpoint(lsn);
                    true
                } else {
                    false
                };
                (lsn, did_ckpt)
            } else {
                let lsn = ws.wal.append_batch(&*self.shared.wal_io, &[op], false)?;
                let _ = self.shared.maybe_auto_checkpoint(&mut ws)?;
                if let (
                    Some((branch, timestamp_ms, written_keys, full_branch_invalidation)),
                    Some(new_cid),
                ) = (notify_meta, cid)
                {
                    self.shared.pending_notifies.lock().insert(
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
                (lsn, true)
            };
            (cid, lsn, sync && !did_ckpt)
        };

        // Early Lock Release: op is applied & WAL-buffered at `my_lsn`, so waiting writers
        // can immediately read our version and append at `LSN > my_lsn` while the flusher fsyncs!
        on_applied();

        if need_sync {
            self.fsync_coord
                .ensure_flusher_started(&self.shared.wal_io, Arc::downgrade(&self.shared));
            self.fsync_coord.inner.flusher_cv.notify_one();
        }

        Ok((
            cid,
            my_lsn,
            need_sync,
            has_simple_listeners || has_event_listeners,
        ))
    }

    /// Two-phase Pipelined WAL Group Commit with Early Lock Release (ELR) — synchronous wait.
    fn execute_wal_op_elr<F>(
        &self,
        op: WalOp,
        expect_branch: Option<(String, u64)>,
        on_applied: F,
    ) -> Result<Option<CommitId>>
    where
        F: FnOnce(),
    {
        let (cid, my_lsn, need_sync, has_listeners) =
            self.stage_wal_op_elr(op, expect_branch, on_applied)?;
        if need_sync {
            let mut fs = self.fsync_coord.inner.state.lock();
            while fs.synced_lsn < my_lsn {
                if fs.error_lsn >= my_lsn
                    && let Some(ref err) = fs.last_error
                {
                    let msg = err.clone();
                    drop(fs);
                    if has_listeners {
                        self.drain_pending_notifies(my_lsn, true);
                    }
                    return Err(StoreError::Io(std::io::Error::other(msg)));
                }
                self.fsync_coord.inner.synced_cv.wait(&mut fs);
            }
        }
        // Fire reactive commit listeners AFTER the durable WAL fsync barrier in strict LSN order!
        if has_listeners {
            self.drain_pending_notifies(my_lsn, false);
        }
        Ok(cid)
    }

    fn drain_pending_notifies(&self, up_to_lsn: u64, force_resync: bool) {
        let ready: Vec<PendingNotify> = {
            let _dispatch_guard = self.shared.notify_dispatch_lock.lock();
            let mut map = self.shared.pending_notifies.lock();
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

        // Snapshot listener Arcs outside locks so reentrant commits inside callbacks never deadlock!
        let simple_listeners = if has_simple {
            self.shared.commit_listeners.read().clone()
        } else {
            Vec::new()
        };
        let (ev_listeners, store_listeners) = if has_ev {
            (
                self.shared.commit_event_listeners.read().clone(),
                self.shared.commit_store_event_listeners.read().clone(),
            )
        } else {
            (Vec::new(), Vec::new())
        };

        for item in ready {
            for cb in &simple_listeners {
                cb(&item.branch, item.commit_id);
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
                for cb in &ev_listeners {
                    cb(&ev);
                }
                for cb in &store_listeners {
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
            let dag = self.shared.dag.read();
            let head = dag.branch(branch)?.head;
            let root = dag.commit(head)?.root_page;
            (head, root)
        };
        *self.shared.pinned_readers.lock().entry(head).or_insert(0) += 1;
        Ok(ReadSnapshot {
            shared: Arc::clone(&self.shared),
            commit_id: head,
            root_page,
        })
    }

    pub fn read_commit(&self, commit: CommitId) -> Result<ReadSnapshot> {
        let root_page = {
            let dag = self.shared.dag.read();
            dag.commit(commit)?.root_page
        };
        *self.shared.pinned_readers.lock().entry(commit).or_insert(0) += 1;
        Ok(ReadSnapshot {
            shared: Arc::clone(&self.shared),
            commit_id: commit,
            root_page,
        })
    }

    pub fn read_snapshot(&self, snapshot_name: &str) -> Result<ReadSnapshot> {
        let cid = {
            let dag = self.shared.dag.read();
            dag.snapshots
                .get(snapshot_name)
                .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_name.to_string()))?
                .commit
        };
        self.read_commit(cid)
    }

    pub fn read_branch_as_of(&self, branch: &str, timestamp_ms: u64) -> Result<ReadSnapshot> {
        let cid = {
            let dag = self.shared.dag.read();
            dag.commit_at(branch, timestamp_ms)?
        };
        self.read_commit(cid)
    }

    /// Lock-free parallel point lookup (zero `pinned_readers` Mutex contention across threads!).
    pub fn get(&self, branch: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let root_page = if branch == "main" {
            self.shared.main_root_page.load(Ordering::Acquire)
        } else {
            let dag = self.shared.dag.read();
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
            let dag = self.shared.dag.read();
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
            let dag = self.shared.dag.read();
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
            let dag = self.shared.dag.read();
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
        self.shared.commit_listeners.write().push(Arc::new(cb));
        self.shared
            .has_commit_listeners
            .store(true, Ordering::Release);
    }

    /// Register a listener invoked after a branch is deleted.
    pub fn on_branch_delete(&self, cb: impl Fn(&str) + Send + Sync + 'static) {
        let mut listeners = self.shared.branch_delete_listeners.write();
        listeners.push(Arc::new(cb));
    }

    /// Register a rich durable commit listener receiving written keys and branch invalidation metadata.
    pub fn on_commit_event(&self, cb: impl Fn(&CommitEvent) + Send + Sync + 'static) {
        self.shared
            .commit_event_listeners
            .write()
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
        self.shared.dag.read().commit(commit).cloned()
    }

    /// Lookup a commit's timestamp in milliseconds since Unix epoch.
    pub fn commit_timestamp_ms(&self, commit: CommitId) -> Option<u64> {
        self.shared
            .dag
            .read()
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

    /// Non-blocking attempt to acquire an exclusive per-row lock (`FOR UPDATE NOWAIT` / `SKIP LOCKED`
    /// and OLTP fast paths; zero heap allocation for keys <= 32B).
    #[inline]
    pub fn try_lock_row(&self, branch: &str, key: &[u8]) -> Option<RowLockGuard> {
        self.shared
            .row_locks
            .try_lock(LockKey::from_branch_key(branch, key))
    }

    /// Acquire an exclusive per-row lock for `READ COMMITTED` EvalPlanQual updates.
    /// Released automatically when the returned `RowLockGuard` is dropped (on `COMMIT`/`ROLLBACK`).
    pub fn lock_row(&self, branch: &str, key: &[u8]) -> Result<RowLockGuard> {
        self.shared
            .row_locks
            .lock(LockKey::from_branch_key(branch, key))
    }

    /// Zero-blocking async per-row exclusive lock acquisition (wakes via `std::task::Waker`
    /// without blocking any Tokio worker thread!).
    pub fn lock_row_async(&self, branch: &str, key: &[u8]) -> RowLockFuture {
        self.shared
            .row_locks
            .lock_async(LockKey::from_branch_key(branch, key))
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
    /// mutation and WAL framing succeed, BEFORE waiting for the coalesced group-commit `fsync`!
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

    /// Zero-blocking async commit with Early Lock Release: stages the CoW B+Tree + WAL buffer,
    /// invokes `on_applied` immediately, and returns a `Future` resolved by the background WAL
    /// group-commit flusher (zero `block_in_place` on Tokio workers!).
    pub fn commit_with_elr_async(
        &self,
        batch: WriteBatch,
        on_applied: impl FnOnce(),
    ) -> Result<std::result::Result<CommitId, WalSyncFuture>> {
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
        let (cid, my_lsn, need_sync, has_listeners) =
            self.stage_wal_op_elr(wal_op, expect_branch, on_applied)?;
        if !need_sync {
            if has_listeners {
                self.drain_pending_notifies(my_lsn, false);
            }
            return Ok(Ok(cid.unwrap()));
        }
        Ok(Err(WalSyncFuture {
            store: self.clone(),
            target_lsn: my_lsn,
            cid,
            has_listeners,
            waiter_id: NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed),
            registered: false,
            dispatched: false,
        }))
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
        let from_commit = self.shared.dag.read().branch(from_branch)?.head;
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
            let dag = self.shared.dag.read();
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
        let listeners = self.shared.branch_delete_listeners.read().clone();
        for cb in &listeners {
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
        let to_commit = self.shared.dag.read().branch(source_branch)?.head;
        self.reset_branch(name, to_commit)
    }

    pub fn create_snapshot(&self, name: &str, branch: &str) -> Result<CommitId> {
        let commit = self.shared.dag.read().branch(branch)?.head;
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
            let dag = self.shared.dag.read();
            let ha = dag.branch(branch_a)?.head;
            let hb = dag.branch(branch_b)?.head;
            (dag.commit(ha)?.root_page, dag.commit(hb)?.root_page)
        };
        btree_diff(&*self.shared.data_io, &self.shared.cache, ra, rb)
    }

    pub fn diff_commits(&self, a: CommitId, b: CommitId) -> Result<(Vec<DiffEntry>, DiffStats)> {
        let (ra, rb) = {
            let dag = self.shared.dag.read();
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
            let dag = self.shared.dag.read();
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
        self.shared.dag.read().branches.values().cloned().collect()
    }

    pub fn list_snapshots(&self) -> Vec<SnapshotInfo> {
        self.shared.dag.read().snapshots.values().cloned().collect()
    }

    pub fn commit_history(&self, branch: &str, limit: usize) -> Result<Vec<CommitNode>> {
        let dag = self.shared.dag.read();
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
        let dag = self.shared.dag.read();
        dag.branches.get(branch).map(|b| b.id)
    }

    /// Changes whenever a branch is deleted: a cheap way to skip looking up [`Self::branch_id`].
    pub fn branch_deletes(&self) -> u64 {
        self.shared.branch_deletes.load(Ordering::Acquire)
    }

    /// True if `commit` is the head of `branch` or one of its ancestors.
    pub fn branch_contains_commit(&self, branch: &str, commit: CommitId) -> Result<bool> {
        let dag = self.shared.dag.read();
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
        self.shared.dag.read().commits.values().cloned().collect()
    }

    pub fn branch_head(&self, branch: &str) -> Result<CommitId> {
        Ok(self.shared.dag.read().branch(branch)?.head)
    }

    pub fn checkpoint(&self) -> Result<()> {
        let mut ws = self.shared.write_state.lock();
        let _io_guard = self.fsync_coord.inner.wal_io_lock.lock();
        let lsn = ws.wal.current_lsn();
        self.shared.checkpoint_locked(&mut ws)?;
        self.fsync_coord.reset_after_checkpoint(lsn);
        Ok(())
    }

    pub fn gc_pages(&self, prune_unreachable_commits: bool) -> Result<usize> {
        let mut ws = self.shared.write_state.lock();
        let _io_guard = self.fsync_coord.inner.wal_io_lock.lock();
        let reclaimed = self
            .shared
            .gc_pages_locked(&mut ws, prune_unreachable_commits)?;
        let lsn = ws.wal.current_lsn();
        self.fsync_coord.reset_after_checkpoint(lsn);
        Ok(reclaimed)
    }

    pub fn stats(&self) -> StoreStats {
        let dag = self.shared.dag.read();
        let ws = self.shared.write_state.lock();
        let (hits, misses, cached) = self.shared.cache.stats();
        StoreStats {
            branches: dag.branches.len(),
            snapshots: dag.snapshots.len(),
            commits: dag.commits.len(),
            next_page_id: ws.superblock.next_page_id,
            free_pages: ws.free_pages.len(),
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
