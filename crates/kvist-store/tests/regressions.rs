//! Regression tests for storage-engine correctness bugs.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use kvist_store::{
    AdvisoryKey, Clock, DiffEntry, DiffRange, KvOp, KvistStore, MergeStrategy, PAGE_SIZE,
    ReadSnapshot, SimClock, SimIo, StorageIo, StoreConfig, StoreError, WriteBatch,
};

type Kv = (Vec<u8>, Vec<u8>);

fn open(data: &Arc<SimIo>, wal: &Arc<SimIo>) -> KvistStore {
    KvistStore::open_with_io(
        data.clone(),
        wal.clone(),
        Arc::new(SimClock::new(1_000)),
        StoreConfig::default(),
    )
    .unwrap()
}

fn mem() -> KvistStore {
    open(&Arc::new(SimIo::new()), &Arc::new(SimIo::new()))
}

fn dump(store: &KvistStore, branch: &str) -> Vec<Kv> {
    store
        .read_branch(branch)
        .unwrap()
        .range(None, None)
        .unwrap()
}

/// `stats()` used to take the DAG lock before the writer lock (writers do the opposite).
#[test]
fn stats_does_not_deadlock_with_writers() {
    let store = mem();
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    for t in 0..2u32 {
        let (s, tx) = (store.clone(), tx.clone());
        std::thread::spawn(move || {
            for i in 0..3_000u32 {
                s.put("main", format!("{t}:{i}"), "v").unwrap();
            }
            tx.send(()).unwrap();
        });
    }
    let (s, st) = (store.clone(), stop.clone());
    std::thread::spawn(move || {
        while !st.load(Ordering::Relaxed) {
            let _ = s.stats();
        }
    });
    for _ in 0..2 {
        rx.recv_timeout(Duration::from_secs(60))
            .expect("writer deadlocked against stats()");
    }
    stop.store(true, Ordering::Relaxed);
}

/// Large, unevenly sized cells used to overflow one side of a split and lose entries.
#[test]
fn uneven_cells_survive_leaf_and_internal_splits() {
    let store = mem();
    let mut expected = std::collections::BTreeMap::new();
    let mut seed = 7u64;
    for i in 0..4_000u64 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let klen = if seed >> 60 < 6 { 900 } else { 12 };
        let vlen = if (seed >> 50) & 7 < 3 { 880 } else { 5 };
        let mut key = format!("{:08x}", (seed >> 20) as u32).into_bytes();
        key.resize(klen, b'k');
        let val = vec![(i % 251) as u8; vlen];
        store.put("main", key.clone(), val.clone()).unwrap();
        expected.insert(key, val);
    }
    assert!(dump(&store, "main") == expected.into_iter().collect::<Vec<_>>());
}

/// Appending bulk loads used the height of the *leftmost* spine to walk the *rightmost* one.
#[test]
fn bulk_append_onto_an_uneven_tree_keeps_every_key() {
    for leaves in 173..176u32 {
        let store = mem();
        let mut expected: Vec<Kv> = Vec::new();
        // Four 880-byte rows fill a leaf. When the internal page fills right before the last
        // leaf, that leaf hangs directly off the root. Then append a single leaf of small rows.
        for (n, size) in [(leaves * 4, 880), (128, 1), (5_000, 100), (128, 1)] {
            let mut wb = WriteBatch::new("main");
            for _ in 0..n {
                let key = format!("{:010}", expected.len()).into_bytes();
                wb.put(key.clone(), vec![b'x'; size]);
                expected.push((key, vec![b'x'; size]));
            }
            store.commit(wb).unwrap();
        }
        assert!(dump(&store, "main") == expected, "{leaves} leaves");
    }
}

#[test]
fn net_changes_have_the_same_effect_as_the_whole_batch() {
    let store = mem();
    let mut seed = 11u64;
    let mut random = |n: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % n
    };
    store.create_branch("net", "main").unwrap();
    for round in 0..200 {
        let (mut all, mut net) = (WriteBatch::new("main"), WriteBatch::new("net"));
        for _ in 0..random(300) {
            let key = random(150).to_be_bytes();
            if random(3) == 0 {
                all.delete(key);
                net.delete(key);
            } else {
                // Few different values, so that many writes change nothing. Some do not fit in a page.
                let value = vec![b'v'; [0, 1, 9_000][random(3) as usize]];
                all.put(key, value.clone());
                net.put(key, value);
            }
        }
        let before = store.read_branch("net").unwrap();
        // The keys 0 to 9 are not checked by the caller.
        let checked = |k: &[u8]| k[7] >= 10;
        let net = net.net_changes(&before, |k| Ok::<_, StoreError>(checked(k)));
        let net = net.unwrap();
        assert!(net.ops().is_sorted_by(|a, b| a.key() < b.key()));
        for op in net.ops() {
            let old = before.get(op.key()).unwrap();
            let same = match op {
                KvOp::Put { value, .. } => old.as_ref() == Some(value),
                KvOp::Delete { .. } => old.is_none(),
            };
            assert!(!same || !checked(op.key()), "round {round}");
        }
        store.commit(all).unwrap();
        store.commit(net).unwrap();
        assert!(dump(&store, "main") == dump(&store, "net"), "round {round}");
    }
}

