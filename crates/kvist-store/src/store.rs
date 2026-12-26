use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::ops::Deref;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use parking_lot::{Mutex, MutexGuard, ReentrantMutex, RwLock, RwLockReadGuard};

use crate::btree::{
    BTreeCursor, DiffEntry, DiffRange, DiffStats, MergeConflict, PageAlloc, btree_bulk_put_sorted,
    btree_collect_range_subtrees, btree_delete, btree_diff, btree_estimate_range,
    btree_flatten_if_high, btree_for_each_range, btree_get, btree_get_with, btree_put,
    btree_range_limit, btree_rough_range_size, btree_three_way_merge, btree_verify,
    collect_reachable_pages, read_meta_blob,
};
use crate::cache::{FxHashMap, PageCache};
use crate::checkpoint::{ChainStart, Checkpointer, MetaWriter};
use crate::dag::{
    BranchInfo, CatalogVersion, CommitId, CommitNode, DagState, MergeStrategy, SnapshotInfo,
};
use crate::error::{Result, StoreError};
use crate::flush::Flusher;
use crate::gc::{GcState, PageRefs, Pages, Prune, Pruned};
use crate::io::{Clock, DirLock, OsFileIo, StorageIo, SystemClock, sync_dir};
use crate::locks::{AdvisoryKey, LockKey, LockTable, RowLockFuture, RowLockGuard};
use crate::page::{PAGE_SIZE, Page, PageId, PageKind};
use crate::reactive::{CommitEvent, ReactiveRegistry};
use crate::superblock::{FIRST_DATA_PAGE, Superblock};
use crate::wal::{KvOp, Wal, WalOp, WalReader};
use crate::writeback::Writeback;

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub cache_pages: usize,
    pub sync_wal_on_commit: bool,
    pub auto_checkpoint_wal_bytes: u64,
    /// Run automatic checkpoints on their own thread. Without it, the commit that makes one
    /// necessary runs it, which is slower but deterministic.
    pub background_checkpoints: bool,
    /// How far back time travel reaches after a [`KvistStore::vacuum`]. `None` keeps everything.
    /// Snapshots and branch heads are always kept.
    pub history_retention: Option<Duration>,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            cache_pages: 65_536, // 256 MB default page cache
            sync_wal_on_commit: true,
            auto_checkpoint_wal_bytes: 128 * 1024 * 1024, // 128 MB WAL auto-checkpoint
            background_checkpoints: true,
            history_retention: None,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VacuumReport {
    /// Commits dropped from the history.
    pub commits_removed: usize,
    /// Pages that nothing used any more.
    pub pages_freed: usize,
    /// Unused pages that were cut off the end of the data file. The others get reused.
    pub pages_truncated: usize,
}

/// What the pages of the data file are used for. See [`KvistStore::audit`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageAudit {
    /// Used by a commit or by the last checkpoint.
    pub live: usize,
    pub free: usize,
    /// Metadata of earlier checkpoints, which the next vacuum frees.
    pub old_metadata: usize,
    /// Neither used nor free. The next vacuum frees these as well, but there should not be any.
    pub leaked: Vec<PageId>,
}

fn retention_ms(keep: Option<Duration>) -> u64 {
    keep.map_or(u64::MAX, |d| {
        u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
    })
}

/// Pages get allocated before they are written, but never by far this many.
const MAX_UNWRITTEN_PAGES: u64 = 1 << 24;

/// Everything else relies on this, and could otherwise panic, loop, or take a branch for empty.
fn check_dag(dag: &DagState, next_page_id: PageId) -> Result<()> {
    let has = |id: CommitId| dag.commits.contains_key(&id.0);
    let problem = if !dag.branches.contains_key(&dag.default_branch) {
        "no default branch"
    } else if !dag.branches.values().all(|b| has(b.head))
        || !dag.snapshots.values().all(|s| has(s.commit))
    {
        "a branch or snapshot without its commit"
    } else if (dag.commits.values())
        .any(|c| c.root_page != 0 && !(FIRST_DATA_PAGE..next_page_id).contains(&c.root_page))
    {
        "a commit without its page"
    } else if (dag.commits.values())
        .any(|c| c.parent.max(c.second_parent).is_some_and(|p| p >= c.id))
        || dag.undone.iter().any(|(restore, head)| head >= restore)
    {
        "a commit older than its parent"
    } else if dag.commits.keys().any(|&id| id >= dag.next_commit_id)
        || dag.branches.values().any(|b| b.id >= dag.next_branch_id)
        || dag.next_commit_id.max(dag.next_branch_id) > 1 << 62
    {
        "ids that would be used again"
    } else {
        return Ok(());
    };
    Err(StoreError::Serialization(format!("DAG has {problem}")))
}

/// Point reads skip pinning a commit, which would serialize them on one mutex. They hold a slot
/// here instead, so that GC can wait for them before pages are reused.
struct PointReads([CacheLine<RwLock<()>>; 16]);

#[repr(align(128))]
#[derive(Default)]
struct CacheLine<T>(T);

impl PointReads {
    fn enter(&self) -> RwLockReadGuard<'_, ()> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        thread_local!(static SLOT: usize = NEXT.fetch_add(1, Ordering::Relaxed));
        self.0[SLOT.with(|s| s % self.0.len())].0.read()
    }

    fn wait_for_all(&self) {
        for slot in &self.0 {
            drop(slot.0.write());
        }
    }
}

/// Read every page that the checkpoint in `superblock` refers to, and check it.
fn check_live_pages(io: &dyn StorageIo, superblock: &Superblock) -> Result<()> {
    if superblock.dag_meta_page == 0 {
        return Ok(());
    }
    // Not the cache of the store: it may have a good copy of a page that is damaged on disk.
    let cache = PageCache::new(0);
    let mut seen = HashSet::new();
    let (meta, len) = (superblock.dag_meta_page, superblock.dag_meta_len as usize);
    let dag = DagState::decode(&read_meta_blob(io, &cache, meta, len)?)?;
    let roots = dag.commits.values().map(|c| c.root_page);
    for root in roots.chain([meta]) {
        collect_reachable_pages(io, &cache, root, &mut seen)?;
    }
    Ok(())
}

/// A copy of the database as of one checkpoint, read page by page while writers carry on.
pub struct CheckpointReader<'a> {
    data_io: &'a dyn StorageIo,
    superblock: Superblock,
    branch_heads: BTreeMap<String, CommitId>,
    /// All pages in use were checked, so a damaged one is unused.
    damage_is_unused: Cell<bool>,
    /// While held, no page of the checkpoint is reused.
    _no_gc: RwLockReadGuard<'a, GcState>,
}

impl CheckpointReader<'_> {
    pub fn generation(&self) -> u64 {
        self.superblock.generation
    }

    pub fn total_pages(&self) -> u64 {
        self.superblock.next_page_id
    }

    pub fn active_superblock_page(&self) -> PageId {
        self.superblock.slot_page_id()
    }

    pub fn branch_head(&self, branch: &str) -> Result<CommitId> {
        self.branch_heads
            .get(branch)
            .copied()
            .ok_or_else(|| StoreError::BranchNotFound(branch.to_string()))
    }

    pub fn read_page(&self, pid: PageId) -> Result<[u8; PAGE_SIZE]> {
        // Later checkpoints overwrite the superblocks, and refer to pages that are not copied.
        if pid == self.superblock.slot_page_id() {
            return Ok(self.superblock.encode());
        }
        let mut buf = [0u8; PAGE_SIZE];
        if pid >= FIRST_DATA_PAGE {
            // Pages that were allocated but never written can be missing at the end of the file.
            self.data_io.read_at(pid * PAGE_SIZE as u64, &mut buf)?;
        }
        Ok(buf)
    }

    /// Like `read_page`, but fails if the page is damaged. Unused pages can have any content.
    pub fn read_page_checked(&self, pid: PageId) -> Result<[u8; PAGE_SIZE]> {
        let buf = self.read_page(pid)?;
        if pid >= FIRST_DATA_PAGE
            && !self.damage_is_unused.get()
            && Page::from_bytes(pid, buf).is_err()
        {
            // This takes long, but one time is enough.
            check_live_pages(self.data_io, &self.superblock)?;
            self.damage_is_unused.set(true);
        }
        Ok(buf)
    }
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
    /// Kept here, and not in `DagState`, while the store is open.
    free_pages: Vec<PageId>,
    /// The metadata of the last checkpoint.
    meta_pages: Vec<PageId>,
    /// Metadata of earlier checkpoints, which someone may still be reading.
    old_meta: Vec<PageId>,
    /// Metadata that nobody reads any more. Added to `free_pages` by the next checkpoint, and not
    /// earlier: after a crash, a page that is not on the list on disk must not have other content.
    freed_meta: Vec<PageId>,
}

impl WriteState {
    fn alloc_page(&mut self) -> PageId {
        self.free_pages.pop().unwrap_or_else(|| {
            self.superblock.next_page_id += 1;
            self.superblock.next_page_id - 1
        })
    }
}

/// Commits encoded at once while the DAG is locked for reading, which holds up new commits.
const COMMITS_PER_STEP: usize = if cfg!(test) { 3 } else { 1024 };
/// Below these numbers of commits and changed pages, a checkpoint does all of its work at once: it
/// is quick, and doing it in advance costs another sync. Low in tests, so that they cover both.
const MANY_COMMITS: usize = if cfg!(test) { 20 } else { 4096 };
const MANY_DIRTY_PAGES: usize = if cfg!(test) { 8 } else { 1024 };

/// The old part of the commit history, written before the checkpoint that it is for.
struct WrittenHistory {
    /// Starts with a preliminary head.
    start: ChainStart,
    head_len: usize,
    commits: usize,
    /// Commits from this id on are not included.
    end: u64,
    /// Pages set aside for the history that it did not need.
    unused_pages: Vec<PageId>,
}

/// Callback invoked in nanoseconds whenever a new `CommitId` lands on a branch.
pub type CommitListener = Arc<dyn Fn(&str, CommitId) + Send + Sync>;

/// Catalog keys start with `0x01`. Sequence counters live there too, but they change on every
/// SERIAL insert and carry no schema, so they must not invalidate cached schemas.
fn is_schema_key(key: &[u8]) -> bool {
    let key = strip_database_prefix(key);
    key.first() == Some(&0x01) && !key.starts_with(SEQUENCE_KEY_PREFIX)
}

/// First byte of the keys of every database but the default one: `0x10 | name | 0x00 | key`.
pub const DATABASE_KEY_PREFIX: u8 = 0x10;

/// The key as its database sees it.
#[inline]
pub fn strip_database_prefix(key: &[u8]) -> &[u8] {
    if key.first() != Some(&DATABASE_KEY_PREFIX) {
        return key;
    }
    match key.iter().position(|&b| b == 0x00) {
        Some(end) => &key[end + 1..],
        None => key,
    }
}

/// Key prefix of persisted sequence counters.
pub const SEQUENCE_KEY_PREFIX: &[u8] = b"\x01cat/seq/";

/// Where a SQL sequence is. Every change of one gets a larger version, so that commits which land
/// out of order never move the persisted state back. Versions of different branches do not
/// compare: a merge can bring in a state that knows nothing of what open transactions did here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SequenceState {
    pub last: i64,
    /// If not, `last` is the next value to hand out.
    pub is_called: bool,
    pub descends: bool,
    /// The branch that made this change, and the number of the change.
    origin: (u64, u64),
    /// The last state of another branch that this one follows.
    seen: (u64, u64),
}

