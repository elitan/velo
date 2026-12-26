//! KvistDB Copy-on-Write branching storage engine.
//!
//! Features:
//! - 4KB slotted Copy-on-Write B+Tree with linked overflow pages and 128-bit Merkle-lite subtree hashes
//! - Bounded clock page cache with write-back checkpointing
//! - Sequential checksummed WAL with multi-writer Group Commit
//! - Atomic dual-superblock checkpoints (zero in-place overwrites)
//! - 64-bit Commit / Branch / Snapshot DAG with zero-replay `AS OF` time-travel
//! - O(delta) structural `diff` and 3-way `merge` with conflict detection
//! - Epoch-based free-page reclamation and retention-based history `vacuum()`
//! - Deterministic Simulation Testing (DST) harness for power-cut and torn-write fault injection

pub mod btree;
pub mod cache;
mod checkpoint;
#[cfg(test)]
mod crash_tests;
pub mod dag;
pub mod dst;
pub mod error;
mod flush;
mod gc;
pub mod io;
mod locks;
pub mod page;
pub mod reactive;
pub mod store;
pub mod superblock;
pub mod wal;
mod writeback;

pub use btree::{BTreeCursor, DiffEntry, DiffRange, DiffStats, MergeConflict};
pub use dag::{BranchInfo, CatalogVersion, CommitId, CommitNode, MergeStrategy, SnapshotInfo};
pub use error::{Result, StoreError};
pub use io::{Clock, DirLock, OsFileIo, SimClock, SimIo, StorageIo, SystemClock};
pub use locks::{AdvisoryKey, LOCK_POLL, RowLockFuture, RowLockGuard};
pub use page::{PAGE_SIZE, PageId};
pub use reactive::{CommitEvent, KeyRange, ReactiveRegistry, ReadSet, RegisterSummary};
pub use store::{
    CheckpointReader, DATABASE_KEY_PREFIX, KvistStore, MergeReport, PageAudit, ReadSnapshot,
    SEQUENCE_KEY_PREFIX, SequenceState, StoreConfig, StoreStats, VacuumReport, WalSyncFuture,
    WriteBatch, next_prefix, strip_database_prefix,
};
pub use superblock::FIRST_DATA_PAGE;
pub use wal::KvOp;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn a_recreated_branch_is_not_the_old_one() {
        // The clock never moves: ids must not depend on it.
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let clock = Arc::new(SimClock::new(1_000));
        let open = || {
            let cfg = StoreConfig::default();
            KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), cfg).unwrap()
        };
        let store = open();
        store.create_branch("a", "main").unwrap();
        let old = store.branch_id("a");
        store.delete_branch("a").unwrap();
        store.create_branch("a", "main").unwrap();
        let new = store.branch_id("a");
        assert_ne!(old, new);

        let mut stale = WriteBatch::new("a").for_branch_id(old);
        stale.put("k", "v");
        assert!(store.commit(stale).is_err());
        assert_eq!(store.get("a", b"k").unwrap(), None);

        // Same id after replaying the WAL, and after a checkpoint.
        let main = store.branch_id("main");
        drop(store);
        let store = open();
        assert_eq!((store.branch_id("a"), store.branch_id("main")), (new, main));
        store.checkpoint().unwrap();
        drop(store);
        let store = open();
        assert_eq!((store.branch_id("a"), store.branch_id("main")), (new, main));
        store.delete_branch("a").unwrap();
        store.create_branch("a", "main").unwrap();
        assert!(store.branch_id("a") > new);
    }

    #[test]
    fn rough_range_sizes_are_close() {
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let clock = Arc::new(SimClock::new(1_000));
        let store = KvistStore::open_with_io(data, wal, clock, StoreConfig::default()).unwrap();
        let mut n = 0u32;
        for size in [0u32, 10, 1_000, 60_000] {
            let mut wb = WriteBatch::new("main");
            for i in n..size {
                wb.put(i.to_be_bytes(), vec![7; 20 + i as usize % 60]);
            }
            n = size;
            store.commit(wb).unwrap();
            let snap = store.read_branch("main").unwrap();
            for (lo, hi) in [
                (0, size),
                (size / 3, size / 2),
                (5, 9),
                (size / 2, size),
                (9, 5),
            ] {
                let exact = u64::from(hi.min(size).saturating_sub(lo));
                let got = (snap.rough_range_size(Some(&lo.to_be_bytes()), Some(&hi.to_be_bytes())))
                    .unwrap();
                assert!(
                    (exact / 3..=exact * 3).contains(&got),
                    "{lo}..{hi} of {size}: {got}"
                );
            }
            let all = snap.rough_range_size(None, None).unwrap();
            assert!((u64::from(size) / 3..=u64::from(size) * 3).contains(&all));
        }
    }

    /// Before version 0.3, deleting could leave leaves next to internal pages.
    #[test]
    fn rough_range_size_counts_leaves_next_to_internal_pages() {
        use btree::btree_rough_range_size;
        use page::{LeafValueOwned, Page};
        let (io, cache) = (SimIo::new(), cache::PageCache::new(64));
        let key = |i: u32| i.to_be_bytes().to_vec();
        let leaf = |pid: PageId, keys: std::ops::Range<u32>| {
            let entries: Vec<_> = keys
                .map(|i| (key(i), LeafValueOwned::Inline(vec![1])))
                .collect();
            cache.put_dirty(pid, Page::rebuild_leaf(1, &entries));
        };
        leaf(10, 0..100);
        leaf(11, 100..200);
        leaf(12, 200..300);
        cache.put_dirty(13, Page::rebuild_internal(1, &[(key(100), 10)], 11));
        cache.put_dirty(14, Page::rebuild_internal(1, &[(key(200), 13)], 12));
        let size = |from: u32, to: u32| {
            btree_rough_range_size(&io, &cache, 14, Some(&key(from)), Some(&key(to))).unwrap()
        };
        assert_eq!(size(0, 300), 300);
        assert_eq!(size(199, 300), 101);
        assert_eq!(size(210, 290), 80);
        assert_eq!(size(50, 60), 10);
    }

    #[test]
    fn basic_crud_branching_pitr_diff_merge() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(10_000));
        let store = KvistStore::open_with_io(
            data_io.clone(),
            wal_io.clone(),
            clock.clone(),
            StoreConfig::default(),
        )
        .unwrap();

        let mut wb = WriteBatch::new("main").with_message("seed");
        for i in 0..500u32 {
            wb.put(format!("user:{i:05}"), format!("alice-{i}"));
        }
        let c1 = store.commit(wb).unwrap();
        let t1 = clock.now_ms();
        clock.advance(5_000);

        store.create_branch("feat", "main").unwrap();

        // Diverge both branches
        store
            .put("feat", b"user:00010".to_vec(), b"feat-edit".to_vec())
            .unwrap();
        store
            .put("feat", b"user:99999".to_vec(), b"new-on-feat".to_vec())
            .unwrap();
        store
            .put("main", b"user:00020".to_vec(), b"main-edit".to_vec())
            .unwrap();

        // O(delta) diff should skip almost all subtrees
        let (diffs, stats) = store.diff_branches("main", "feat").unwrap();
        assert_eq!(diffs.len(), 3);
        assert!(stats.subtrees_skipped > 0);

        // Clean 3-way merge with zero conflicts!
        let report = store
            .merge_branch("feat", "main", MergeStrategy::AbortOnConflict)
            .unwrap();
        assert!(report.conflicts.is_empty());
        assert_eq!(
            store.get("main", b"user:00010").unwrap(),
            Some(b"feat-edit".to_vec())
        );
        assert_eq!(
            store.get("main", b"user:00020").unwrap(),
            Some(b"main-edit".to_vec())
        );
        assert_eq!(
            store.get("main", b"user:99999").unwrap(),
            Some(b"new-on-feat".to_vec())
        );

        // Zero-replay PITR back to t1 sees original pre-merge state!
        let pitr = store.read_branch_as_of("main", t1).unwrap();
        assert_eq!(pitr.commit_id(), c1);
        assert_eq!(pitr.get(b"user:00010").unwrap(), Some(b"alice-10".to_vec()));
        assert_eq!(pitr.get(b"user:99999").unwrap(), None);

        // Conflict detection test
        store
            .put("feat", b"user:00001".to_vec(), b"feat-v2".to_vec())
            .unwrap();
        store
            .put("main", b"user:00001".to_vec(), b"main-v2".to_vec())
            .unwrap();
        let err = store
            .merge_branch("feat", "main", MergeStrategy::AbortOnConflict)
            .unwrap_err();
        assert!(matches!(err, StoreError::MergeConflict { count: 1 }));
    }

    #[test]
    fn overflow_values_and_epoch_gc() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1000));
        let store = KvistStore::open_with_io(
            data_io.clone(),
            wal_io.clone(),
            clock.clone(),
            StoreConfig::default(),
        )
        .unwrap();

        let big = vec![0x42u8; 20_000]; // Spans 5 overflow pages
        store.put("main", b"blob".to_vec(), big.clone()).unwrap();
        assert_eq!(store.get("main", b"blob").unwrap(), Some(big.clone()));

        store.create_branch("tmp", "main").unwrap();
        store
            .put("tmp", b"blob2".to_vec(), vec![0x77u8; 16_000])
            .unwrap();
        store.checkpoint().unwrap();

        // Pin a reader on `tmp` before deleting `tmp` — GC must NOT reclaim pinned pages!
        let pinned = store.read_branch("tmp").unwrap();
        store.delete_branch("tmp").unwrap();
        let _ = store.gc_pages(true).unwrap();
        assert_eq!(pinned.get(b"blob2").unwrap(), Some(vec![0x77u8; 16_000]));

        // Release pinned reader -> GC now reclaims `tmp`'s pages!
        drop(pinned);
        let reclaimed = store.gc_pages(true).unwrap();
        assert!(reclaimed > 0, "expected reclaimed pages after reader drop");
        assert_eq!(store.get("main", b"blob").unwrap(), Some(big));
    }

    /// Commits that arrive while the disk is busy share the next fsync. The disk stays busy until
    /// all of them are there, so the result does not depend on how fast anything runs.
    #[test]
    fn concurrent_group_commit_reduces_fsyncs() {
        struct BusyIo {
            disk: SimIo,
            busy: parking_lot::Mutex<bool>,
            free: parking_lot::Condvar,
        }
        impl StorageIo for BusyIo {
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
                self.disk.read_at(offset, buf)
            }
            fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
                self.disk.write_at(offset, buf)
            }
            fn sync(&self) -> Result<()> {
                self.free.wait_while(&mut self.busy.lock(), |busy| *busy);
                self.disk.sync()
            }
            fn len(&self) -> Result<u64> {
                self.disk.len()
            }
            fn truncate(&self, len: u64) -> Result<()> {
                self.disk.truncate(len)
            }
        }

        let wal = Arc::new(BusyIo {
            disk: SimIo::new(),
            busy: false.into(),
            free: parking_lot::Condvar::new(),
        });
        let config = StoreConfig {
            auto_checkpoint_wal_bytes: 0,
            ..StoreConfig::default()
        };
        let clock = Arc::new(SimClock::new(1000));
        let store =
            KvistStore::open_with_io(Arc::new(SimIo::new()), wal.clone(), clock, config).unwrap();

        let (threads, per_thread) = (16, 50);
        let before = wal.disk.sync_count();
        *wal.busy.lock() = true;
        let commits: Vec<WalSyncFuture> = thread::scope(|scope| {
            let writers: Vec<_> = (0..threads)
                .map(|t| {
                    let store = &store;
                    scope.spawn(move || {
                        let commit = |i| {
                            let mut batch = WriteBatch::new("main");
                            batch.put(format!("t{t:02}:k{i:04}"), format!("v{i}"));
                            let any = |_: &ReadSnapshot, _: &mut Vec<KvOp>| Ok::<_, StoreError>(());
                            store.stage_commit(batch, any, || {}).unwrap().1
                        };
                        (0..per_thread).map(commit).collect::<Vec<_>>()
                    })
                })
                .collect();
            (writers.into_iter())
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        assert_eq!(wal.disk.sync_count(), before, "the disk is busy");
        *wal.busy.lock() = false;
        wal.free.notify_all();
        for commit in commits {
            commit.wait().unwrap();
        }

        // One for the first commits, and one for all that came while it was running.
        let syncs = wal.disk.sync_count() - before;
        assert!((1..=2).contains(&syncs), "{syncs} fsyncs");
        // They really are on disk.
        wal.disk.drop_unsynced();
        let mut buf = vec![0; wal.disk.len().unwrap() as usize];
        wal.disk.read_at(0, &mut buf).unwrap();
        let found = buf.windows(4).filter(|w| w == b":k00").count();
        assert_eq!(found, threads * per_thread);
    }

    #[test]
    fn parallel_mvcc_readers_and_streaming_cursor() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1000));
        let store =
            KvistStore::open_with_io(data_io, wal_io, clock, StoreConfig::default()).unwrap();

        let mut wb = WriteBatch::new("main");
        for i in 0..2_000u32 {
            wb.put(format!("row:{i:05}"), format!("payload-{i}"));
        }
        store.commit(wb).unwrap();

        // Stream via BTreeCursor in 128-entry chunks (O(log N) memory)
        let snap = store.read_branch("main").unwrap();
        let mut cursor = snap.cursor_prefix(b"row:").unwrap();
        let mut streamed = 0usize;
        loop {
            let chunk = cursor.next_batch(128).unwrap();
            if chunk.is_empty() {
                break;
            }
            streamed += chunk.len();
        }
        assert_eq!(streamed, 2_000);

        // 8 parallel MVCC readers hitting the 16-shard cache concurrently with a writer!
        let mut handles = Vec::new();
        for t in 0..8u32 {
            let s = store.clone();
            handles.push(thread::spawn(move || {
                let r = s.read_branch("main").unwrap();
                for i in 0..500u32 {
                    let k = format!("row:{:05}", (t * 250 + i) % 2_000);
                    assert!(r.get(k.as_bytes()).unwrap().is_some());
                }
            }));
        }
        // Concurrent writer while readers run
        store
            .put("main", b"row:99999".to_vec(), b"new".to_vec())
            .unwrap();
        for h in handles {
            h.join().unwrap();
        }

        // Delete 90% of keys to trigger B+Tree underflow leaf rebalancing!
        let mut del = WriteBatch::new("main");
        for i in 0..1_800u32 {
            del.delete(format!("row:{i:05}"));
        }
        store.commit(del).unwrap();
        let remaining = store
            .read_branch("main")
            .unwrap()
            .range(None, None)
            .unwrap();
        assert_eq!(remaining.len(), 201); // 200 remaining + row:99999
    }

    #[test]
    fn dst_crash_and_torn_write_fuzz_suite() {
        // Full 100,000-op suite in --release; fast 6,000-op crash/torn-write suite in debug builds.
        #[cfg(debug_assertions)]
        let (seeds, ops_per_seed) = (10u64, 600usize);
        #[cfg(not(debug_assertions))]
        let (seeds, ops_per_seed) = (50u64, 2_000usize);

        let mut total_crashes = 0usize;
        let mut total_diffs = 0usize;
        let mut total_merges = 0usize;
        let mut total_reclaimed = 0usize;
        for seed in 1..=seeds {
            let rep = dst::run_dst(seed * 0x517c_c1b7, ops_per_seed);
            assert!(rep.crashes_survived > 0);
            assert!(rep.diffs_verified > 0);
            total_crashes += rep.crashes_survived;
            total_diffs += rep.diffs_verified;
            total_merges += rep.merges;
            total_reclaimed += rep.pages_reclaimed;
        }
        println!(
            "DST {}-op suite PASSED: {total_crashes} crashes/torn writes survived, {total_diffs} O(delta) diffs verified, {total_merges} 3-way merges verified, {total_reclaimed} pages reclaimed",
            seeds as usize * ops_per_seed
        );
    }

    /// 1,000,000-op parallel Deterministic Simulation Testing (DST) crash & torn-write audit!
    /// Run in release mode: `cargo test --release -p kvist-store dst_one_million_ops -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dst_one_million_ops_crash_and_torn_write_audit() {
        let seeds: Vec<u64> = (1..=10).map(|s| s * 0x9e37_79b9).collect();
        let reports: Vec<dst::DstReport> = std::thread::scope(|s| {
            let handles: Vec<_> = seeds
                .into_iter()
                .map(|seed| s.spawn(move || dst::run_dst(seed, 100_000)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let total_ops: usize = reports.iter().map(|r| r.total_ops).sum();
        let total_crashes: usize = reports.iter().map(|r| r.crashes_survived).sum();
        let total_diffs: usize = reports.iter().map(|r| r.diffs_verified).sum();
        let total_merges: usize = reports.iter().map(|r| r.merges).sum();
        let total_reclaimed: usize = reports.iter().map(|r| r.pages_reclaimed).sum();
        eprintln!(
            "1,000,000-OP DST AUDIT PASS: ops={total_ops}, crashes_survived={total_crashes}, diffs={total_diffs}, merges={total_merges}, pages_reclaimed={total_reclaimed}"
        );
        assert_eq!(total_ops, 1_000_000);
        assert!(total_crashes >= 40_000);
    }

    #[test]
    fn wal_write_error_retains_bytes_and_recovers_cleanly() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FailOnceWalIo {
            inner: Arc<SimIo>,
            fail_next_write: AtomicBool,
        }
        impl StorageIo for FailOnceWalIo {
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
                self.inner.read_at(offset, buf)
            }
            fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
                if self.fail_next_write.swap(false, Ordering::SeqCst) {
                    return Err(StoreError::Io(std::io::Error::other(
                        "injected WAL write failure",
                    )));
                }
                self.inner.write_at(offset, buf)
            }
            fn sync(&self) -> Result<()> {
                self.inner.sync()
            }
            fn len(&self) -> Result<u64> {
                self.inner.len()
            }
            fn truncate(&self, len: u64) -> Result<()> {
                self.inner.truncate(len)
            }
        }

        let data_io = Arc::new(SimIo::new());
        let wal_raw = Arc::new(SimIo::new());
        let wal_io = Arc::new(FailOnceWalIo {
            inner: wal_raw.clone(),
            fail_next_write: AtomicBool::new(false),
        });
        let clock = Arc::new(SimClock::new(1000));
        let store = KvistStore::open_with_io(
            data_io.clone(),
            wal_io.clone(),
            clock.clone(),
            StoreConfig {
                auto_checkpoint_wal_bytes: 0,
                ..StoreConfig::default()
            },
        )
        .unwrap();

        store.put("main", b"k0".to_vec(), b"v0".to_vec()).unwrap();

        // Inject one WAL write error: commit MUST fail (never falsely acknowledged!).
        wal_io.fail_next_write.store(true, Ordering::SeqCst);
        let err = store.put("main", b"k1".to_vec(), b"v1".to_vec());
        assert!(err.is_err(), "expected WAL write failure to return Err");

        // Subsequent commits retry the retained bytes cleanly so there is NO hole in the WAL!
        store.put("main", b"k2".to_vec(), b"v2".to_vec()).unwrap();
        store.put("main", b"k3".to_vec(), b"v3".to_vec()).unwrap();

        // Drop store (must cleanly shut down flusher thread!) and reopen from WAL.
        drop(store);
        let reopened =
            KvistStore::open_with_io(data_io, wal_raw, clock, StoreConfig::default()).unwrap();
        assert_eq!(reopened.get("main", b"k0").unwrap(), Some(b"v0".to_vec()));
        assert_eq!(reopened.get("main", b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(reopened.get("main", b"k3").unwrap(), Some(b"v3".to_vec()));
    }

    #[test]
    fn skip_hashes_merge_does_not_hide_branch_diffs() {
        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1000));
        let store =
            KvistStore::open_with_io(data_io, wal_io, clock, StoreConfig::default()).unwrap();

        // Seed enough keys to create a multi-level B+Tree (internal nodes + leaves)
        let mut wb = WriteBatch::new("main");
        for i in 0..400u32 {
            wb.put(
                format!("k:{i:04}"),
                format!("val-{i:04}-padding-0123456789"),
            );
        }
        store.commit(wb).unwrap();

        store.create_branch("dev", "main").unwrap();
        store.create_branch("x", "main").unwrap();

        // Normal commit on `dev` (uses skip_hashes=true -> Hash128(0, 0) on modified leaf/parents)
        store
            .put("dev", b"k:0010".to_vec(), b"dev-changed".to_vec())
            .unwrap();
        // Touch a different key on `x` and merge `x` into BOTH `main` and `dev`
        store
            .put("x", b"k:0390".to_vec(), b"x-changed".to_vec())
            .unwrap();
        store
            .merge_branch("x", "main", MergeStrategy::AbortOnConflict)
            .unwrap();
        store
            .merge_branch("x", "dev", MergeStrategy::AbortOnConflict)
            .unwrap();

        let (diffs, _) = store.diff_branches("main", "dev").unwrap();
        assert_eq!(
            diffs.len(),
            1,
            "diff_branches must still detect k:0010 after merge_branch; got {diffs:?}"
        );
        assert!(matches!(
            &diffs[0],
            DiffEntry::Modified { key, new_value, .. }
                if key == b"k:0010" && new_value == b"dev-changed"
        ));
    }

    #[test]
    fn reentrant_commit_listener_does_not_deadlock() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let data_io = Arc::new(SimIo::new());
        let wal_io = Arc::new(SimIo::new());
        let clock = Arc::new(SimClock::new(1000));
        let store =
            KvistStore::open_with_io(data_io, wal_io, clock, StoreConfig::default()).unwrap();

        let fired = Arc::new(AtomicBool::new(false));
        let fired_cb = Arc::clone(&fired);
        store.on_commit_event_with_store(move |s, _ev| {
            if !fired_cb.swap(true, Ordering::SeqCst) {
                s.put("main", b"from_listener".to_vec(), b"ok".to_vec())
                    .unwrap();
            }
        });

        store
            .put("main", b"trigger".to_vec(), b"1".to_vec())
            .unwrap();
        assert!(fired.load(Ordering::SeqCst));
        assert_eq!(
            store.get("main", b"from_listener").unwrap(),
            Some(b"ok".to_vec())
        );
    }
}