/// The free list written by a checkpoint used to contain the pages holding that same checkpoint.
#[test]
fn checkpoint_metadata_is_not_on_its_own_free_list() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store = open(&data, &wal);
    store.create_branch("tmp", "main").unwrap();
    for i in 0..500u32 {
        store.put("tmp", format!("t{i}"), vec![1u8; 200]).unwrap();
    }
    store.put("main", "keep", "me").unwrap();
    store.delete_branch("tmp").unwrap();
    assert!(store.gc_pages(true).unwrap() > 0);
    drop(store);

    // Reopen (free list comes from disk) and flush new pages, but lose the superblock flip.
    let store = open(&data, &wal);
    let mut superblocks = vec![0u8; 3 * PAGE_SIZE];
    data.read_at(0, &mut superblocks).unwrap();
    for i in 0..200u32 {
        store.put("main", format!("n{i}"), vec![2u8; 200]).unwrap();
    }
    let mut wal_bytes = vec![0u8; wal.len().unwrap() as usize];
    wal.read_at(0, &mut wal_bytes).unwrap();
    store.checkpoint().unwrap();
    drop(store);
    data.write_at(0, &superblocks).unwrap();
    wal.write_at(0, &wal_bytes).unwrap();

    let store = open(&data, &wal);
    assert_eq!(store.get("main", b"keep").unwrap().unwrap(), b"me");
    assert_eq!(dump(&store, "main").len(), 201);
}

/// A database whose superblocks are both unreadable must not be reinitialised as empty.
#[test]
fn corrupt_superblocks_are_an_error_not_a_fresh_database() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store = open(&data, &wal);
    store.put("main", "a", "1").unwrap();
    store.checkpoint().unwrap();
    drop(store);
    data.write_at(PAGE_SIZE as u64, &vec![0xAB; 2 * PAGE_SIZE])
        .unwrap();
    let res = KvistStore::open_with_io(
        data,
        wal,
        Arc::new(SimClock::new(1_000)),
        StoreConfig::default(),
    );
    assert!(matches!(res, Err(StoreError::CorruptSuperblock(_))));
}

/// The merge base must be the *latest* common ancestor, not the one with the shortest path.
#[test]
fn merge_base_is_the_latest_common_ancestor() {
    let store = mem();
    store.put("main", "k", "ancient").unwrap();
    store.create_branch("old", "main").unwrap();
    store.put("old", "o", "1").unwrap();
    store.put("main", "k", "base").unwrap();
    store.create_branch("feat", "main").unwrap();
    for i in 0..10 {
        store.put("main", format!("m{i}"), "1").unwrap();
        store.put("feat", format!("f{i}"), "1").unwrap();
    }
    // Both sides merge `old`, which makes an ancient commit the nearest shared one.
    for side in ["feat", "main"] {
        store
            .merge_branch("old", side, MergeStrategy::AbortOnConflict)
            .unwrap();
    }
    store.put("main", "k", "newest").unwrap();
    let rep = store.merge_branch("feat", "main", MergeStrategy::AbortOnConflict);
    assert!(rep.is_ok(), "false conflict: {:?}", rep.err());
    assert_eq!(store.get("main", b"k").unwrap().unwrap(), b"newest");
}

/// Merges in both directions, reset, snapshot restore, branches from the past: the merge base must
/// be the newest shared commit, also when recovery repeats all of it from the WAL.
#[test]
fn merge_bases_follow_every_way_to_move_a_branch_and_survive_recovery() {
    let clock = Arc::new(SimClock::new(1_000));
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let open = || {
        let config = StoreConfig::default();
        KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), config).unwrap()
    };
    let store = open();
    let put = |branch: &str, key: &str| {
        clock.advance(10);
        store.put(branch, key, "1").unwrap()
    };
    let merge = |from: &str, to: &str| {
        let how = MergeStrategy::AbortOnConflict;
        store.merge_branch(from, to, how).unwrap().new_commit
    };
    let base = |a: &str, b: &str| store.merge_base(a, b).unwrap();

    let fork = put("main", "a");
    store.create_branch("feat", "main").unwrap();
    let feat = put("feat", "b");
    let feat_ms = clock.now_ms();
    let main = put("main", "c");
    assert_eq!(base("feat", "main"), fork);
    let into_main = merge("feat", "main");
    assert_eq!(base("feat", "main"), feat);
    merge("main", "feat");
    assert_eq!(base("feat", "main"), into_main);
    put("feat", "d");
    put("main", "e");
    assert_eq!(base("feat", "main"), into_main);

    store
        .create_branch_at_time("past", "feat", feat_ms)
        .unwrap();
    assert_eq!(base("past", "main"), feat);
    assert_eq!(base("past", "feat"), feat);
    store.create_snapshot("snap", "main").unwrap();
    store.reset_branch("main", main).unwrap();
    assert_eq!(base("feat", "main"), main);
    assert_eq!(base("past", "main"), fork);
    put("main", "f");
    assert_eq!(base("feat", "main"), main);
    store.restore_snapshot("snap", "main").unwrap();
    assert_eq!(base("feat", "main"), into_main);
    merge("past", "main"); // nothing new
    // An undone merge does not count as merged: merging again brings everything back.
    store.create_snapshot("unmerged", "main").unwrap();
    merge("feat", "main");
    let merged = dump(&store, "main");
    assert_eq!(base("feat", "main"), store.branch_head("feat").unwrap());
    store.restore_snapshot("unmerged", "main").unwrap();
    assert_ne!(dump(&store, "main"), merged);
    assert_eq!(base("feat", "main"), into_main);
    let last = merge("feat", "main");
    assert_eq!(dump(&store, "main"), merged);
    assert_eq!(base("feat", "main"), store.branch_head("feat").unwrap());

    // A backup restored in place keeps the history; one restored as a new branch has none.
    let publish = |to: &str, new: bool| {
        store
            .publish_branch_root(to, None, "past", new, !new, "restore")
            .unwrap()
    };
    let feat_head = store.branch_head("feat").unwrap();
    publish("main", false);
    assert_eq!(base("feat", "main"), feat_head);
    let last = last.max(publish("restored", true));
    put("restored", "r");
    let how = MergeStrategy::SourceWins;
    for (from, to) in [("restored", "main"), ("main", "restored")] {
        for res in [
            store.merge_base(from, to).map(|_| ()),
            store.merge_branch(from, to, how).map(|_| ()),
        ] {
            assert!(matches!(res, Err(StoreError::NoCommonAncestor(..))));
        }
    }
    store.create_branch("child", "restored").unwrap();
    let restored = put("restored", "s");
    put("child", "t");
    merge("restored", "child");
    assert_eq!(base("child", "restored"), restored);

    let names = ["main", "feat", "past", "restored", "child"];
    let state = |s: &KvistStore| {
        let bases = names.map(|a| names.map(|b| s.merge_base(a, b).ok()));
        (names.map(|b| dump(s, b)), bases)
    };
    let before = state(&store);
    drop(store);
    let store = open();
    assert_eq!(state(&store), before);
    assert!(store.put("past", "g", "1").unwrap() > last);
}