impl SequenceState {
    /// One that no branch has changed so far.
    pub fn new(last: i64, is_called: bool, descends: bool) -> Self {
        Self {
            last,
            is_called,
            descends,
            ..Self::default()
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(41);
        out.extend(self.last.to_le_bytes());
        out.push(u8::from(self.is_called) | u8::from(self.descends) << 1);
        for n in [self.origin.0, self.origin.1, self.seen.0, self.seen.1] {
            out.extend(n.to_le_bytes());
        }
        out
    }

    /// Older versions only stored the next value, as a `u64`.
    pub fn decode(raw: &[u8]) -> Option<Self> {
        if let Ok(next) = raw.try_into().map(u64::from_le_bytes) {
            return Some(Self::new(
                i64::try_from(next).unwrap_or(i64::MAX),
                false,
                false,
            ));
        }
        let number = |at: usize| Some(u64::from_le_bytes(*raw.get(at..)?.first_chunk()?));
        let flags = *raw.get(8)?;
        Some(Self {
            last: number(0)?.cast_signed(),
            is_called: flags & 1 != 0,
            descends: flags & 2 != 0,
            origin: (number(9)?, number(17)?),
            seen: (number(25)?, number(33)?),
        })
    }

    /// Stands for a merge in place of a branch. The number tells merges apart.
    const MERGE: u64 = u64::MAX;

    /// Whether this one was made with knowledge of `other`.
    fn follows(&self, other: &Self) -> bool {
        let (branch, version) = other.origin;
        [self.origin, self.seen]
            .iter()
            .any(|&(b, v)| b == branch && (v == version || (v > version && branch != Self::MERGE)))
    }

    /// What holds after `own`, a change on this branch, and `stored`, the state of its last
    /// commit. If neither knows the other, no value that one of them handed out may come again.
    pub fn combine(own: Self, stored: Self) -> Self {
        if stored.follows(&own) {
            stored
        } else if own.follows(&stored) {
            own
        } else {
            Self {
                origin: stored.origin,
                seen: own.origin,
                ..Self::furthest(own, stored)
            }
        }
    }

    /// The state for `target` when `source` is merged into it, and both used the sequence.
    pub fn merge(target: Self, source: Self) -> Self {
        let both = [target.encode(), source.encode()].concat();
        let number = both.iter().fold(0xcbf2_9ce4_8422_2325, |hash: u64, b| {
            (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
        Self {
            origin: (Self::MERGE, number),
            seen: target.origin,
            ..Self::furthest(target, source)
        }
    }

    fn furthest(a: Self, b: Self) -> Self {
        let position = |s: &Self| {
            let last = i128::from(s.last);
            (if b.descends { -last } else { last }, s.is_called)
        };
        if position(&a) > position(&b) { a } else { b }
    }

    /// Record a change that `branch` made.
    fn changed_by(&mut self, branch: u64) {
        if self.origin.0 != branch {
            let last = if self.seen.0 == branch {
                self.seen.1
            } else {
                0
            };
            self.seen = self.origin;
            self.origin = (branch, last);
        }
        self.origin.1 += 1;
    }
}

/// The state of a sequence with the changes of transactions that are still open, and the commit
/// it was last combined with.
type LiveSequence = (SequenceState, CommitId);
type SequenceMap = HashMap<String, HashMap<Vec<u8>, LiveSequence>>;

fn combined(own: Option<SequenceState>, stored: Option<SequenceState>) -> Option<SequenceState> {
    match (own, stored) {
        (Some(own), Some(stored)) => Some(SequenceState::combine(own, stored)),
        (own, stored) => own.or(stored),
    }
}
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

/// Events on their way to the commit listeners.
#[derive(Default)]
struct Dispatch {
    queue: RefCell<VecDeque<PendingNotify>>,
    running: Cell<bool>,
}

/// What all handles of an open store share.
struct StoreShared {
    /// Dropped first: it uses `core`.
    checkpointer: Checkpointer,
    core: Arc<StoreCore>,
}

impl Deref for StoreShared {
    type Target = StoreCore;

    fn deref(&self) -> &StoreCore {
        &self.core
    }
}

impl StoreShared {
    /// Pin `commit`. Requires the DAG lock, so GC (which takes it exclusively) cannot free the
    /// pages between looking up the root and pinning it.
    fn pin(self: &Arc<Self>, dag: &DagState, commit: CommitId) -> Result<ReadSnapshot> {
        let root_page = dag.commit(commit)?.root_page;
        *self.pinned_readers.lock().entry(commit).or_insert(0) += 1;
        let pin = Arc::new(SnapshotPin {
            shared: Arc::clone(self),
            commit_id: commit,
        });
        Ok(ReadSnapshot {
            shared: Arc::clone(self),
            commit_id: commit,
            root_page,
            pin,
        })
    }

    /// Call this after adding `wal_bytes` in total to the WAL, without holding locks.
    fn maybe_auto_checkpoint(&self, wal_bytes: u64) -> Result<()> {
        if !self.is_checkpoint_due(wal_bytes) {
            return Ok(());
        }
        // Wait for it if checkpoints can't keep up, so that the WAL does not grow forever.
        if !self.config.background_checkpoints
            || wal_bytes / 2 >= self.config.auto_checkpoint_wal_bytes
        {
            return self.checkpoint_if_due();
        }
        self.checkpointer.request(|| {
            let core = Arc::clone(&self.core);
            move || {
                // After a failure, the next commit reports it.
                let _ = core.checkpoint_if_due();
            }
        });
        Ok(())
    }
}

/// Shared immutable/concurrent resources enabling lock-free parallel MVCC reads!
struct StoreCore {
    /// Dropped first: these finish writing before `_dir_lock` lets another process in.
    flusher: Flusher,
    writeback: Writeback,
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
    /// Point reads in progress that are not in `pinned_readers`.
    point_reads: PointReads,
    /// Taken for writing by GC. Taken before `checkpoint_lock`.
    gc_lock: RwLock<GcState>,
    /// Held during a checkpoint. Commits can be added meanwhile, but none removed. Taken before
    /// `write_state`.
    checkpoint_lock: Mutex<()>,
    /// [`StoreConfig::history_retention`] in milliseconds; `u64::MAX` keeps everything.
    history_retention_ms: AtomicU64,
    /// Serialized write/checkpoint coordinator.
    write_state: Mutex<WriteState>,
    /// Lock-free cached B+Tree root PageId for `"main"` (1ns Acquire read, zero RwLock contention!).
    main_root_page: AtomicU64,
    /// 64-shard per-row lock table for `READ COMMITTED` EvalPlanQual concurrency.
    locks: Arc<LockTable>,
    /// Lock-free monotonic counter for keyless table implicit rowids (zero `seq_key` contention!).
    implicit_rowid_seq: AtomicU64,
    /// Reactive commit listeners (powers live CDC, SSE invalidation, and PG `LISTEN`/`NOTIFY`).
    commit_listeners: RwLock<Vec<CommitListener>>,
    /// States of sequences per branch and key.
    sequences: Mutex<SequenceMap>,
    /// Next values by branch and key.
    counters: Mutex<HashMap<(String, Vec<u8>), u64>>,
    /// Set once by the first failed checkpoint or unsynced write. Memory and disk may then differ,
    /// so every later write is refused until the database is reopened and recovered.
    poisoned: OnceLock<String>,
    /// Held for the lifetime of the store so no other process can open the same files.
    _dir_lock: Option<Arc<DirLock>>,
    /// Rich post-fsync commit event listeners (powers table-level invalidation & ReadSet reactivity).
    commit_event_listeners: RwLock<Vec<CommitEventListener>>,
    /// Store-aware post-fsync commit event listeners (no `Arc<StoreShared>` capture cycle).
    commit_store_event_listeners: RwLock<Vec<CommitStoreEventListener>>,
    /// Pending durable notifications queued by WAL LSN so group-commit callbacks fire in strict order.
    pending_notifies: Mutex<BTreeMap<u64, PendingNotify>>,
    /// Calls listeners for one commit after the other. Listeners may commit themselves.
    dispatch: ReentrantMutex<Dispatch>,
    /// Lock-free fast-path flags avoiding RwLock contention on hot write paths when no listeners exist.
    has_commit_listeners: AtomicBool,
    has_commit_event_listeners: AtomicBool,
    branch_delete_listeners: RwLock<Vec<BranchDeleteListener>>,
    /// Number of branches deleted since the store was opened.
    branch_deletes: AtomicU64,
    /// In-memory Convex-style ReadSet registry shared across all sessions on this store.
    reactive: Arc<ReactiveRegistry>,
}

impl StoreCore {
    fn has_listeners(&self) -> bool {
        self.has_commit_listeners.load(Ordering::Acquire)
            || self.has_commit_event_listeners.load(Ordering::Acquire)
    }

    /// What to tell commit listeners about `op`; `commit_id` is filled in once it is applied.
    fn notify_meta(&self, op: &WalOp) -> Option<PendingNotify> {
        if !self.has_listeners() {
            return None;
        }
        let (branch, timestamp_ms, ops) = match op {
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
            } => (branch, *timestamp_ms, Some(ops)),
            WalOp::MergeBranch {
                target,
                timestamp_ms,
                ..
            } => (target, *timestamp_ms, None),
            WalOp::RestoreSnapshot { target_branch, .. } => {
                (target_branch, self.clock.now_ms(), None)
            }
            WalOp::ResetBranch { name, .. } => (name, self.clock.now_ms(), None),
            WalOp::PublishBranchRoot {
                target: branch,
                timestamp_ms,
                ..
            }
            | WalOp::RestoreCommit {
                branch,
                timestamp_ms,
                ..
            } => (branch, *timestamp_ms, None),
            _ => return None,
        };
        let mut written_keys = Vec::new();
        if let Some(ops) = ops
            && self.has_commit_event_listeners.load(Ordering::Acquire)
        {
            written_keys.extend(ops.iter().map(|kv| match kv {
                KvOp::Put { key, .. } | KvOp::Delete { key } => key.clone(),
            }));
            written_keys.sort();
            written_keys.dedup();
        }
        Some(PendingNotify {
            branch: branch.clone(),
            commit_id: CommitId(0),
            timestamp_ms,
            written_keys,
            full_branch_invalidation: ops.is_none(),
        })
    }

    fn check_writable(&self) -> Result<()> {
        match self.poisoned.get() {
            Some(e) => Err(StoreError::Poisoned(e.clone())),
            None => Ok(()),
        }
    }

    /// Refuse all further writes if `res` failed.
    fn poison_on_err<T>(&self, res: Result<T>) -> Result<T> {
        if let Err(e) = &res {
            let _ = self.poisoned.set(e.to_string());
        }
        res
    }

    fn unpin(&self, commit: CommitId) {
        let mut pins = self.pinned_readers.lock();
        if let Some(n) = pins.get_mut(&commit) {
            *n -= 1;
            if *n == 0 {
                pins.remove(&commit);
            }
        }
    }

    #[inline]
    fn sync_main_root(&self, dag: &DagState) {
        if let Some(mb) = dag.branches.get("main")
            && let Some(c) = dag.commits.get(&mb.head.0)
        {
            self.main_root_page.store(c.root_page, Ordering::Release);
        }
    }

    /// Apply a batch of writes to `branch`. Readers are only held up while the new root is
    /// published, not while the tree changes: pages in use are never modified.
    fn apply_batch(
        &self,
        ws: &mut WriteState,
        (branch, ops): (&str, &[KvOp]),
        second_parent: Option<CommitId>,
        timestamp_ms: u64,
        message: &str,
    ) -> Result<CommitId> {
        // Only the holder of `write_state` changes the DAG, so the head stays the same.
        let (head, mut root) = {
            let dag = self.dag.read();
            if let Some(p) = second_parent {
                dag.commit(p)?;
            }
            let head = dag.branch(branch)?.head;
            (head, dag.commit(head)?.root_page)
        };
        let tx_id = ws.next_tx_id;
        ws.next_tx_id += 1;

        let mut alloc = PageAlloc::new(
            &*self.data_io,
            &self.cache,
            &mut ws.superblock.next_page_id,
            &mut ws.free_pages,
            tx_id,
        );
        alloc.skip_hashes = true;
        let mut applied = Self::apply_ops(&mut alloc, root, ops);
        if let Err(StoreError::CorruptPage { .. }) = applied {
            alloc.rollback();
            // Maybe nothing is wrong except that the tree is too high.
            let keys = ops.iter().map(|op| match op {
                KvOp::Put { key, .. } | KvOp::Delete { key } => key.as_slice(),
            });
            if let Ok(flat) = btree_flatten_if_high(&mut alloc, root, keys)
                && flat != root
            {
                applied = Self::apply_ops(&mut alloc, flat, ops);
            }
        }
        if applied.is_err() {
            alloc.rollback();
        }
        root = applied?;

        let touches_schema = ops.iter().any(|kv| match kv {
            KvOp::Put { key, .. } | KvOp::Delete { key } => is_schema_key(key),
        });
        let mut dag = self.dag.write();
        let cid = dag.add_commit(
            Some(head),
            second_parent,
            root,
            timestamp_ms,
            message.to_string(),
        );
        if let Some(b) = dag.branches.get_mut(branch) {
            b.head = cid;
            if touches_schema {
                // Before anyone can see the new head: they must never use it with the old version.
                b.catalog.bump();
            }
        }
        self.sync_main_root(&dag);
        ws.superblock.commit_seq = cid.0;
        Ok(cid)
    }

    /// Returns the new root.
    fn apply_ops(alloc: &mut PageAlloc<'_>, mut root: PageId, ops: &[KvOp]) -> Result<PageId> {
        if ops.len() >= 128 && ops.iter().all(|o| matches!(o, KvOp::Put { .. })) {
            let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(ops.len());
            for kv in ops {
                if let KvOp::Put { key, value } = kv {
                    pairs.push((key, value));
                }
            }
            // The sort is stable, and the last value of a key wins.
            pairs.sort_by(|a, b| a.0.cmp(b.0));
            pairs.dedup_by(|next, prev| {
                let same = next.0 == prev.0;
                if same {
                    prev.1 = next.1;
                }
                same
            });
            root = btree_bulk_put_sorted(alloc, root, &pairs)?;
        } else {
            for kv in ops {
                root = match kv {
                    KvOp::Put { key, value } => btree_put(alloc, root, key, value)?,
                    KvOp::Delete { key } => btree_delete(alloc, root, key)?.0,
                };
            }
        }
        alloc.finish_batch(root)?;
        Ok(root)
    }

    fn apply_op_locked(
        &self,
        ws: &mut WriteState,
        op: &WalOp,
        validate_conflicts: bool,
    ) -> Result<Option<CommitId>> {
        match op {
            WalOp::CommitBatch {
                branch,
                ops,
                timestamp_ms,
                message,
            } => {
                return self
                    .apply_batch(ws, (branch, ops), None, *timestamp_ms, message)
                    .map(Some);
            }
            WalOp::CommitMergeBatch {
                branch,
                second_parent,
                ops,
                timestamp_ms,
                message,
            } => {
                let parent = Some(*second_parent);
                return self
                    .apply_batch(ws, (branch, ops), parent, *timestamp_ms, message)
                    .map(Some);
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
                let head = if *from_commit == CommitId(0) {
                    dag.add_commit(None, None, 0, *timestamp_ms, "orphan root".into())
                } else {
                    let _ = dag.commit(*from_commit)?;
                    *from_commit
                };
                let id = dag.next_branch_id;
                dag.next_branch_id += 1;
                dag.branches.insert(
                    name.clone(),
                    BranchInfo {
                        name: name.clone(),
                        head,
                        created_at_ms: *timestamp_ms,
                        id,
                        catalog: CatalogVersion::default(),
                    },
                );
                Ok(Some(head))
            }
            WalOp::DeleteBranch { name } => {
                if name == &dag.default_branch {
                    return Err(StoreError::CannotDeleteDefaultBranch(name.clone()));
                }
                if dag.branches.remove(name).is_none() {
                    return Err(StoreError::BranchNotFound(name.clone()));
                }
                self.sequences.lock().remove(name);
                // Prune reactive subscriptions while `write_state` + `dag` write
                // lock are held so a concurrently recreated branch with the same slug cannot lose
                // its newly registered state.
                self.reactive.remove_branch(name);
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
                b.catalog.bump();
                self.sequences.lock().remove(name);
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
                b.catalog.bump();
                self.sequences.lock().remove(target_branch);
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
                    btree_three_way_merge(&mut alloc, base_root, tgt_root, src_root, *strategy);
                if outcome.is_err() {
                    alloc.rollback();
                }
                let outcome = outcome?;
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
                let b = dag.branches.get_mut(target).unwrap();
                b.head = cid;
                b.catalog.bump();
                ws.superblock.commit_seq = cid.0;
                Ok(Some(cid))
            }
            WalOp::PublishBranchRoot {
                target,
                source,
                create_target,
                keep_parent,
                timestamp_ms,
                message,
            } => {
                let src_head = dag.branch(source)?.head;
                let src_root = dag.commit(src_head)?.root_page;
                let cid = if *create_target {
                    if dag.branches.contains_key(target) {
                        return Err(StoreError::BranchAlreadyExists(target.clone()));
                    }
                    let cid = dag.add_commit(None, None, src_root, *timestamp_ms, message.clone());
                    let id = dag.next_branch_id;
                    dag.next_branch_id += 1;
                    dag.branches.insert(
                        target.clone(),
                        BranchInfo {
                            name: target.clone(),
                            head: cid,
                            created_at_ms: *timestamp_ms,
                            id,
                            catalog: CatalogVersion::default(),
                        },
                    );
                    cid
                } else {
                    let old_head = dag.branch(target)?.head;
                    let parent = if *keep_parent { Some(old_head) } else { None };
                    let cid =
                        dag.add_commit(parent, None, src_root, *timestamp_ms, message.clone());
                    let b = dag.branches.get_mut(target).unwrap();
                    b.head = cid;
                    b.catalog.bump();
                    cid
                };
                self.sequences.lock().remove(target);
                ws.superblock.commit_seq = cid.0;
                Ok(Some(cid))
            }
            WalOp::RestoreCommit {
                branch,
                commit,
                timestamp_ms,
                message,
            } => {
                let cid = dag.add_restore(branch, *commit, *timestamp_ms, message.clone())?;
                self.sequences.lock().remove(branch);
                ws.superblock.commit_seq = cid.0;
                Ok(Some(cid))
            }
        };
        if res.is_ok() {
            self.sync_main_root(&dag);
        }
        res
    }

    fn is_checkpoint_due(&self, wal_bytes: u64) -> bool {
        let limit = self.config.auto_checkpoint_wal_bytes;
        limit > 0 && wal_bytes >= limit
    }

    fn checkpoint_if_due(&self) -> Result<()> {
        let running = self.checkpoint_lock.lock();
        // Somebody else may have been faster.
        let wal_bytes = self.write_state.lock().wal.write_offset();
        if self.is_checkpoint_due(wal_bytes) {
            drop(self.checkpoint(&running)?);
        }
        Ok(())
    }

    /// Make everything committed so far part of the data file, and empty the WAL. Returns with the
    /// writer lock still held, so nothing has been committed since.
    ///
    /// Readers and writers carry on while the bulk of the pages is written. Nothing on disk refers
    /// to these pages yet, so a crash in the meantime leaves the last checkpoint and the WAL,
    /// which are both unchanged. `checkpoint_inner` does the rest, with writers locked out.
    fn checkpoint(&self, _: &MutexGuard<'_, ()>) -> Result<MutexGuard<'_, WriteState>> {
        self.check_writable()?;
        let res = self.write_in_advance();
        let history = self.poison_on_err(res)?;
        let mut ws = self.write_state.lock();
        self.check_writable()?;
        let res = self.checkpoint_inner(&mut ws, history);
        self.poison_on_err(res)?;
        Ok(ws)
    }

    /// Like `checkpoint`, but does everything with writers locked out. Also needs
    /// `checkpoint_lock`, unless nobody else can use the store yet.
    fn checkpoint_locked(&self, ws: &mut WriteState) -> Result<()> {
        self.check_writable()?;
        let res = self.checkpoint_inner(ws, None);
        self.poison_on_err(res)
    }

    /// Write what a checkpoint can write without locking out writers, if it is worth it.
    fn write_in_advance(&self) -> Result<Option<WrittenHistory>> {
        let mut history = None;
        if self.dag.read().commits.len() >= MANY_COMMITS {
            history = Some(self.write_history()?);
        }
        // Few pages are left after the first round, unless the disk is slow and commits are fast.
        for _ in 0..3 {
            if history.is_none() && self.cache.dirty_count() < MANY_DIRTY_PAGES {
                break;
            }
            let _file = self.writeback.pause()?;
            self.cache.flush_dirty(&*self.data_io)?;
            if self.cache.dirty_count() < MANY_DIRTY_PAGES {
                break;
            }
        }
        Ok(history)
    }

    fn checkpoint_inner(&self, ws: &mut WriteState, history: Option<WrittenHistory>) -> Result<()> {
        let _file = self.writeback.pause()?;
        let (meta_page, meta_len, meta_pages) = self.write_meta(ws, history)?;

        // 1. Flush and sync all dirty CoW data + meta pages to data file (readers continue uninterrupted!).
        // The sync also covers what was written in advance.
        self.cache.flush_dirty(&*self.data_io)?;

        // 2. Flip inactive dual-superblock atomically. A crash before the end of this leaves the
        // other superblock and the WAL.
        let mut next_sb = ws.superblock.clone();
        next_sb.generation += 1;
        next_sb.dag_meta_page = meta_page;
        next_sb.dag_meta_len = meta_len;
        next_sb.wal_checkpoint_lsn = ws.wal.current_lsn();
        next_sb.write_to(&*self.data_io)?;
        self.data_io.sync()?;

        // 3. Replace the other one too, before the WAL records it would need are gone.
        next_sb.write_copy_to(&*self.data_io)?;
        self.data_io.sync()?;

        ws.superblock = next_sb;
        let old = std::mem::replace(&mut ws.meta_pages, meta_pages);
        ws.old_meta.extend(old);

        // 4. Start the WAL over now that all records up to `wal_checkpoint_lsn` are durable in data file.
        self.flusher.reset(&mut ws.wal)
    }

    /// Wait until all records that are in the WAL by now are on disk.
    fn sync_wal(&self) -> Result<()> {
        if !self.config.sync_wal_on_commit {
            // Trying again could succeed without writing what got lost the first time.
            self.poison_on_err(self.wal_io.sync())?;
        }
        let res = self.flusher.wait_for_all();
        res.map_err(|e| StoreError::Io(std::io::Error::other(e)))
    }

    /// Write all commits made so far to unused pages, while others may add new ones.
    fn write_history(&self) -> Result<WrittenHistory> {
        // Commits never change, and only GC removes them, which waits for us.
        let end = self.dag.read().next_commit_id;
        let mut unused_pages: Vec<PageId> = Vec::new();
        let mut alloc = || {
            if unused_pages.is_empty() {
                let mut ws = self.write_state.lock();
                unused_pages.extend((0..256).map(|_| ws.alloc_page()));
                // Handed out from the end. Neighbours can be written together.
                unused_pages.sort_unstable_by(|a, b| b.cmp(a));
            }
            Ok(unused_pages.pop().expect("just filled"))
        };
        let tx_id = {
            let mut ws = self.write_state.lock();
            ws.next_tx_id += 1;
            ws.next_tx_id - 1
        };
        let first_page = alloc()?;
        let write = |offset: u64, bytes: &[u8]| {
            let _file = self.writeback.pause()?;
            self.data_io.write_at(offset, bytes)
        };
        let mut out = MetaWriter::new(&write, tx_id, first_page, &mut alloc);
        // The number of commits in it is not known yet, but its size does not depend on that.
        let mut head = Vec::new();
        self.dag.read().encode_head(&mut head);
        let head_len = head.len();
        out.append(|buf| *buf = head)?;
        let (mut from, mut commits) = (0, 0);
        while from < end {
            // The ids have gaps, so a step can get past `end`. The newer commits are fine too:
            // `end` moves along.
            let mut step = (0, None);
            out.append(|buf| {
                let dag = self.dag.read();
                step = dag.encode_commits(from, COMMITS_PER_STEP, buf);
            })?;
            let (count, Some(last)) = step else { break };
            commits += count;
            from = last + 1;
        }
        let start = out.pause(first_page)?;
        Ok(WrittenHistory {
            start,
            head_len,
            commits,
            end: from,
            unused_pages,
        })
    }

    /// Write the DAG and the free list. Of the commits, only those that `history` does not include.
    /// Returns the first page, the number of bytes, and all pages. Writeback must be paused.
    fn write_meta(
        &self,
        ws: &mut WriteState,
        mut history: Option<WrittenHistory>,
    ) -> Result<(PageId, u64, Vec<PageId>)> {
        let tx_id = ws.next_tx_id;
        ws.next_tx_id += 1;
        if let Some(h) = &mut history {
            ws.free_pages.append(&mut h.unused_pages);
        }
        // In front, so that the metadata only gets these if there is nothing else.
        let has_freed = !ws.freed_meta.is_empty();
        ws.free_pages.splice(0..0, ws.freed_meta.drain(..));

        {
            let mut dag = self.dag.write();
            let rowid = self.implicit_rowid_seq.load(Ordering::Acquire);
            dag.next_implicit_rowid = dag.next_implicit_rowid.max(rowid);
        }
        // Commits need `write_state`, so none can come in between. Readers can go on.
        let dag = self.dag.read();
        let (from, written) = history.as_ref().map_or((0, 0), |h| (h.end, h.commits));
        let mut head = Vec::new();
        dag.encode_head(&mut head);
        let mut tail = Vec::new();
        let (count, _) = dag.encode_commits(from, usize::MAX, &mut tail);
        if written + count != dag.commits.len()
            || history.as_ref().is_some_and(|h| h.head_len != head.len())
        {
            // Never write a checkpoint like this: the WAL still has everything.
            return Err(StoreError::Serialization("commits are missing".into()));
        }
        dag.encode_refs(&mut tail);

        // The free list is part of what we write, so take the pages for it off that list first.
        // Otherwise recovery would hand out live metadata pages. Take exactly as many as get used:
        // the others would be missing in the list on disk. Each one makes the list shorter.
        // The history already has the page that its last bytes go to.
        let (before, has_page) = match &history {
            Some(h) => (h.start.pending_len(), 1),
            None => (head.len(), 0),
        };
        let mut end_without_list = Vec::new();
        dag.encode_tail(&[], &mut end_without_list);
        let bytes = before + tail.len() + end_without_list.len();
        let need = |from_free_list: usize| {
            let list = 8 * (ws.free_pages.len() - from_free_list);
            (bytes + list).div_ceil(Page::OVERFLOW_CAPACITY) - has_page
        };
        let mut from_free_list = need(0).min(ws.free_pages.len());
        while need(from_free_list) < from_free_list {
            from_free_list -= 1;
        }
        let new_pages = need(from_free_list) - from_free_list;
        let keep = ws.free_pages.len() - from_free_list;
        let mut pages = ws.free_pages.split_off(keep);
        let end = ws.superblock.next_page_id;
        pages.extend(end..end + new_pages as u64);
        ws.superblock.next_page_id += new_pages as u64;
        pages.sort_unstable_by(|a, b| b.cmp(a));
        dag.encode_tail(&ws.free_pages, &mut tail);
        drop(dag);
        if has_freed {
            sort_free_pages(&mut ws.free_pages);
        }

        let mut alloc = || Ok(pages.pop().expect("enough pages were set aside"));
        let write = |offset: u64, bytes: &[u8]| self.data_io.write_at(offset, bytes);
        let (first_page, mut out) = match history {
            Some(h) => {
                let first_page = h.start.first_page;
                (
                    first_page,
                    h.start.resume(&head, &write, tx_id, &mut alloc)?,
                )
            }
            None => {
                let first_page = alloc()?;
                let mut out = MetaWriter::new(&write, tx_id, first_page, &mut alloc);
                out.append(|buf| *buf = head)?;
                (first_page, out)
            }
        };
        out.append(|buf| buf.append(&mut tail))?;
        let (len, all_pages) = out.finish()?;
        debug_assert!(pages.is_empty());
        Ok((first_page, len, all_pages))
    }

    /// Forget commits and make every page nothing refers to any more reusable.
    ///
    /// Only dropping a commit can make pages unused: a commit keeps all of its pages, and whatever
    /// a transaction did not need went back to the free list right away. So there is nothing to
    /// look for if no commit was dropped since the last time.
    ///
    /// Otherwise this reads the pages of new commits and those that become unused, or all pages in
    /// use the first time. That runs without blocking readers or writers: pages are immutable, and
    /// writers only use pages that were free or unallocated when we started, which are never
    /// candidates.
    fn collect_garbage(&self, prune: Prune) -> Result<VacuumReport> {
        let mut gc = self.gc_lock.write();
        // If anything goes wrong, the next GC looks at everything.
        let known_refs = gc.refs.take();

        let (kept, dropped, not_in_trees, end, next_commit) = {
            // The pages of a checkpoint in progress would look like garbage, and it must not lose
            // commits. One that starts after this is fine: it only uses pages that we skip.
            let _checkpoint = self.checkpoint_lock.lock();
            let mut ws = self.write_state.lock();
            self.check_writable()?;
            let mut dag = self.dag.write();
            let dropped = self.prune_commits(&mut gc, ws.wal.current_lsn(), &mut dag, prune);
            if dropped.is_empty() && known_refs.is_some() {
                gc.refs = known_refs;
                drop(dag);
                let report = VacuumReport {
                    commits_removed: 0,
                    pages_freed: self.release_old_meta(&mut ws),
                    pages_truncated: self.shrink_data_file(&mut ws)?,
                };
                let lsn = ws.wal.current_lsn();
                drop(ws);
                // Like after a checkpoint, everything is durable once GC is done.
                if gc.durable_lsn != lsn {
                    self.sync_wal()?;
                    gc.durable_lsn = lsn;
                }
                return Ok(report);
            }
            let lists = [&ws.free_pages, &ws.freed_meta, &ws.old_meta, &ws.meta_pages];
            let not_in_trees: Vec<PageId> = lists.into_iter().flatten().copied().collect();
            (
                roots(&dag),
                dropped,
                not_in_trees,
                ws.superblock.next_page_id,
                dag.next_commit_id,
            )
        };

        let pages = Pages {
            io: &*self.data_io,
            cache: &self.cache,
        };
        let refs =
            known_refs.and_then(|refs| refs.update(pages, gc.counted_until, &kept, &dropped, end));
        let refs = match refs {
            Some(refs) => refs,
            None => PageRefs::of_all(pages, &kept, end)?,
        };
        let mut is_candidate = vec![true; end as usize];
        for pid in not_in_trees {
            if let Some(is_candidate) = is_candidate.get_mut(pid as usize) {
                *is_candidate = false;
            }
        }
        let garbage: Vec<PageId> = (FIRST_DATA_PAGE..end)
            .filter(|&pid| is_candidate[pid as usize] && !refs.is_used(pid))
            .collect();

        let running = self.checkpoint_lock.lock();
        let mut ws = self.write_state.lock();
        // Only a damaged list has pages that were in use before we started.
        ws.free_pages.retain(|&pid| !refs.is_used(pid));
        drop(ws);
        // Checkpoint BEFORE adding `garbage` into `free_pages` so dual-superblock atomicity holds!
        let mut ws = self.checkpoint(&running)?;
        let pages_freed = garbage.len() + self.release_old_meta(&mut ws);
        if !garbage.is_empty() {
            // No branch can move while we hold `write_state`, so point reads that start now only
            // see live pages. Wait for the ones that started earlier.
            self.point_reads.wait_for_all();
            for &pid in &garbage {
                self.cache.remove(pid);
            }
            self.cache.bump_gc_epoch();
            ws.free_pages.extend(&garbage);
            sort_free_pages(&mut ws.free_pages);
            drop(ws);
            ws = self.checkpoint(&running)?;
            self.release_old_meta(&mut ws);
        }
        let pages_truncated = self.shrink_data_file(&mut ws)?;
        gc.refs = Some(refs);
        gc.counted_until = next_commit;
        Ok(VacuumReport {
            commits_removed: dropped.len(),
            pages_freed,
            pages_truncated,
        })
    }

    /// Returns the ids and roots of the commits that were dropped. `lsn` is the last change.
    fn prune_commits(
        &self,
        gc: &mut GcState,
        lsn: u64,
        dag: &mut DagState,
        prune: Prune,
    ) -> Vec<(u64, PageId)> {
        let pinned: Vec<CommitId> = {
            let pins = self.pinned_readers.lock();
            if gc.can_skip(prune, lsn, &pins) {
                return Vec::new();
            }
            pins.keys().copied().collect()
        };
        let mut dropped = roots(dag);
        let mut next_expiry_ms = u64::MAX;
        match prune {
            Prune::Nothing => {}
            Prune::Unreachable => {
                let live = dag.reachable_commits(&pinned);
                dag.commits.retain(|id, _| live.contains(&CommitId(*id)));
            }
            Prune::Before(cutoff) => {
                dag.prune_history(cutoff, &pinned);
                let times = dag.commits.values().map(|c| c.timestamp_ms);
                next_expiry_ms = times.filter(|&t| t >= cutoff).min().unwrap_or(u64::MAX);
            }
        }
        dropped.retain(|(id, _)| !dag.commits.contains_key(id));
        gc.pruned = Some(Pruned {
            how: prune,
            lsn,
            pinned,
            next_expiry_ms,
        });
        dropped
    }

    /// Free the metadata of earlier checkpoints, except for the last one. Returns how many pages.
    ///
    /// Only for GC: nobody may be reading an earlier checkpoint. The pages are used again after
    /// the next checkpoint. Until then, the free list on disk does not have them.
    fn release_old_meta(&self, ws: &mut WriteState) -> usize {
        for &pid in &ws.old_meta {
            self.cache.remove(pid);
        }
        let released = ws.old_meta.len();
        ws.freed_meta.append(&mut ws.old_meta);
        released
    }

    /// Cut unused pages off the end of the data file. Returns by how many it got smaller.
    ///
    /// Only for GC, right after [`Self::release_old_meta`].
    fn shrink_data_file(&self, ws: &mut WriteState) -> Result<usize> {
        let before = ws.superblock.next_page_id;
        // The metadata moves with each checkpoint. That can leave more unused pages at the end, but
        // not for long: it goes to the first free pages.
        loop {
            let end = ws.superblock.next_page_id;
            let last = end - 1;
            if !ws.free_pages.contains(&last) && !ws.freed_meta.contains(&last) {
                break;
            }
            ws.free_pages.append(&mut ws.freed_meta);
            sort_free_pages(&mut ws.free_pages);
            ws.free_pages.dedup();
            let unused = (ws.free_pages.iter().zip((0..end).rev()))
                .take_while(|(free, last)| *free == last)
                .count();
            ws.free_pages.drain(..unused);
            ws.superblock.next_page_id = end - unused as u64;
            // The superblocks must be durable before the file shrinks.
            self.checkpoint_locked(ws)?;
            self.release_old_meta(ws);
        }
        // Also longer if we crashed right here the last time.
        let len = ws.superblock.next_page_id * PAGE_SIZE as u64;
        if self.data_io.len()? > len {
            let _file = self.writeback.pause()?;
            let res = (self.data_io.truncate(len)).and_then(|()| self.data_io.sync());
            self.poison_on_err(res)?;
        }
        Ok(before.saturating_sub(ws.superblock.next_page_id) as usize)
    }
}

/// The ids and root pages of all commits.
fn roots(dag: &DagState) -> Vec<(u64, PageId)> {
    dag.commits
        .iter()
        .map(|(&id, c)| (id, c.root_page))
        .collect()
}

/// Pages are taken from the end. Reuse the first ones in the file, so that the end of the file
/// becomes unused over time.
fn sort_free_pages(free: &mut [PageId]) {
    free.sort_by(|a, b| b.cmp(a));
}

/// Resolves once a commit is durable. Its writes are already visible to everyone.
///
/// If this fails, the outcome is not known: the commit is visible, but gets lost if the server
/// crashes before a later write succeeds.
pub struct WalSyncFuture {
    store: KvistStore,
    commit: Option<CommitId>,
    lsn: u64,
    id: u64,
    done: bool,
}

impl WalSyncFuture {
    pub fn commit_id(&self) -> Option<CommitId> {
        self.commit
    }

    /// Block until the commit is durable.
    pub fn wait(mut self) -> Result<()> {
        let res = self.store.shared.flusher.wait(self.lsn);
        self.finish(res)
    }

    fn finish(&mut self, res: std::result::Result<(), String>) -> Result<()> {
        self.done = true;
        // The writes are visible even if they are not on disk, so listeners always get to know.
        self.store.drain_pending_notifies(self.lsn, res.is_err());
        res.map_err(|e| StoreError::Io(std::io::Error::other(e)))
    }
}

impl Future for WalSyncFuture {
    type Output = Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let flusher = &this.store.shared.flusher;
        match flusher.poll(this.id, this.lsn, cx.waker()) {
            Some(res) => Poll::Ready(this.finish(res)),
            None => Poll::Pending,
        }
    }
}

impl Drop for WalSyncFuture {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.store.shared.flusher.forget(self.id);
        if self.store.shared.has_listeners() {
            // Nobody waits for the commit any more, but its listeners still do.
            let (store, lsn) = (self.store.clone(), self.lsn);
            std::thread::spawn(move || {
                let res = store.shared.flusher.wait(lsn);
                store.drain_pending_notifies(lsn, res.is_err());
            });
        }
    }
}

/// High-concurrency, crash-safe Copy-on-Write branching key-value storage engine.
/// Parallel MVCC readers never block each other or writers; concurrent writers coalesce
/// through a pipelined WAL `pwrite` + `fsync` group-commit flusher with Early Lock Release!
#[derive(Clone)]
pub struct KvistStore {
    shared: Arc<StoreShared>,
}

/// RAII guard that keeps an MVCC commit pinned across both a `ReadSnapshot` and any streaming
/// `BTreeCursor` created from it, preventing GC from recycling pages mid-scan.
struct SnapshotPin {
    shared: Arc<StoreShared>,
    commit_id: CommitId,
}

impl Drop for SnapshotPin {
    fn drop(&mut self) {
        self.shared.unpin(self.commit_id);
    }
}

/// Pinned MVCC snapshot reader. Fully parallel-safe (`Send + Sync`): reads hit the 16-shard
/// `PageCache` directly without touching any writer lock!
pub struct ReadSnapshot {
    shared: Arc<StoreShared>,
    commit_id: CommitId,
    root_page: PageId,
    pin: Arc<SnapshotPin>,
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

    /// Estimated number of entries in `[start, end)`, exact for small ranges. See
    /// `btree_estimate_range`.
    pub fn estimate_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<u64> {
        btree_estimate_range(
            &*self.shared.data_io,
            &self.shared.cache,
            self.root_page,
            start,
            end,
        )
    }

    /// Roughly how many entries `[start, end)` holds, from about one page per tree level.
    pub fn rough_range_size(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<u64> {
        btree_rough_range_size(
            &*self.shared.data_io,
            &self.shared.cache,
            self.root_page,
            start,
            end,
        )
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

    /// Lock-free multi-core parallel prefix scan over disjoint B+Tree subtrees!
    /// Distributes subtrees across up to `available_parallelism()` CPU cores using `std::thread::scope`.
    pub fn parallel_for_each_prefix<Acc, E, Init, Fold>(
        &self,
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
        let root_page = self.root_page;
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
                        let go_on = btree_for_each_range(
                            io,
                            cache,
                            sub_root,
                            start,
                            end_ref,
                            &mut |k, v| fold_ref(&mut acc, k, v),
                        )?;
                        if !go_on {
                            break;
                        }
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

    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if prefix.is_empty() {
            return self.range(None, None);
        }
        let end = next_prefix(prefix);
        self.range(Some(prefix), end.as_deref())
    }

    /// Open a lazy O(log N)-memory streaming cursor for vectorized chunked execution!
    pub fn cursor(&self, start: Option<&[u8]>, end: Option<Vec<u8>>) -> Result<BTreeCursor> {
        BTreeCursor::with_pin(
            Arc::clone(&self.shared.data_io),
            Arc::clone(&self.shared.cache),
            self.root_page,
            start,
            end,
            Some(Arc::clone(&self.pin) as Arc<dyn std::any::Any + Send + Sync>),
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

/// Write batch builder targeting a branch.
pub struct WriteBatch {
    branch: String,
    branch_id: Option<u64>,
    second_parent: Option<CommitId>,
    ops: Vec<KvOp>,
    /// Optional O(1) key->index overlay enabled on demand (e.g. HNSW bulk mutations)
    /// to avoid O(N^2) scans and duplicate full-vector rewrites in the same batch.
    lookup_index: Option<HashMap<Vec<u8>, usize>>,
    message: String,
}

impl WriteBatch {
    pub fn new(branch: impl Into<String>) -> Self {
        Self {
            branch: branch.into(),
            branch_id: None,
            second_parent: None,
            ops: Vec::new(),
            lookup_index: None,
            message: String::new(),
        }
    }

    /// Enable an O(1) key lookup & in-place deduplication index on this batch.
    pub fn enable_lookup_index(&mut self) {
        if self.lookup_index.is_some() {
            return;
        }
        let mut idx = HashMap::with_capacity(self.ops.len());
        for (i, op) in self.ops.iter().enumerate() {
            let k = match op {
                KvOp::Put { key, .. } | KvOp::Delete { key } => key.clone(),
            };
            idx.insert(k, i);
        }
        self.lookup_index = Some(idx);
    }

    /// Returns `true` when the O(1) lookup index is active on this batch.
    pub fn has_lookup_index(&self) -> bool {
        self.lookup_index.is_some()
    }

    /// O(1) lookup of the latest staged mutation for `key` when `enable_lookup_index()` is active.
    pub fn get_indexed(&self, key: &[u8]) -> Option<Option<&[u8]>> {
        let idx = *self.lookup_index.as_ref()?.get(key)?;
        match &self.ops[idx] {
            KvOp::Put { value, .. } => Some(Some(value.as_slice())),
            KvOp::Delete { .. } => Some(None),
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
        self.lookup_index = None;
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
        let key = key.into();
        let value = value.into();
        if let Some(ref mut idx) = self.lookup_index {
            if let Some(&pos) = idx.get(&key) {
                self.ops[pos] = KvOp::Put { key, value };
                return self;
            }
            let pos = self.ops.len();
            idx.insert(key.clone(), pos);
        }
        self.ops.push(KvOp::Put { key, value });
        self
    }

    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        let key = key.into();
        if let Some(ref mut idx) = self.lookup_index {
            if let Some(&pos) = idx.get(&key) {
                self.ops[pos] = KvOp::Delete { key };
                return self;
            }
            let pos = self.ops.len();
            idx.insert(key.clone(), pos);
        }
        self.ops.push(KvOp::Delete { key });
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

    pub fn into_ops(self) -> Vec<KvOp> {
        self.ops
    }
}

impl KvistStore {
    /// Open (or create) the database in `dir`. Fails with [`StoreError::Locked`] if another
    /// process has it open.
    pub fn open(dir: impl AsRef<Path>, config: StoreConfig) -> Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let lock = DirLock::acquire(dir)?;
        let data_io: Arc<dyn StorageIo> = Arc::new(OsFileIo::open(dir.join("kvist.data"))?);
        let wal_io: Arc<dyn StorageIo> = Arc::new(OsFileIo::open(dir.join("kvist.wal"))?);
        sync_dir(dir)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        Self::open_locked(data_io, wal_io, clock, config, Some(lock), false)
    }

    pub fn open_with_io(
        data_io: Arc<dyn StorageIo>,
        wal_io: Arc<dyn StorageIo>,
        clock: Arc<dyn Clock>,
        config: StoreConfig,
    ) -> Result<Self> {
        Self::open_locked(data_io, wal_io, clock, config, None, false)
    }

    /// Open a store with custom I/O backends while holding an exclusive [`DirLock`].
    pub fn open_with_io_and_lock(
        data_io: Arc<dyn StorageIo>,
        wal_io: Arc<dyn StorageIo>,
        clock: Arc<dyn Clock>,
        config: StoreConfig,
        dir_lock: Arc<DirLock>,
    ) -> Result<Self> {
        Self::open_locked(data_io, wal_io, clock, config, Some(dir_lock), false)
    }

    /// Open an existing database directory in read-only mode without taking the exclusive writer
    /// lock. Used by read replicas whose underlying file is atomically replaced via rename.
    pub fn open_read_only(dir: impl AsRef<Path>, config: StoreConfig) -> Result<Self> {
        let dir = dir.as_ref();
        let data_io: Arc<dyn StorageIo> =
            Arc::new(OsFileIo::open_read_only(dir.join("kvist.data"))?);
        let wal_path = dir.join("kvist.wal");
        let wal_io: Arc<dyn StorageIo> = if wal_path.exists() {
            Arc::new(OsFileIo::open_read_only(wal_path)?)
        } else {
            Arc::new(crate::io::SimIo::new())
        };
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        Self::open_locked(data_io, wal_io, clock, config, None, true)
    }

    fn open_locked(
        data_io: Arc<dyn StorageIo>,
        wal_io: Arc<dyn StorageIo>,
        clock: Arc<dyn Clock>,
        config: StoreConfig,
        dir_lock: Option<Arc<DirLock>>,
        read_only: bool,
    ) -> Result<Self> {
        let cache = Arc::new(PageCache::new(config.cache_pages));
        let data_pages = data_io.len()? / PAGE_SIZE as u64;
        let found = Superblock::load_latest(&*data_io)?;
        // The first checkpoint of a new database writes less than this, and there is no log yet.
        let lost_superblocks =
            found.is_none() && (data_pages > FIRST_DATA_PAGE + 1 || wal_io.len()? > 0);
        let (superblock, mut dag, current_meta_page) = if let Some(sb) = found {
            if sb.next_page_id > data_pages + MAX_UNWRITTEN_PAGES {
                return Err(StoreError::CorruptSuperblock(format!(
                    "{} pages in a file of {data_pages}",
                    sb.next_page_id
                )));
            }
            // Like the records in `WalReader::into_wal`: the last process may have written this
            // without being able to sync it.
            if !read_only {
                sb.write_to(&*data_io)?;
                data_io.sync()?;
            }
            let (page, len) = (sb.dag_meta_page, sb.dag_meta_len as usize);
            let dag = DagState::decode(&read_meta_blob(&*data_io, &cache, page, len)?)?;
            check_dag(&dag, sb.next_page_id)?;
            (sb, dag, page)
        } else {
            (Superblock::initial(), DagState::initial(clock.now_ms()), 0)
        };

        // Heal databases checkpointed before live metadata pages were kept off the free list. A page
        // that is on it twice, or that is also handed out as a new one, would get two uses.
        let mut unusable = HashSet::new();
        collect_reachable_pages(&*data_io, &cache, current_meta_page, &mut unusable)?;
        let allocated = FIRST_DATA_PAGE..superblock.next_page_id;
        let meta_pages = unusable.iter().copied().collect();
        dag.free_pages
            .retain(|pid| allocated.contains(pid) && unusable.insert(*pid));

        let ckpt_lsn = superblock.wal_checkpoint_lsn;
        // Replaying the log changes the one in memory.
        let on_disk = superblock.clone();
        let flusher = Flusher::new(Arc::clone(&wal_io));
        let ws = WriteState {
            free_pages: std::mem::take(&mut dag.free_pages),
            superblock,
            // Set after replaying it.
            wal: Wal::new(ckpt_lsn + 1, 0),
            next_tx_id: 1,
            meta_pages,
            old_meta: Vec::new(),
            freed_meta: Vec::new(),
        };

        let init_main_root = dag
            .branches
            .get("main")
            .and_then(|b| dag.commits.get(&b.head.0))
            .map(|c| c.root_page)
            .unwrap_or(0);
        let writeback =
            Writeback::new(Arc::clone(&cache), Arc::clone(&data_io), config.cache_pages);
        let core = Arc::new(StoreCore {
            flusher,
            writeback,
            data_io,
            wal_io,
            clock,
            history_retention_ms: AtomicU64::new(retention_ms(config.history_retention)),
            config,
            cache,
            dag: RwLock::new(dag),
            pinned_readers: Mutex::default(),
            point_reads: PointReads(Default::default()),
            gc_lock: RwLock::default(),
            checkpoint_lock: Mutex::new(()),
            write_state: Mutex::new(ws),
            main_root_page: AtomicU64::new(init_main_root),
            locks: Arc::new(LockTable::new()),
            implicit_rowid_seq: AtomicU64::new(0),
            commit_listeners: RwLock::new(Vec::new()),
            sequences: Mutex::default(),
            counters: Mutex::default(),
            poisoned: OnceLock::new(),
            _dir_lock: dir_lock,
            commit_event_listeners: RwLock::new(Vec::new()),
            commit_store_event_listeners: RwLock::new(Vec::new()),
            pending_notifies: Mutex::new(BTreeMap::new()),
            dispatch: ReentrantMutex::default(),
            has_commit_listeners: AtomicBool::new(false),
            has_commit_event_listeners: AtomicBool::new(false),
            branch_delete_listeners: RwLock::new(Vec::new()),
            branch_deletes: AtomicU64::new(0),
            reactive: Arc::new(ReactiveRegistry::new()),
        });
        let shared = Arc::new(StoreShared {
            checkpointer: Checkpointer::default(),
            core,
        });

        let mut max_wal_rowid = 0u64;
        let mut replaying = false;
        {
            let mut guard = shared.write_state.lock();
            let mut reader = WalReader::new(&*shared.wal_io, ckpt_lsn)?;
            while let Some(rec) = reader.next_record()? {
                if rec.lsn > ckpt_lsn {
                    // The reader makes sure that there are no gaps after this record.
                    if !std::mem::replace(&mut replaying, true) && rec.lsn != ckpt_lsn + 1 {
                        return Err(StoreError::CorruptSuperblock(format!(
                            "the data file ends at LSN {ckpt_lsn}, but the log starts at {}",
                            rec.lsn
                        )));
                    }
                    // Track any implicit rowid keys replayed from WAL so a crash before
                    // checkpoint cannot hand out a duplicate rowid on restart (even with a
                    // stationary clock).
                    if let WalOp::CommitBatch { ops, .. } | WalOp::CommitMergeBatch { ops, .. } =
                        &rec.op
                    {
                        for kv in ops {
                            if let KvOp::Put { key, .. } = kv {
                                let stripped = strip_database_prefix(key);
                                if stripped.len() == 14
                                    && stripped[0] == 0x02
                                    && stripped[5] == 0x02
                                {
                                    let pk =
                                        (u64::from_be_bytes(stripped[6..14].try_into().unwrap())
                                            ^ (1u64 << 63))
                                            as i64;
                                    if pk > 0 && (pk as u64) < (1u64 << 62) {
                                        max_wal_rowid =
                                            max_wal_rowid.max((pk as u64).saturating_add(1));
                                    }
                                }
                            }
                        }
                    }
                    shared.apply_op_locked(&mut guard, &rec.op, false)?;
                    if !read_only {
                        shared.writeback.throttle();
                    }
                }
            }
            if lost_superblocks && !replaying {
                return Err(StoreError::CorruptSuperblock(
                    "no valid superblock, but this is not a new database".into(),
                ));
            }
            // The last checkpoint may not have come to this, and the next line can cut the log.
            if !read_only && on_disk.generation > 0 && reader.last_lsn().is_some() {
                on_disk.write_copy_to(&*shared.data_io)?;
                shared.data_io.sync()?;
            }
            let is_brand_new = guard.superblock.generation == 0 && reader.last_lsn().is_none();
            guard.wal = reader.into_wal(read_only)?;
            shared.flusher.mark_synced(guard.wal.current_lsn());
            if is_brand_new && !read_only {
                shared.checkpoint_locked(&mut guard)?;
            }
        }
        if read_only {
            let _ = shared.poisoned.set("store opened read-only".into());
        }

        // Start after every existing commit, persisted watermark, and replayed WAL rowid, so a
        // clock that stood still or went back since the last run cannot hand out duplicate rowids.
        let (last_commit_ms, dag_rowid_floor) = {
            let dag = shared.dag.read();
            (
                dag.commits.values().map(|c| c.timestamp_ms).max(),
                dag.next_implicit_rowid,
            )
        };
        let rowid_ms = shared
            .clock
            .now_ms()
            .max(last_commit_ms.unwrap_or(0).saturating_add(1));
        let time_floor = ((rowid_ms & 0x0000_1FFF_FFFF_FFFF) << 16) | 1;
        shared.implicit_rowid_seq.store(
            time_floor.max(dag_rowid_floor).max(max_wal_rowid),
            Ordering::Relaxed,
        );

        Ok(Self { shared })
    }

    /// Apply `op` and add it to the WAL. The result resolves once it is durable.
    ///
    /// `validate` runs first, under the writer lock: nothing can commit between it and the apply.
    /// `on_applied` runs as soon as the writes are visible, long before they are on disk (Early
    /// Lock Release): whoever builds on them gets a later place in the WAL.
    fn stage<E: From<StoreError>>(
        &self,
        mut op: WalOp,
        validate: impl FnOnce(&mut WalOp) -> std::result::Result<(), E>,
        on_applied: impl FnOnce(),
    ) -> std::result::Result<WalSyncFuture, E> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let shared = &*self.shared;
        let sync = shared.config.sync_wal_on_commit;
        let (commit, lsn, wal_bytes) = {
            let mut ws = shared.write_state.lock();
            shared.check_writable()?;
            validate(&mut op)?;
            Wal::check_wal_op_size(&op)?;
            // After `validate`, which may still change the ops.
            let notify_meta = shared.notify_meta(&op);
            let commit = shared.apply_op_locked(&mut ws, &op, true)?;
            let lsn = if sync {
                let appended = shared.flusher.append(&mut ws.wal, &op);
                shared.poison_on_err(appended)?
            } else {
                let appended = ws.wal.append_batch(&*shared.wal_io, &[op], false);
                let lsn = shared.poison_on_err(appended)?;
                shared.flusher.mark_synced(lsn);
                lsn
            };
            // Under `write_state`, so that notifications are queued in the order of the commits.
            if let (Some(mut pending), Some(commit)) = (notify_meta, commit) {
                pending.commit_id = commit;
                shared.pending_notifies.lock().insert(lsn, pending);
            }
            (commit, lsn, ws.wal.write_offset())
        };
        on_applied();
        if sync {
            shared.flusher.flush();
        }
        shared.maybe_auto_checkpoint(wal_bytes)?;
        shared.writeback.throttle();
        Ok(WalSyncFuture {
            store: self.clone(),
            commit,
            lsn,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            done: false,
        })
    }

    /// Tell the listeners about all commits up to `up_to_lsn`, in order.
    fn drain_pending_notifies(&self, up_to_lsn: u64, force_resync: bool) {
        if !self.shared.has_listeners() {
            return;
        }
        let dispatch = self.shared.dispatch.lock();
        {
            let mut pending = self.shared.pending_notifies.lock();
            let later = pending.split_off(&up_to_lsn.saturating_add(1));
            let ready = std::mem::replace(&mut *pending, later).into_values();
            dispatch.queue.borrow_mut().extend(ready.map(|mut p| {
                if force_resync {
                    p.written_keys.clear();
                    p.full_branch_invalidation = true;
                }
                p
            }));
        }
        if dispatch.running.replace(true) {
            // A listener made this commit. The loop below, further up the stack, goes on with it.
            return;
        }
        struct Running<'a>(&'a Cell<bool>);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _running = Running(&dispatch.running);
        loop {
            let Some(item) = dispatch.queue.borrow_mut().pop_front() else {
                return;
            };
            self.call_listeners(item);
        }
    }

    fn call_listeners(&self, item: PendingNotify) {
        // Copied, so that a listener can register others.
        let listeners = self.shared.commit_listeners.read().clone();
        for cb in &listeners {
            cb(&item.branch, item.commit_id);
        }
        let ev = CommitEvent {
            branch: item.branch,
            commit_id: item.commit_id,
            timestamp_ms: item.timestamp_ms,
            written_keys: item.written_keys,
            full_branch_invalidation: item.full_branch_invalidation,
        };
        let listeners = self.shared.commit_event_listeners.read().clone();
        for cb in &listeners {
            cb(&ev);
        }
        let listeners = self.shared.commit_store_event_listeners.read().clone();
        for cb in &listeners {
            cb(self, &ev);
        }
    }

    fn execute_wal_op(&self, op: WalOp) -> Result<Option<CommitId>> {
        let staged = self.stage(op, |_| Ok::<_, StoreError>(()), || {})?;
        let commit = staged.commit;
        staged.wait()?;
        Ok(commit)
    }

    // ---- Lock-Free Parallel MVCC Read API ----

    pub fn read_branch(&self, branch: &str) -> Result<ReadSnapshot> {
        let dag = self.shared.dag.read();
        let head = dag.branch(branch)?.head;
        self.shared.pin(&dag, head)
    }

    /// Snapshot of the branch head plus the exact catalog version it corresponds to.
    pub fn read_branch_versioned(&self, branch: &str) -> Result<(ReadSnapshot, u64)> {
        // Writers bump the version while holding the DAG lock exclusively.
        let dag = self.shared.dag.read();
        let b = dag.branch(branch)?;
        Ok((self.shared.pin(&dag, b.head)?, b.catalog.get()))
    }

    pub fn read_commit(&self, commit: CommitId) -> Result<ReadSnapshot> {
        let dag = self.shared.dag.read();
        self.shared.pin(&dag, commit)
    }

    pub fn read_snapshot(&self, snapshot_name: &str) -> Result<ReadSnapshot> {
        let dag = self.shared.dag.read();
        let commit = dag
            .snapshots
            .get(snapshot_name)
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_name.to_string()))?
            .commit;
        self.shared.pin(&dag, commit)
    }

    pub fn read_branch_as_of(&self, branch: &str, timestamp_ms: u64) -> Result<ReadSnapshot> {
        let dag = self.shared.dag.read();
        let commit = dag.commit_at(branch, timestamp_ms)?;
        self.shared.pin(&dag, commit)
    }

    fn head_root(&self, branch: &str) -> Result<PageId> {
        if branch == "main" {
            return Ok(self.shared.main_root_page.load(Ordering::Acquire));
        }
        let dag = self.shared.dag.read();
        Ok(dag.commit(dag.branch(branch)?.head)?.root_page)
    }

    /// Lock-free parallel point lookup (zero `pinned_readers` Mutex contention across threads!).
    pub fn get(&self, branch: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let _reading = self.shared.point_reads.enter();
        let root_page = self.head_root(branch)?;
        btree_get(&*self.shared.data_io, &self.shared.cache, root_page, key)
    }

    /// Zero-copy lock-free point lookup passing `&[u8]` straight from the 4KB leaf page!
    pub fn get_with<R>(
        &self,
        branch: &str,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let _reading = self.shared.point_reads.enter();
        let root_page = self.head_root(branch)?;
        btree_get_with(&*self.shared.data_io, &self.shared.cache, root_page, key, f)
    }

    /// Zero-copy lock-free streaming prefix scan on a branch's current head!
    pub fn for_each_prefix_on<E>(
        &self,
        branch: &str,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), std::result::Result<StoreError, E>> {
        let snap = self.read_branch(branch).map_err(Ok)?;
        let end = next_prefix(prefix);
        let _ = btree_for_each_range(
            &*self.shared.data_io,
            &self.shared.cache,
            snap.root_page,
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
        self.read_branch(branch)
            .map_err(Ok)?
            .parallel_for_each_prefix(prefix, init, fold)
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

    /// Take the next value of a counter, never below `floor` (its persisted position).
    /// Values are unique across all sessions on `branch`, committed or not.
    pub fn counter_next(&self, branch: &str, key: &[u8], floor: u64) -> u64 {
        let mut map = self.shared.counters.lock();
        let next = map
            .entry((branch.to_string(), key.to_vec()))
            .or_insert(floor);
        let v = (*next).max(floor);
        *next = v + 1;
        v
    }

    /// Change the state of a SQL sequence for all sessions on `branch` at once, whatever becomes
    /// of their transactions. `initial` is used if it has none yet. The caller has to persist the
    /// new state with its next commit. If `f` fails, nothing changes.
    pub fn update_sequence<R, E: From<StoreError>>(
        &self,
        branch: &str,
        key: &[u8],
        initial: SequenceState,
        f: impl FnOnce(&mut SequenceState) -> std::result::Result<R, E>,
    ) -> std::result::Result<R, E> {
        let (branch_id, head) = {
            let dag = self.shared.dag.read();
            let b = dag.branch(branch)?;
            (b.id, b.head)
        };
        let change = |current: Option<SequenceState>| -> std::result::Result<_, E> {
            let mut state = current.unwrap_or(initial);
            let result = f(&mut state)?;
            state.descends = initial.descends;
            state.changed_by(branch_id);
            Ok((state, result))
        };
        // Only a commit can have changed what is stored.
        let mut map = self.shared.sequences.lock();
        if let Some(live) = map.get_mut(branch).and_then(|m| m.get_mut(key))
            && live.1 == head
        {
            let (state, result) = change(Some(live.0))?;
            live.0 = state;
            return Ok(result);
        }
        drop(map);
        let stored = self.get(branch, key)?;
        let stored = stored.and_then(|raw| SequenceState::decode(&raw));
        let mut map = self.shared.sequences.lock();
        let states = map.entry(branch.to_string()).or_default();
        let live = states.get(key).map(|l| l.0);
        let (state, result) = change(combined(live, stored))?;
        states.insert(key.to_vec(), (state, head));
        Ok(result)
    }

    /// The state of a SQL sequence, unless it still has its initial one.
    pub fn sequence_state(&self, branch: &str, key: &[u8]) -> Result<Option<SequenceState>> {
        let stored = self.get(branch, key)?;
        let stored = stored.and_then(|raw| SequenceState::decode(&raw));
        let map = self.shared.sequences.lock();
        let live = map.get(branch).and_then(|states| states.get(key));
        Ok(combined(live.map(|l| l.0), stored))
    }

    /// Identifies a session to `lock_row` and `advisory_lock`.
    pub fn new_lock_owner() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// Acquire an exclusive per-row lock for `READ COMMITTED` EvalPlanQual updates, waiting as long
    /// as `keep_waiting` allows. `owner` must not hold the lock already.
    /// Released automatically when the returned `RowLockGuard` is dropped (on `COMMIT`/`ROLLBACK`).
    pub fn lock_row<E: From<StoreError>>(
        &self,
        branch_id: u64,
        key: &[u8],
        owner: u64,
        keep_waiting: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<RowLockGuard, E> {
        let key = LockKey::new(branch_id, key);
        self.shared.locks.lock(key, owner, keep_waiting)
    }

    /// Like `lock_row`, but without blocking the thread.
    pub fn lock_row_async(&self, branch_id: u64, key: &[u8], owner: u64) -> RowLockFuture {
        let table = Arc::clone(&self.shared.locks);
        RowLockFuture::new(table, LockKey::new(branch_id, key), owner)
    }

    /// Like `lock_row`, but returns `None` instead of waiting.
    pub fn try_lock_row(&self, branch_id: u64, key: &[u8], owner: u64) -> Option<RowLockGuard> {
        let key = LockKey::new(branch_id, key);
        self.shared.locks.try_lock(&key, owner)
    }

    /// Keys of all rows of a branch that someone other than `owner` has locked.
    pub fn rows_locked_by_others(&self, branch_id: u64, owner: u64) -> Vec<Vec<u8>> {
        self.shared.locks.locked_by_others(branch_id, owner)
    }

    /// Take an advisory lock for the session, or for the transaction (`for_tx`). Waits as long as
    /// `keep_waiting` allows.
    pub fn advisory_lock<E: From<StoreError>>(
        &self,
        key: &AdvisoryKey,
        owner: u64,
        for_tx: bool,
        keep_waiting: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        (self.shared.locks).lock_advisory(key, owner, for_tx, keep_waiting)
    }

    pub fn try_advisory_lock(&self, key: &AdvisoryKey, owner: u64, for_tx: bool) -> bool {
        self.shared.locks.try_lock_advisory(key, owner, for_tx)
    }

    /// Release a session lock once. Returns whether `owner` had it.
    pub fn advisory_unlock(&self, key: &AdvisoryKey, owner: u64) -> bool {
        self.shared.locks.unlock_advisory(key, owner)
    }

    pub fn advisory_unlock_all(&self, owner: u64) {
        self.shared.locks.unlock_advisory_session(owner);
    }

    /// The advisory locks that `owner` took for its transaction, and how often.
    pub fn advisory_locks_of_xact(&self, owner: u64) -> Vec<(AdvisoryKey, u32)> {
        self.shared.locks.advisory_of_tx(owner)
    }

    /// Release what `owner` took for its transaction, except what `advisory_locks_of_xact`
    /// returned earlier.
    pub fn advisory_unlock_xact(&self, owner: u64, keep: &[(AdvisoryKey, u32)]) {
        self.shared.locks.unlock_advisory_tx(owner, keep);
    }

    pub fn commit(&self, batch: WriteBatch) -> Result<CommitId> {
        self.commit_with_elr(batch, || {})
    }

    /// Commit `batch`. `on_applied` runs as soon as the writes are visible, before they are on disk.
    pub fn commit_with_elr(
        &self,
        batch: WriteBatch,
        on_applied: impl FnOnce(),
    ) -> Result<CommitId> {
        self.commit_validated(batch, |_, _| Ok(()), on_applied)
    }

    /// Commit `batch` only if `validate` accepts it. `validate` sees the current branch head and
    /// may rewrite the batch; no other commit can land between the check and the apply.
    pub fn commit_validated<E: From<StoreError>>(
        &self,
        batch: WriteBatch,
        validate: impl FnOnce(&ReadSnapshot, &mut Vec<KvOp>) -> std::result::Result<(), E>,
        on_applied: impl FnOnce(),
    ) -> std::result::Result<CommitId, E> {
        let (commit, staged) = self.stage_commit(batch, validate, on_applied)?;
        staged.wait()?;
        Ok(commit)
    }

    /// Like `commit_validated`, but returns as soon as the writes are visible. Wait for the future
    /// before telling anyone that the commit succeeded.
    pub fn stage_commit<E: From<StoreError>>(
        &self,
        batch: WriteBatch,
        validate: impl FnOnce(&ReadSnapshot, &mut Vec<KvOp>) -> std::result::Result<(), E>,
        on_applied: impl FnOnce(),
    ) -> std::result::Result<(CommitId, WalSyncFuture), E> {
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
        let check = |op: &mut WalOp| {
            if let Some((name, id)) = expect_branch
                && self.branch_id(&name) != Some(id)
            {
                return Err(StoreError::BranchNotFound(name).into());
            }
            match op {
                WalOp::CommitBatch { branch, ops, .. }
                | WalOp::CommitMergeBatch { branch, ops, .. } => {
                    validate(&self.read_branch(branch)?, ops)
                }
                _ => Ok(()),
            }
        };
        let staged = self.stage(wal_op, check, on_applied)?;
        let commit = staged.commit.expect("a batch always makes a commit");
        Ok((commit, staged))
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
        let from_commit = self.commit_at_time(from_branch, timestamp_ms)?;
        let ts = self.shared.clock.now_ms();
        self.create_branch_at_commit(name, from_commit, ts)
    }

    fn commit_at_time(&self, branch: &str, timestamp_ms: u64) -> Result<CommitId> {
        let dag = self.shared.dag.read();
        let found = dag.commit_at(branch, timestamp_ms)?;
        // `commit_at` falls back to the oldest commit, which is usually an empty database.
        let oldest_ms = dag.commit(found)?.timestamp_ms;
        if oldest_ms > timestamp_ms {
            return Err(StoreError::BeforeHistory {
                branch: branch.to_string(),
                oldest_ms,
            });
        }
        Ok(found)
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
        self.delete_branch_if_id(name, None)
    }

    /// Current persisted/in-memory implicit rowid watermark (for keyless tables).
    pub fn implicit_rowid_floor(&self) -> u64 {
        self.shared.implicit_rowid_seq.load(Ordering::Acquire)
    }

    /// Advance the implicit rowid watermark to at least `floor` (e.g. after archive restore)
    /// so subsequent keyless-table inserts can never collide with imported rowids.
    pub fn advance_implicit_rowid_floor(&self, floor: u64) {
        self.shared
            .implicit_rowid_seq
            .fetch_max(floor, Ordering::AcqRel);
        let mut dag = self.shared.dag.write();
        if floor > dag.next_implicit_rowid {
            dag.next_implicit_rowid = floor;
        }
    }

    /// Atomically delete `name` only if its immutable branch ID matches `expected_branch_id`
    /// (when `Some`), preventing concurrent delete+recreate races from deleting a replacement.
    pub fn delete_branch_if_id(&self, name: &str, expected_branch_id: Option<u64>) -> Result<()> {
        let staged = self.stage(
            WalOp::DeleteBranch {
                name: name.to_string(),
            },
            |_op| {
                if let Some(exp) = expected_branch_id {
                    let dag = self.shared.dag.read();
                    let info = dag.branch(name)?;
                    if info.id != exp {
                        return Err(StoreError::BranchNotFound(name.to_string()));
                    }
                }
                Ok(())
            },
            || {},
        )?;
        staged.wait()?;
        let listeners = self.shared.branch_delete_listeners.read().clone();
        for cb in &listeners {
            cb(name);
        }
        Ok(())
    }

    /// Atomically publish `source`'s final B+Tree root as ONE single commit on `target`.
    /// When `create_target` is false and `keep_parent` is true, preserves `target`'s prior head
    /// as the commit parent so child-branch LCA/merge and pre-restore PITR remain intact.
    pub fn publish_branch_root(
        &self,
        target: &str,
        expected_target_id: Option<u64>,
        source: &str,
        create_target: bool,
        keep_parent: bool,
        message: impl Into<String>,
    ) -> Result<CommitId> {
        let ts = self.shared.clock.now_ms();
        let staged = self.stage(
            WalOp::PublishBranchRoot {
                target: target.to_string(),
                source: source.to_string(),
                create_target,
                keep_parent,
                timestamp_ms: ts,
                message: message.into(),
            },
            |_op| {
                if !create_target && let Some(exp) = expected_target_id {
                    let dag = self.shared.dag.read();
                    let info = dag.branch(target)?;
                    if info.id != exp {
                        return Err(StoreError::BranchNotFound(target.to_string()));
                    }
                }
                Ok(())
            },
            || {},
        )?;
        let cid = staged.commit;
        staged.wait()?;
        Ok(cid.unwrap())
    }

    pub fn reset_branch(&self, name: &str, to_commit: CommitId) -> Result<()> {
        self.execute_wal_op(WalOp::ResetBranch {
            name: name.to_string(),
            to_commit,
        })?;
        Ok(())
    }

    pub fn reset_branch_to_branch(&self, name: &str, source_branch: &str) -> Result<()> {
        self.reset_branch_to_branch_if_id(name, None, source_branch)
    }

    /// Atomically reset `name` to `source_branch`'s head only if `name`'s immutable branch ID
    /// matches `expected_target_id` (when `Some`), checked under `write_state`.
    pub fn reset_branch_to_branch_if_id(
        &self,
        name: &str,
        expected_target_id: Option<u64>,
        source_branch: &str,
    ) -> Result<()> {
        let to_commit = self.shared.dag.read().branch(source_branch)?.head;
        let staged = self.stage(
            WalOp::ResetBranch {
                name: name.to_string(),
                to_commit,
            },
            |_op| {
                if let Some(exp) = expected_target_id {
                    let dag = self.shared.dag.read();
                    let info = dag.branch(name)?;
                    if info.id != exp {
                        return Err(StoreError::BranchNotFound(name.to_string()));
                    }
                }
                Ok(())
            },
            || {},
        )?;
        staged.wait()?;
        Ok(())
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
        self.restore_snapshot_if_id(snapshot, target_branch, None)
    }

    /// Atomically restore `snapshot` onto `target_branch` only if its immutable branch ID matches
    /// `expected_target_id` (when `Some`), validated under `write_state`.
    ///
    /// This is a new commit, like all restores: what it undoes stays in the history.
    pub fn restore_snapshot_if_id(
        &self,
        snapshot: &str,
        target_branch: &str,
        expected_target_id: Option<u64>,
    ) -> Result<CommitId> {
        let find = || {
            let dag = self.shared.dag.read();
            let found = dag.snapshots.get(snapshot).map(|s| s.commit);
            found.ok_or_else(|| StoreError::SnapshotNotFound(snapshot.to_string()))
        };
        let message = format!("restore snapshot {snapshot}");
        self.restore_commit(target_branch, expected_target_id, message, find)
    }

    /// Give `target_branch` the content that `source_branch` had at `timestamp_ms`.
    pub fn restore_branch_at_time(
        &self,
        target_branch: &str,
        expected_target_id: Option<u64>,
        source_branch: &str,
        timestamp_ms: u64,
    ) -> Result<CommitId> {
        let message = format!("restore {source_branch} at {timestamp_ms}");
        self.restore_commit(target_branch, expected_target_id, message, || {
            self.commit_at_time(source_branch, timestamp_ms)
        })
    }

    /// `find` runs under `write_state`, so that the commit it finds cannot be pruned meanwhile.
    fn restore_commit(
        &self,
        branch: &str,
        expected_id: Option<u64>,
        message: String,
        find: impl FnOnce() -> Result<CommitId>,
    ) -> Result<CommitId> {
        let op = WalOp::RestoreCommit {
            branch: branch.to_string(),
            commit: CommitId(0),
            timestamp_ms: self.shared.clock.now_ms(),
            message,
        };
        let staged = self.stage(
            op,
            |op| {
                let id = self.shared.dag.read().branch(branch)?.id;
                if expected_id.is_some_and(|expected| expected != id) {
                    return Err(StoreError::BranchNotFound(branch.to_string()));
                }
                if let WalOp::RestoreCommit { commit, .. } = op {
                    *commit = find()?;
                }
                Ok(())
            },
            || {},
        )?;
        let cid = staged.commit;
        staged.wait()?;
        Ok(cid.expect("a restore always makes a commit"))
    }

    pub fn diff_branches(
        &self,
        branch_a: &str,
        branch_b: &str,
    ) -> Result<(Vec<DiffEntry>, DiffStats)> {
        self.diff_snapshots(
            &self.read_branch(branch_a)?,
            &self.read_branch(branch_b)?,
            DiffRange::default(),
        )
    }

    pub fn diff_commits(&self, a: CommitId, b: CommitId) -> Result<(Vec<DiffEntry>, DiffStats)> {
        self.diff_snapshots(
            &self.read_commit(a)?,
            &self.read_commit(b)?,
            DiffRange::default(),
        )
    }

    /// The keys in `range` that differ. Reads only the parts of both trees that can hold them.
    pub fn diff_snapshots(
        &self,
        a: &ReadSnapshot,
        b: &ReadSnapshot,
        range: DiffRange<'_>,
    ) -> Result<(Vec<DiffEntry>, DiffStats)> {
        btree_diff(
            &*self.shared.data_io,
            &self.shared.cache,
            a.root_page,
            b.root_page,
            range,
        )
    }

    /// The commit a merge between two branches would use as its base.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<CommitId> {
        let dag = self.shared.dag.read();
        dag.find_lca(dag.branch(a)?.head, dag.branch(b)?.head)
    }

    pub fn preview_merge(
        &self,
        source: &str,
        target: &str,
    ) -> Result<(CommitId, Vec<DiffEntry>, Vec<MergeConflict>)> {
        let (lca, base, tgt, src) = {
            let dag = self.shared.dag.read();
            let src_head = dag.branch(source)?.head;
            let tgt_head = dag.branch(target)?.head;
            let lca = dag.find_lca(tgt_head, src_head)?;
            (
                lca,
                self.shared.pin(&dag, lca)?,
                self.shared.pin(&dag, tgt_head)?,
                self.shared.pin(&dag, src_head)?,
            )
        };

        let (diff_tgt, _) = self.diff_snapshots(&base, &tgt, DiffRange::default())?;
        let (diff_src, _) = self.diff_snapshots(&base, &src, DiffRange::default())?;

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

    /// Merge exactly these two commits. `None` if either branch has moved on since.
    pub fn merge_branch_at(
        &self,
        (source, source_head): (&str, CommitId),
        (target, target_head): (&str, CommitId),
        strategy: MergeStrategy,
    ) -> Result<Option<CommitId>> {
        let op = WalOp::MergeBranch {
            source: source.to_string(),
            target: target.to_string(),
            strategy,
            timestamp_ms: self.shared.clock.now_ms(),
        };
        let mut moved = false;
        let check = |_: &mut WalOp| {
            moved = self.branch_head(source)? != source_head
                || self.branch_head(target)? != target_head;
            match moved {
                true => Err(StoreError::MergeConflict { count: 0 }),
                false => Ok(()),
            }
        };
        let res = self.stage(op, check, || {});
        if moved {
            return Ok(None);
        }
        let staged = res?;
        let commit = staged.commit;
        staged.wait()?;
        Ok(commit)
    }

    // ---- Introspection, Checkpointing & Epoch GC ----

    pub fn branch_info(&self, branch: &str) -> Option<BranchInfo> {
        self.shared.dag.read().branches.get(branch).cloned()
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

    /// Number of commits in the history of `branch`, and the newest one. Counts up to `limit`.
    pub fn commit_count(&self, branch: &str, limit: usize) -> Result<(usize, CommitNode)> {
        let dag = self.shared.dag.read();
        let head = dag.commit(dag.branch(branch)?.head)?;
        let mut count = 1;
        let mut cur = head.parent;
        while let Some(cid) = cur.filter(|_| count < limit) {
            cur = dag.commit(cid)?.parent;
            count += 1;
        }
        Ok((count, head.clone()))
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

    /// True if `commit` is the head of `branch`, was that before a restore, or is an ancestor.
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
            stack.extend(dag.undone.get(&cid));
        }
        Ok(false)
    }

    /// The newest `limit` commits of all branches, newest first.
    pub fn latest_commits(&self, limit: usize) -> Vec<CommitNode> {
        let dag = self.shared.dag.read();
        dag.commits.values().rev().take(limit).cloned().collect()
    }

    /// Time of the oldest commit that is still kept. Ignores commits without a time.
    pub fn oldest_commit_ms(&self) -> Option<u64> {
        let dag = self.shared.dag.read();
        // Not simply the first commit: the clock may have been set back.
        let times = dag.commits.values().map(|c| c.timestamp_ms);
        times.filter(|ms| *ms > 0).min()
    }

    pub fn branch_head(&self, branch: &str) -> Result<CommitId> {
        Ok(self.shared.dag.read().branch(branch)?.head)
    }

    /// Wait until everything that is visible now is on disk. Commits are visible a bit earlier.
    pub fn wait_durable(&self) -> Result<()> {
        // A writer holds this until its commit is in the log.
        drop(self.shared.write_state.lock());
        self.shared.sync_wal()
    }

    pub fn checkpoint(&self) -> Result<()> {
        let running = self.shared.checkpoint_lock.lock();
        drop(self.shared.checkpoint(&running)?);
        Ok(())
    }

    pub fn gc_pages(&self, prune_unreachable_commits: bool) -> Result<usize> {
        let prune = if prune_unreachable_commits {
            Prune::Unreachable
        } else {
            Prune::Nothing
        };
        let report = self.shared.collect_garbage(prune)?;
        Ok(report.pages_freed)
    }

    /// Change [`StoreConfig::history_retention`] on an open store.
    pub fn set_history_retention(&self, keep: Option<Duration>) {
        self.shared
            .history_retention_ms
            .store(retention_ms(keep), Ordering::Relaxed);
    }

    /// Drop history older than the configured retention and make its pages reusable.
    pub fn vacuum(&self) -> Result<VacuumReport> {
        let keep_ms = self.shared.history_retention_ms.load(Ordering::Relaxed);
        self.shared.collect_garbage(match keep_ms {
            u64::MAX => Prune::Nothing,
            keep_ms => Prune::Before(self.shared.clock.now_ms().saturating_sub(keep_ms)),
        })
    }

    /// Write a checkpoint, if there is anything new, and read it for a backup or a replica.
    pub fn read_checkpoint(&self) -> Result<CheckpointReader<'_>> {
        let no_gc = self.shared.gc_lock.read();
        let running = self.shared.checkpoint_lock.lock();
        let mut ws = self.shared.write_state.lock();
        // Later checkpoints make `freed_meta` reusable, so the free list of this one must have it.
        if self.shared.cache.dirty_count() > 0
            || ws.wal.write_offset() > 0
            || !ws.freed_meta.is_empty()
        {
            drop(ws);
            ws = self.shared.checkpoint(&running)?;
        }
        let branch_heads = self
            .shared
            .dag
            .read()
            .branches
            .iter()
            .map(|(name, b)| (name.clone(), b.head))
            .collect();
        Ok(CheckpointReader {
            data_io: &*self.shared.data_io,
            superblock: ws.superblock.clone(),
            branch_heads,
            damage_is_unused: Cell::new(false),
            _no_gc: no_gc,
        })
    }

    /// Check the trees of all commits and account for every page of the data file. Reads all of
    /// it, and blocks writers meanwhile: this is for tests and for looking into damaged databases.
    pub fn audit(&self) -> Result<PageAudit> {
        let shared = &*self.shared;
        let _no_gc = shared.gc_lock.read();
        // A checkpoint in progress has pages that nothing refers to yet.
        let _checkpoint = shared.checkpoint_lock.lock();
        let ws = shared.write_state.lock();
        let dag = shared.dag.read();
        let (io, cache) = (&*shared.data_io, &shared.cache);
        let mut live = HashSet::new();
        collect_reachable_pages(io, cache, ws.superblock.dag_meta_page, &mut live)?;
        let roots: HashSet<PageId> = dag.commits.values().map(|c| c.root_page).collect();
        for root in roots {
            live.extend(btree_verify(io, cache, root)?);
        }
        let bad = |page_id, reason: &str| {
            Err(StoreError::CorruptPage {
                page_id,
                reason: reason.into(),
            })
        };
        let mut free = HashSet::new();
        for &pid in ws.free_pages.iter().chain(&ws.freed_meta) {
            if live.contains(&pid) {
                return bad(pid, "a page in use is on the free list");
            }
            if !free.insert(pid) {
                return bad(pid, "a page is on the free list twice");
            }
        }
        let mut audit = PageAudit {
            live: live.len(),
            free: free.len(),
            ..PageAudit::default()
        };
        let end = ws.superblock.next_page_id;
        if let Some(&pid) = live.union(&free).find(|&&p| p >= end) {
            return bad(pid, "a page in use was never allocated");
        }
        for pid in (FIRST_DATA_PAGE..end).filter(|p| !live.contains(p) && !free.contains(p)) {
            match cache.get(io, pid) {
                Ok(p) if p.kind() == PageKind::Meta => audit.old_metadata += 1,
                _ => audit.leaked.push(pid),
            }
        }
        Ok(audit)
    }

    pub fn stats(&self) -> StoreStats {
        // One lock at a time, held only to copy a few numbers: polling must not slow down writers.
        let (next_page_id, checkpoint_generation, wal_bytes, wal_lsn, free_pages) = {
            let ws = self.shared.write_state.lock();
            (
                ws.superblock.next_page_id,
                ws.superblock.generation,
                ws.wal.write_offset(),
                ws.wal.current_lsn(),
                ws.free_pages.len() + ws.freed_meta.len(),
            )
        };
        let (branches, snapshots, commits) = {
            let dag = self.shared.dag.read();
            (dag.branches.len(), dag.snapshots.len(), dag.commits.len())
        };
        let (cache_hits, cache_misses, cached_pages) = self.shared.cache.stats();
        StoreStats {
            branches,
            snapshots,
            commits,
            next_page_id,
            free_pages,
            dirty_pages: self.shared.cache.dirty_count(),
            cache_hits,
            cache_misses,
            cached_pages,
            wal_bytes,
            wal_lsn,
            checkpoint_generation,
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