/// Disk whose `sync` can be made to fail once.
struct FlakyIo {
    inner: SimIo,
    fail: AtomicBool,
}

impl StorageIo for FlakyIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        self.inner.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        if self.fail.swap(false, Ordering::SeqCst) {
            self.inner.drop_unsynced();
            return Err(std::io::Error::other("injected fsync failure").into());
        }
        self.inner.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.inner.len()
    }
    fn truncate(&self, l: u64) -> kvist_store::Result<()> {
        self.inner.truncate(l)
    }
}

/// After a failed fsync the kernel may have dropped the data, so it has to be written again.
#[test]
fn a_failed_wal_fsync_loses_nothing_that_is_reported_later() {
    let wal = Arc::new(FlakyIo {
        inner: SimIo::new(),
        fail: AtomicBool::new(false),
    });
    let (data, clock) = (Arc::new(SimIo::new()), Arc::new(SimClock::new(1_000)));
    let open = || {
        let config = StoreConfig::default();
        KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), config).unwrap()
    };
    let store = open();
    store.put("main", "a", "1").unwrap();
    wal.fail.store(true, Ordering::SeqCst);
    assert!(store.put("main", "b", "2").is_err());
    store.put("main", "c", "3").unwrap();
    drop(store);
    wal.inner.drop_unsynced();
    let store = open();
    let keys: Vec<_> = dump(&store, "main").into_iter().map(|kv| kv.0).collect();
    assert_eq!(keys, [b"a", b"b", b"c"]);
}

#[test]
fn a_failed_checkpoint_stops_further_writes() {
    let data = Arc::new(FlakyIo {
        inner: SimIo::new(),
        fail: AtomicBool::new(false),
    });
    let store = KvistStore::open_with_io(
        data.clone(),
        Arc::new(SimIo::new()),
        Arc::new(SimClock::new(1_000)),
        StoreConfig::default(),
    )
    .unwrap();
    store.put("main", "a", "1").unwrap();
    data.fail.store(true, Ordering::SeqCst);
    assert!(store.checkpoint().is_err());
    assert!(store.put("main", "b", "2").is_err());
    assert!(store.checkpoint().is_err());
    assert_eq!(store.get("main", b"a").unwrap().unwrap(), b"1");
}

/// The WAL thread used to retry forever, so that dropping the store never returned.
#[test]
fn a_store_on_a_broken_disk_can_be_closed() {
    struct Broken(SimIo);
    impl StorageIo for Broken {
        fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
            self.0.read_at(o, b)
        }
        fn write_at(&self, _: u64, _: &[u8]) -> kvist_store::Result<()> {
            Err(std::io::Error::other("disk is gone").into())
        }
        fn sync(&self) -> kvist_store::Result<()> {
            Ok(())
        }
        fn len(&self) -> kvist_store::Result<u64> {
            self.0.len()
        }
        fn truncate(&self, l: u64) -> kvist_store::Result<()> {
            self.0.truncate(l)
        }
    }
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(Broken(SimIo::new())),
        Arc::new(SimClock::new(1_000)),
        StoreConfig::default(),
    )
    .unwrap();
    assert!(store.put("main", "a", "1").is_err());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        drop(store);
        tx.send(()).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
}

fn poll<F: Future + Unpin>(f: &mut F) -> Poll<F::Output> {
    Pin::new(f).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn row_locks_are_passed_on_in_order_and_detect_deadlocks() {
    let store = mem();
    let lock = |key: &[u8], owner| store.lock_row_async(1, key, owner);
    let Poll::Ready(held) = poll(&mut lock(b"a", 1)) else {
        panic!("free lock not granted")
    };
    let (mut second, mut third) = (lock(b"a", 2), lock(b"a", 3));
    assert!(poll(&mut second).is_pending() && poll(&mut third).is_pending());
    drop(held);
    // It is the turn of `second`. If it goes away, `third` follows.
    drop(second);
    let Poll::Ready(held) = poll(&mut third) else {
        panic!("lost wakeup")
    };
    assert!(store.try_lock_row(1, b"a", 4).is_none());
    drop(held);

    let _a = store.try_lock_row(1, b"a", 1).unwrap();
    let _b = store.try_lock_row(1, b"b", 2).unwrap();
    let (mut older, mut younger) = (lock(b"b", 1), lock(b"a", 2));
    assert!(poll(&mut older).is_pending() && poll(&mut younger).is_pending());
    assert!(younger.check_deadlock().is_ok());
    assert!(younger.check_deadlock().is_err());
    assert!(older.check_deadlock().and(older.check_deadlock()).is_ok());
}

/// Every commit reaches the listeners in order, also those made by a listener or abandoned.
#[test]
fn listeners_see_every_commit_in_order() {
    let store = mem();
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    store.on_commit_event_with_store(move |s, ev| {
        if ev.written_keys == [b"first".to_vec()] {
            s.put("main", "nested", "").unwrap();
        }
        tx.lock().unwrap().send(ev.commit_id).unwrap();
    });
    store.put("main", "first", "").unwrap();
    std::thread::scope(|sc| {
        for t in 0..4 {
            let store = &store;
            sc.spawn(move || {
                for i in 0..50 {
                    let mut b = WriteBatch::new("main");
                    b.put(format!("{t}:{i}"), "v");
                    let ok = |_: &ReadSnapshot, _: &mut _| Ok::<_, StoreError>(());
                    let (_, staged) = store.stage_commit(b, ok, || {}).unwrap();
                    if i % 5 > 0 {
                        staged.wait().unwrap();
                    }
                }
            });
        }
    });
    let seen: Vec<_> = (0..202)
        .map(|_| rx.recv_timeout(Duration::from_secs(10)).unwrap())
        .collect();
    assert!(seen.is_sorted(), "{seen:?}");
}

/// Without vacuum every commit's pages stay referenced forever.
#[test]
fn vacuum_bounds_file_growth_and_keeps_what_it_promises() {
    let clock = Arc::new(SimClock::new(1_000_000));
    let config = StoreConfig {
        sync_wal_on_commit: false,
        history_retention: Some(Duration::from_secs(10)),
        ..StoreConfig::default()
    };
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store =
        KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), config.clone()).unwrap();
    let write = |i: u32| {
        clock.advance(100);
        let key = format!("{:03}", i % 200);
        store.put("main", key, i.to_string().repeat(50)).unwrap();
    };
    (0..500).for_each(write);
    store.create_snapshot("old", "main").unwrap();
    let old = dump(&store, "main");
    let pinned_id = store.branch_head("main").unwrap();
    store.create_branch("dev", "main").unwrap();
    store.put("dev", "only-dev", "1").unwrap();

    let mut sizes = Vec::new();
    for round in 1..=6u32 {
        (round * 500..(round + 1) * 500).for_each(write);
        let at = clock.now_ms() - 10_000;
        let expected = store.read_branch_as_of("main", at).unwrap().commit_id();
        let report = store.vacuum().unwrap();
        assert!(report.commits_removed > 0 && report.pages_freed > 0);
        // 100 commits per 10 s, plus heads, the snapshot and the fork point.
        assert!(store.stats().commits <= 110, "{}", store.stats().commits);
        assert_eq!(
            store.read_branch_as_of("main", at).unwrap().commit_id(),
            expected
        );
        assert!(matches!(
            store.read_branch_as_of("main", at - 1),
            Err(StoreError::HistoryPruned { .. })
        ));
        sizes.push(store.stats().next_page_id);
    }
    // Up and down, as some rounds end with more unused pages at the end of the file than others.
    let peak = |sizes: &[u64]| *sizes.iter().max().unwrap();
    let (early, late) = (peak(&sizes[1..3]), peak(&sizes[3..]));
    assert!(late <= early + early / 10, "{sizes:?}");

    // The fork point survived, so the branch still merges cleanly.
    assert_eq!(store.merge_base("dev", "main").unwrap(), pinned_id);
    drop(store);
    let store = KvistStore::open_with_io(data, wal, clock, config).unwrap();
    assert_eq!(
        store
            .read_snapshot("old")
            .unwrap()
            .range(None, None)
            .unwrap(),
        old
    );
    assert!(store.read_branch_as_of("main", 1_000_000).is_err());
    store
        .merge_branch("dev", "main", MergeStrategy::AbortOnConflict)
        .unwrap();
    assert_eq!(store.get("main", b"only-dev").unwrap().unwrap(), b"1");
}

/// Changed pages used to stay in memory until the next checkpoint, 12 GB of them under load.
#[test]
fn changed_pages_are_written_before_the_checkpoint() {
    let data = Arc::new(FlakyIo {
        inner: SimIo::new(),
        fail: AtomicBool::new(false),
    });
    let (wal, clock) = (Arc::new(SimIo::new()), Arc::new(SimClock::new(1_000)));
    let open = || {
        let config = StoreConfig {
            cache_pages: 256,
            ..StoreConfig::default()
        };
        KvistStore::open_with_io(data.clone(), wal.clone(), clock.clone(), config).unwrap()
    };
    let put = |store: &KvistStore, range: std::ops::Range<u32>| {
        for i in range {
            store
                .put("main", format!("{:03}", i % 500), i.to_string())
                .unwrap();
            let dirty = store.stats().dirty_pages;
            assert!(dirty <= 300, "{dirty} changed pages in memory");
        }
    };
    let check = |store: &KvistStore, last: u32| {
        for i in last - 500..last {
            let val = store
                .get("main", format!("{:03}", i % 500).as_bytes())
                .unwrap();
            assert_eq!(val.unwrap(), i.to_string().into_bytes());
        }
    };
    let store = open();
    put(&store, 0..2_000);
    check(&store, 2_000);
    drop(store);

    // Recovery repeats all of these commits.
    data.inner.drop_unsynced();
    wal.drop_unsynced();
    let store = open();
    assert!(store.stats().dirty_pages <= 300);
    check(&store, 2_000);
    store.checkpoint().unwrap();

    // Only the background thread learns that these pages got lost, but the checkpoint must know.
    data.fail.store(true, Ordering::SeqCst);
    let mut i = 2_000;
    while data.fail.load(Ordering::SeqCst) {
        store
            .put("main", format!("{:03}", i % 500), i.to_string())
            .unwrap();
        i += 1;
    }
    assert!(store.checkpoint().is_err());
    drop(store);
    check(&open(), i);
}

/// Point reads do not pin a commit; vacuum must not hand their pages to a writer.
#[test]
fn vacuum_runs_alongside_readers_and_writers() {
    let config = StoreConfig {
        cache_pages: 64,
        sync_wal_on_commit: false,
        history_retention: Some(Duration::ZERO),
        ..StoreConfig::default()
    };
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(kvist_store::SystemClock),
        config,
    )
    .unwrap();
    // Every value repeats its own key, so reading a wrong page is noticed.
    let value = |k: u32, v: u32| format!("{k:05}:{v:010}").repeat(40);
    let mut wb = WriteBatch::new("main");
    for k in 0..500 {
        wb.put(format!("{k:05}"), value(k, 0));
    }
    store.commit(wb).unwrap();
    let stop = AtomicBool::new(false);
    let stopped = || stop.load(Ordering::Relaxed);
    std::thread::scope(|sc| {
        for t in 0..3u32 {
            let (store, stopped) = (&store, &stopped);
            sc.spawn(move || {
                let mut k = t * 100;
                while !stopped() {
                    k = (k * 31 + 7) % 500;
                    let v = store.get("main", format!("{k:05}").as_bytes());
                    let v = v.unwrap().unwrap();
                    let ok = v
                        .chunks(16)
                        .all(|c| c.starts_with(format!("{k:05}:").as_bytes()));
                    assert!(ok, "key {k} read {:?}", String::from_utf8_lossy(&v[..32]));
                }
            });
        }
        let (store, stopped, value) = (&store, &stopped, &value);
        sc.spawn(move || {
            let mut i = 0u32;
            while !stopped() {
                i += 1;
                let k = (i * 17) % 500;
                store.put("main", format!("{k:05}"), value(k, i)).unwrap();
            }
        });
        let end = std::time::Instant::now() + Duration::from_secs(2);
        let mut freed = 0;
        while std::time::Instant::now() < end {
            freed += store.vacuum().unwrap().pages_freed;
        }
        stop.store(true, Ordering::Relaxed);
        assert!(freed > 0);
    });
    assert_eq!(store.audit().unwrap().leaked, []);
    assert_eq!(dump(&store, "main").len(), 500);
}

/// Blocks the first read of a thread that has armed `STALL` until told to go on.
struct StallingIo {
    inner: Arc<SimIo>,
    started: mpsc::Sender<()>,
    resume: std::sync::Mutex<mpsc::Receiver<()>>,
}

thread_local!(static STALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

impl StorageIo for StallingIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        if STALL.replace(false) {
            self.started.send(()).unwrap();
            self.resume.lock().unwrap().recv().unwrap();
        }
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        self.inner.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        self.inner.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.inner.len()
    }
    fn truncate(&self, l: u64) -> kvist_store::Result<()> {
        self.inner.truncate(l)
    }
}

#[test]
fn vacuum_waits_for_point_reads_in_progress() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store = open(&data, &wal);
    store.put("main", "k", "1").unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let (started, on_start) = mpsc::channel();
    let (go, resume) = mpsc::channel();
    let io = StallingIo {
        inner: data,
        started,
        resume: std::sync::Mutex::new(resume),
    };
    let clock = Arc::new(SimClock::new(5_000));
    let config = StoreConfig {
        history_retention: Some(Duration::ZERO),
        ..StoreConfig::default()
    };
    let store = KvistStore::open_with_io(Arc::new(io), wal, clock, config).unwrap();
    std::thread::scope(|sc| {
        let reader = sc.spawn(|| {
            STALL.set(true);
            store.get("main", b"k").unwrap().unwrap()
        });
        on_start.recv().unwrap();
        store.put("main", "k", "2").unwrap();
        let vacuum = sc.spawn(|| store.vacuum().unwrap());
        std::thread::sleep(Duration::from_millis(200));
        let early = vacuum.is_finished();
        go.send(()).unwrap();
        assert!(!early, "freed pages under a running read");
        assert_eq!(reader.join().unwrap(), b"1");
        assert!(vacuum.join().unwrap().pages_freed > 0);
    });
}

/// If the last fsync before a restart failed, the newest commits are only in the cache of the
/// operating system. Whoever opens the store sees them, so they have to survive from then on.
#[test]
fn what_recovery_shows_is_durable() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store = open(&data, &wal);
    store.put("main", "k", "v").unwrap();
    let copy = |io: &SimIo| {
        let mut bytes = vec![0; io.len().unwrap() as usize];
        io.read_at(0, &mut bytes).unwrap();
        let copy = Arc::new(SimIo::new());
        copy.write_at(0, &bytes).unwrap();
        copy
    };
    let (data, wal) = (copy(&data), copy(&wal));
    let seen = dump(&open(&data, &wal), "main");
    assert_eq!(seen.len(), 1);
    data.drop_unsynced();
    wal.drop_unsynced();
    assert_eq!(dump(&open(&data, &wal), "main"), seen);
}

#[test]
fn duplicate_in_process_open_returns_locked() {
    let dir = std::env::temp_dir().join(format!("kvist-store-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let first = KvistStore::open(&dir, StoreConfig::default()).unwrap();
    let err = match KvistStore::open(&dir, StoreConfig::default()) {
        Ok(_) => panic!("expected StoreError::Locked on duplicate open"),
        Err(e) => e,
    };
    assert!(
        matches!(err, StoreError::Locked(_)),
        "expected StoreError::Locked, got {err:?}"
    );
    drop(first);
    let reopened = KvistStore::open(&dir, StoreConfig::default()).unwrap();
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

struct FailDataSyncIo {
    inner: Arc<SimIo>,
    fail_sync: Arc<AtomicBool>,
}

impl StorageIo for FailDataSyncIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        self.inner.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        if self.fail_sync.load(Ordering::SeqCst) {
            return Err(StoreError::Io(std::io::Error::other("injected sync fail")));
        }
        self.inner.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.inner.len()
    }
    fn truncate(&self, l: u64) -> kvist_store::Result<()> {
        self.inner.truncate(l)
    }
}

#[test]
fn writeback_sync_failure_blocks_checkpoint() {
    let data = Arc::new(SimIo::new());
    let wal = Arc::new(SimIo::new());
    let fail_sync = Arc::new(AtomicBool::new(false));
    let io = Arc::new(FailDataSyncIo {
        inner: data,
        fail_sync: fail_sync.clone(),
    });
    let store = KvistStore::open_with_io(
        io,
        wal,
        Arc::new(SimClock::new(1_000)),
        StoreConfig {
            auto_checkpoint_wal_bytes: 0,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.put("main", "k1", "v1").unwrap();
    fail_sync.store(true, Ordering::SeqCst);
    assert!(
        store.checkpoint().is_err(),
        "checkpoint must fail when data sync fails"
    );
}

#[test]
fn implicit_rowid_never_repeats_across_reopen_with_stationary_clock() {
    let data = Arc::new(SimIo::new());
    let wal = Arc::new(SimIo::new());
    let open_stationary = || {
        KvistStore::open_with_io(
            data.clone(),
            wal.clone(),
            Arc::new(SimClock::new(1_000)),
            StoreConfig::default(),
        )
        .unwrap()
    };

    let s1 = open_stationary();
    let r1 = s1.next_implicit_rowid();
    let r2 = s1.next_implicit_rowid();
    assert!(r2 > r1);
    s1.checkpoint().unwrap();
    drop(s1);

    let s2 = open_stationary();
    let r3 = s2.next_implicit_rowid();
    assert!(
        r3 > r2,
        "reopened store with stationary clock repeated rowid: r2={r2}, r3={r3}"
    );
}

#[test]
fn streaming_cursor_keeps_snapshot_pinned_across_gc() {
    let data = Arc::new(SimIo::new());
    let wal = Arc::new(SimIo::new());
    let store = KvistStore::open_with_io(
        data,
        wal,
        Arc::new(SimClock::new(1_000)),
        StoreConfig {
            history_retention: Some(Duration::ZERO),
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let mut wb = WriteBatch::new("main");
    for i in 0..200u32 {
        wb.put(format!("k{i:04}"), format!("v0-{i:04}").repeat(20));
    }
    store.commit(wb).unwrap();
    store.checkpoint().unwrap();

    let snap = store.read_branch("main").unwrap();
    let mut cursor = snap.cursor(None, None).unwrap();
    // Drop ReadSnapshot immediately; cursor must retain its own MVCC SnapshotPin!
    drop(snap);

    for round in 1..=5u32 {
        let mut wb = WriteBatch::new("main");
        for i in 0..200u32 {
            wb.put(format!("k{i:04}"), format!("v{round}-{i:04}").repeat(20));
        }
        store.commit(wb).unwrap();
        store.checkpoint().unwrap();
    }
    let _ = store.vacuum().unwrap();

    let mut seen = 0usize;
    loop {
        let batch = cursor.next_batch(64).unwrap();
        if batch.is_empty() {
            break;
        }
        for (k, v) in batch {
            let ks = String::from_utf8(k).unwrap();
            let vs = String::from_utf8(v).unwrap();
            assert!(
                vs.starts_with("v0-"),
                "cursor saw overwritten value for {ks}"
            );
            seen += 1;
        }
    }
    assert_eq!(seen, 200);
}

#[test]
fn advisory_locks_belong_to_one_branch() {
    let store = mem();
    store.create_branch("feat", "main").unwrap();
    let key = |branch: &str| AdvisoryKey {
        branch_id: store.branch_id(branch).unwrap(),
        database: "postgres".into(),
        is_pair: false,
        key: 42,
    };
    let [a, b, c] = [(); 3].map(|()| KvistStore::new_lock_owner());

    assert!(store.try_advisory_lock(&key("main"), a, false));
    assert!(store.try_advisory_lock(&key("feat"), b, false));
    assert!(!store.try_advisory_lock(&key("main"), b, false));

    // A new branch with the old name has none of the old locks.
    store.delete_branch("feat").unwrap();
    store.create_branch("feat", "main").unwrap();
    assert!(store.try_advisory_lock(&key("feat"), c, false));
}

#[test]
fn open_read_only_handles_preallocated_wal_tail() {
    let dir = std::env::temp_dir().join(format!("kvist-store-ro-wal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = KvistStore::open(
        &dir,
        StoreConfig {
            auto_checkpoint_wal_bytes: 0,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.put("main", "hello", "world").unwrap();
    drop(store);

    // Append trailing zero bytes to simulate preallocated/torn WAL tail.
    let wal_path = dir.join("kvist.wal");
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&wal_path)
        .unwrap();
    use std::io::Write;
    f.write_all(&[0u8; 4096]).unwrap();
    drop(f);

    let ro = KvistStore::open_read_only(&dir, StoreConfig::default()).unwrap();
    assert_eq!(
        ro.get("main", b"hello").unwrap().as_deref(),
        Some(&b"world"[..])
    );
    drop(ro);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_branch_if_id_protects_recreated_branch() {
    let store = mem();
    store.create_branch("ephemeral", "main").unwrap();
    let old_id = store
        .list_branches()
        .into_iter()
        .find(|b| b.name == "ephemeral")
        .unwrap()
        .id;
    store
        .delete_branch_if_id("ephemeral", Some(old_id))
        .unwrap();
    store.create_branch("ephemeral", "main").unwrap();
    store.put("ephemeral", "k", "new").unwrap();

    // A stale delete using the old branch ID must NOT delete the recreated branch.
    assert!(
        store
            .delete_branch_if_id("ephemeral", Some(old_id))
            .is_err()
    );
    assert_eq!(
        store.get("ephemeral", b"k").unwrap().as_deref(),
        Some(&b"new"[..])
    );
}

/// A schema diff reads only the catalog keys, however many rows differ.
#[test]
fn a_diff_of_a_key_range_reads_only_that_range() {
    let store = mem();
    let put_all = |branch: &str, step: usize, val: &str| {
        let mut b = WriteBatch::new(branch);
        for i in (0..20_000).step_by(step) {
            b.put(format!("k{i:05}"), val.repeat(i % 40 + 1));
        }
        store.commit(b).unwrap();
    };
    put_all("main", 1, "a");
    store.create_branch("dev", "main").unwrap();
    // Splits and merges pages, so the two trees do not line up everywhere.
    put_all("dev", 3, "bcd");
    let mut b = WriteBatch::new("dev");
    for i in 6_000..9_000 {
        b.delete(format!("k{i:05}"));
    }
    b.put("k05000x", "v".repeat(20_000)); // overflow pages
    store.commit(b).unwrap();

    let (a, b) = (
        store.read_branch("main").unwrap(),
        store.read_branch("dev").unwrap(),
    );
    let key = |d: &DiffEntry| match d {
        DiffEntry::Added { key, .. }
        | DiffEntry::Removed { key, .. }
        | DiffEntry::Modified { key, .. } => key.clone(),
    };
    let (all, full) = store.diff_snapshots(&a, &b, DiffRange::default()).unwrap();
    assert!(all.len() > 8_000 && full.pages_visited > 300, "{full:?}");
    let bounds = [
        "", "k", "k00000", "k00001", "k00300", "k04999", "k05000x", "k05001", "k06500", "k08999",
        "k12345", "k19999", "k2", "z",
    ];
    for (i, lo) in bounds.iter().enumerate() {
        for hi in bounds[i..].iter().map(Some).chain([None]) {
            let range = DiffRange {
                start: Some(lo.as_bytes()),
                end: hi.map(|h| h.as_bytes()),
            };
            let want: Vec<_> = (all.iter())
                .filter(|d| {
                    let k = key(d);
                    k >= lo.as_bytes().to_vec() && hi.is_none_or(|h| k < h.as_bytes().to_vec())
                })
                .cloned()
                .collect();
            for (x, y, flip) in [(&a, &b, false), (&b, &a, true)] {
                let (got, _) = store.diff_snapshots(x, y, range).unwrap();
                if flip {
                    assert!(got.iter().map(key).eq(want.iter().map(key)), "{lo} {hi:?}");
                } else {
                    assert_eq!(got, want, "{lo} {hi:?}");
                }
            }
        }
    }
    let narrow = DiffRange {
        start: Some(b"k00300"),
        end: Some(b"k00310"),
    };
    let (_, stats) = store.diff_snapshots(&a, &b, narrow).unwrap();
    assert!(stats.pages_visited <= 20, "{stats:?}");
}

/// Every change of what a branch looks like must be noticed there, and nowhere else.
#[test]
fn catalog_versions_change_only_on_the_branch_that_changed() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let st = open(&data, &wal);
    let versions = |st: &KvistStore| -> Vec<u64> {
        ["main", "a", "b"]
            .map(|b| st.branch_info(b).map_or(0, |i| i.catalog.get()))
            .to_vec()
    };
    let ddl = |branch: &str, n: u8| {
        st.put(branch, vec![0x01, b't', n], vec![n]).unwrap();
    };
    st.create_branch("a", "main").unwrap();
    st.create_branch("b", "main").unwrap();
    st.create_snapshot("s", "main").unwrap();
    let old_a = st.branch_info("a").unwrap().catalog;
    let publish = |create: bool, keep_parent: bool| {
        let (b, msg) = ("b", "restored");
        st.publish_branch_root("a", None, b, create, keep_parent, msg)
            .unwrap();
    };
    let steps: [(&str, usize, &dyn Fn()); 13] = [
        ("ddl", 1, &|| ddl("a", 1)),
        ("ddl in another database", 1, &|| {
            st.put("a", b"\x10db\0\x01t".to_vec(), "x").unwrap();
        }),
        ("dropped table", 1, &|| {
            st.delete("a", vec![0x01, b't', 1]).unwrap();
        }),
        ("reset", 1, &|| {
            st.reset_branch_to_branch("a", "main").unwrap()
        }),
        ("restore", 1, &|| {
            st.restore_snapshot("s", "a").unwrap();
        }),
        ("restore at a time", 1, &|| {
            st.restore_branch_at_time("a", None, "main", u64::MAX)
                .unwrap();
        }),
        ("ddl on b", 2, &|| ddl("b", 2)),
        ("merge", 0, &|| {
            let how = MergeStrategy::AbortOnConflict;
            st.merge_branch("b", "main", how).unwrap();
        }),
        ("merge batch", 0, &|| {
            let mut wb = WriteBatch::new("main").with_second_parent(st.branch_head("b").unwrap());
            wb.put(vec![0x01, b't', 3], "x");
            st.commit(wb).unwrap();
        }),
        ("published over", 1, &|| publish(false, true)),
        ("published as a new root", 1, &|| publish(false, false)),
        ("delete and publish", 1, &|| {
            st.delete_branch("a").unwrap();
            publish(true, false);
        }),
        ("delete and recreate", 1, &|| {
            st.delete_branch("a").unwrap();
            st.create_branch("a", "main").unwrap();
        }),
    ];
    let mut seen = versions(&st);
    // Caches are looked up by version alone, so it must be unique in the whole store.
    assert_eq!(
        seen.iter().collect::<std::collections::HashSet<_>>().len(),
        3
    );
    for (what, changed, step) in steps {
        let before = versions(&st);
        step();
        let after = versions(&st);
        for i in 0..3 {
            assert_eq!(before[i] != after[i], i == changed, "{what}: branch {i}");
        }
        assert!(!seen.contains(&after[changed]), "{what}: version reused");
        let (snap, ver) = st.read_branch_versioned("a").unwrap();
        assert_eq!(
            (snap.commit_id(), ver),
            (st.branch_head("a").unwrap(), after[1])
        );
        seen.extend(after);
    }
    assert_ne!(old_a.get(), versions(&st)[1]);

    // Rows and sequences are no schema change.
    let before = versions(&st);
    st.put("a", vec![0x02, 1], "row").unwrap();
    st.put("a", b"\x01cat/seq/s".to_vec(), "1").unwrap();
    assert_eq!(versions(&st), before);

    drop(st);
    let after = versions(&open(&data, &wal));
    assert!(after.iter().all(|v| *v != 0 && !seen.contains(v)));
}

#[test]
fn a_shortened_scan_reads_part_of_a_value_and_survives_vacuum() {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SimClock::new(1_000)),
        StoreConfig {
            history_retention: Some(Duration::ZERO),
            ..StoreConfig::default()
        },
    )
    .unwrap();
    // Around the inline limit and the size of a page.
    let sizes = [
        0, 10, 899, 900, 901, 4000, 4063, 4064, 4065, 8128, 8129, 50_000,
    ];
    let value = |round: u8, len: usize| -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8 ^ (round * 7)).collect()
    };
    let write = |round| {
        let mut wb = WriteBatch::new("main");
        for (i, len) in sizes.iter().enumerate() {
            wb.put(format!("k{i:02}"), value(round, *len));
        }
        store.commit(wb).unwrap();
        store.checkpoint().unwrap();
    };
    write(0);
    let snap = store.read_branch("main").unwrap();
    for (skip, take) in [
        (0, 0),
        (0, 10),
        (5, 4059),
        (4064, 1),
        (4063, 2),
        (9000, 40_000),
    ] {
        let expected: Vec<Vec<u8>> = (sizes.iter())
            .map(|&len| {
                let whole = value(0, len);
                whole
                    .get(skip..skip + take)
                    .map_or(whole.clone(), <[u8]>::to_vec)
            })
            .collect();
        let shorten = |v: &mut kvist_store::ValueReader<'_>| {
            let mut out = Vec::new();
            let ok = v.skip(skip)? && v.read(take, &mut out)?;
            Ok(ok.then_some(out))
        };
        let rows = snap.range_shortened(None, None, None, &shorten).unwrap();
        let values: Vec<Vec<u8>> = rows.into_iter().map(|(_, v)| v).collect();
        assert_eq!(values, expected);
        for (i, v) in expected.iter().enumerate() {
            let got = snap.get_shortened(format!("k{i:02}").as_bytes(), &shorten);
            assert_eq!(got.unwrap().as_ref(), Some(v));
        }
        let limited = snap.range_shortened(Some(b"k03"), None, Some(2), &shorten);
        assert_eq!(limited.unwrap().len(), 2);
        let backward = snap.range_rev_shortened(None, None, 20, &shorten).unwrap();
        let backward: Vec<Vec<u8>> = backward.into_iter().rev().map(|(_, v)| v).collect();
        assert_eq!(backward, expected);
    }

    // Replace and vacuum every value while a scan is part of the way through one.
    let round = std::cell::Cell::new(0);
    let rounds = std::sync::Mutex::new(round);
    let shorten = |v: &mut kvist_store::ValueReader<'_>| {
        let mut out = Vec::new();
        if !v.read(100, &mut out)? {
            return Ok(None);
        }
        let round = rounds.lock().unwrap();
        round.set(round.get() + 1);
        write(round.get());
        store.vacuum().unwrap();
        write(round.get());
        while let Some([b]) = v.array()? {
            out.push(b);
        }
        Ok(Some(out))
    };
    let rows = snap.range_shortened(None, None, None, &shorten).unwrap();
    for ((_, v), len) in rows.iter().zip(sizes) {
        assert_eq!(*v, value(0, len));
    }
}

/// Starting threads takes longer than reading the first bytes of a few large values.
#[test]
fn a_scan_of_few_rows_only_uses_threads_for_the_bytes_it_reads() {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SimClock::new(1_000)),
        StoreConfig::default(),
    )
    .unwrap();
    let mut wb = WriteBatch::new("main");
    for i in 0..90 {
        // Long keys, so that the rows are in several leaves.
        wb.put(format!("{i:0300}"), vec![1; 100_000]);
    }
    store.commit(wb).unwrap();
    let snap = store.read_branch("main").unwrap();
    let threads = |shorten: Option<&kvist_store::Shorten<'_>>| {
        let count = |rows: &mut u32, _: &[u8], _: &[u8]| {
            *rows += 1;
            Ok::<_, StoreError>(true)
        };
        let rows = snap
            .parallel_for_each_prefix_shortened(b"", shorten, || 0, count)
            .unwrap();
        assert_eq!(rows.iter().sum::<u32>(), 90);
        rows.len()
    };
    let read = |skip: usize| {
        move |v: &mut kvist_store::ValueReader<'_>| {
            let mut out = Vec::new();
            let ok = v.skip(skip)? && v.read(10, &mut out)?;
            Ok(ok.then_some(out))
        }
    };
    assert_eq!(threads(Some(&read(0))), 1);
    assert_eq!(threads(Some(&read(500))), 1);
    if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        assert!(threads(Some(&read(90_000))) > 1);
        // Too short, so the whole value is read.
        assert!(threads(Some(&read(100_000))) > 1);
        assert!(threads(None) > 1);
    }
}
