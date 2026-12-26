//! Vacuum only looks at what changed since the last one, and still finds every unused page.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::Duration;

use kvist_store::{
    KvistStore, MergeStrategy, PAGE_SIZE, PageAudit, SimClock, SimIo, StorageIo, StoreConfig,
    StoreError, SystemClock, WriteBatch,
};
use rand::prelude::*;
use rand::rngs::StdRng;

/// Counts how often the data file is used.
#[derive(Default)]
struct CountingIo {
    disk: SimIo,
    /// The page that cannot be read, if any.
    bad_page: AtomicU64,
    reads: AtomicU64,
    writes: AtomicU64,
}

impl StorageIo for CountingIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.reads.fetch_add(1, SeqCst);
        let pages = o / PAGE_SIZE as u64..(o + b.len() as u64).div_ceil(PAGE_SIZE as u64);
        let bad = self.bad_page.load(SeqCst);
        if bad > 0 && pages.contains(&bad) {
            return Err(std::io::Error::other("bad sector").into());
        }
        self.disk.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        self.writes.fetch_add(1, SeqCst);
        self.disk.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        self.writes.fetch_add(1, SeqCst);
        self.disk.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.disk.len()
    }
    fn truncate(&self, len: u64) -> kvist_store::Result<()> {
        self.writes.fetch_add(1, SeqCst);
        self.disk.truncate(len)
    }
}

struct Disks {
    data: Arc<CountingIo>,
    wal: Arc<SimIo>,
    clock: Arc<SimClock>,
    retention: Option<Duration>,
}

impl Disks {
    fn new(retention: Option<Duration>) -> Self {
        Self {
            data: Arc::default(),
            wal: Arc::default(),
            clock: Arc::new(SimClock::new(1_000_000)),
            retention,
        }
    }

    fn open(&self) -> KvistStore {
        let config = StoreConfig {
            // Small, so that looking at a tree has to read the disk.
            cache_pages: 512,
            sync_wal_on_commit: false,
            auto_checkpoint_wal_bytes: 0,
            background_checkpoints: true,
            history_retention: self.retention,
        };
        let (data, wal) = (self.data.clone(), self.wal.clone());
        KvistStore::open_with_io(data, wal, self.clock.clone(), config).unwrap()
    }

    /// Runs `f` and returns how many reads and writes that took.
    fn count<T>(&self, f: impl FnOnce() -> T) -> (T, u64, u64) {
        let io = &self.data;
        let (reads, writes) = (io.reads.load(SeqCst), io.writes.load(SeqCst));
        let res = f();
        let (reads, writes) = (
            io.reads.load(SeqCst) - reads,
            io.writes.load(SeqCst) - writes,
        );
        (res, reads, writes)
    }

    /// Each commit changes one of `ROWS`.
    fn commits(&self, store: &KvistStore, branch: &str, commits: u32) {
        for i in 0..commits {
            self.clock.advance(1);
            let row = i.wrapping_mul(7_919) % ROWS;
            store
                .put(branch, format!("{row:05}"), vec![i as u8; 100])
                .unwrap();
        }
    }
}

/// Few, as an audit reads the whole tree of each commit.
const ROWS: u32 = 200;

fn load(store: &KvistStore) {
    let mut wb = WriteBatch::new("main");
    for row in 0..ROWS {
        wb.put(format!("{row:05}"), vec![0; 100]);
    }
    wb.put("large", vec![1; 30_000]);
    store.commit(wb).unwrap();
}

/// Every page is either used by a commit or free.
fn exact_audit(store: &KvistStore, ctx: &str) -> PageAudit {
    let audit = store.audit().unwrap();
    assert_eq!((audit.old_metadata, &audit.leaked), (0, &vec![]), "{ctx}");
    let allocated = store.stats().next_page_id as usize - 3;
    assert_eq!(audit.live + audit.free, allocated, "{ctx}: {audit:?}");
    audit
}

#[test]
fn a_vacuum_with_nothing_to_do_does_not_touch_the_disk() {
    for retention in [None, Some(Duration::from_secs(2))] {
        let disks = Disks::new(retention);
        let store = disks.open();
        load(&store);
        disks.commits(&store, "main", 3_000);
        store.create_branch("dev", "main").unwrap();
        disks.commits(&store, "dev", 100);
        // Nothing is known about the pages yet.
        let (_, reads, _) = disks.count(|| store.vacuum().unwrap());
        assert!(reads > 100, "{reads}");
        store.gc_pages(true).unwrap();
        store.vacuum().unwrap();
        for _ in 0..3 {
            let (report, reads, writes) = disks.count(|| store.vacuum().unwrap());
            assert_eq!(report, Default::default(), "{retention:?}");
            assert_eq!((reads, writes), (0, 0), "{retention:?}");
        }
        exact_audit(&store, "idle");

        let (freed, reads, writes) = disks.count(|| store.gc_pages(true).unwrap());
        assert_eq!((freed, reads, writes), (0, 0, 0));
        // Without any change, time alone can only make more commits expire.
        if retention.is_some() {
            store.vacuum().unwrap();
            disks.clock.advance(500);
            assert!(store.vacuum().unwrap().commits_removed > 0);
            exact_audit(&store, "expired");
        }
    }
}

/// New commits only add pages. Just the metadata of the checkpoints before the last is unused.
#[test]
fn a_vacuum_after_new_commits_does_not_look_at_trees() {
    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    store.vacuum().unwrap();
    for round in 0..5 {
        disks.commits(&store, "main", 500);
        store.create_branch(&format!("b{round}"), "main").unwrap();
        store.create_snapshot(&format!("s{round}"), "main").unwrap();
        store.checkpoint().unwrap();
        disks.commits(&store, "main", 10);
        store.checkpoint().unwrap();
        // More commits, so that no unused page is the last one in the file.
        disks.commits(&store, "main", 10);
        let (report, reads, writes) = disks.count(|| store.vacuum().unwrap());
        assert_eq!((report.commits_removed, reads, writes), (0, 0, 0));
        assert!(report.pages_freed > 0, "{report:?}");
        exact_audit(&store, "after new commits");
        // They are used again, and are on the free list on disk from the next checkpoint on.
        store.checkpoint().unwrap();
        let free = store.stats().free_pages;
        assert_eq!(disks.open().stats().free_pages, free);
    }
}

/// Whatever drops a commit is noticed, and all of its pages are found.
#[test]
fn every_way_to_drop_commits_frees_their_pages() {
    type Step = fn(&KvistStore, &Disks);
    // What happens before a vacuum that knows all pages, and after it.
    let cases: &[(&str, Step, Step)] = &[
        (
            "branch deleted",
            |_, _| {},
            |s, _| s.delete_branch("dev").unwrap(),
        ),
        (
            "branch reset",
            |_, _| {},
            |s, _| s.reset_branch_to_branch("dev", "main").unwrap(),
        ),
        (
            // The restore itself drops nothing: one can still go back to before it.
            "branch deleted after a restore",
            |s, _| assert!(s.restore_snapshot("start", "dev").is_ok()),
            |s, _| s.delete_branch("dev").unwrap(),
        ),
        (
            "snapshot deleted",
            |s, _| {
                s.create_snapshot("dev", "dev").unwrap();
                s.delete_branch("dev").unwrap();
            },
            |s, _| s.delete_snapshot("dev").unwrap(),
        ),
        (
            "branch replaced",
            |_, _| {},
            |s, _| {
                s.publish_branch_root("dev", None, "main", false, false, "import")
                    .unwrap();
            },
        ),
        (
            "branch merged and deleted",
            |_, _| {},
            |s, d| {
                s.merge_branch("dev", "main", MergeStrategy::SourceWins)
                    .unwrap();
                s.reset_branch_to_branch("main", "dev").unwrap();
                d.commits(s, "main", 10);
            },
        ),
        (
            "branch created and deleted in between",
            |s, _| s.delete_branch("dev").unwrap(),
            |s, d| {
                s.create_branch("tmp", "main").unwrap();
                d.commits(s, "tmp", 300);
                s.delete_branch("tmp").unwrap();
            },
        ),
    ];
    for (ctx, prepare, drop_commits) in cases {
        let disks = Disks::new(None);
        let store = disks.open();
        load(&store);
        store.create_snapshot("start", "main").unwrap();
        disks.commits(&store, "main", 300);
        store.create_branch("dev", "main").unwrap();
        disks.commits(&store, "dev", 300);
        store.put("dev", "large", vec![2; 5 * PAGE_SIZE]).unwrap();
        prepare(&store, &disks);
        store.gc_pages(true).unwrap();
        exact_audit(&store, ctx);

        drop_commits(&store, &disks);
        let commits = store.stats().commits;
        assert!(store.gc_pages(true).unwrap() > 0, "{ctx}");
        assert!(store.stats().commits < commits, "{ctx}");
        let audit = exact_audit(&store, ctx);

        // The first one after a restart does not rely on anything it knows.
        store.checkpoint().unwrap();
        drop(store);
        let store = disks.open();
        store.gc_pages(true).unwrap();
        let after = exact_audit(&store, ctx);
        let metadata = |a: &PageAudit| a.live.abs_diff(audit.live);
        assert!(metadata(&after) <= 2, "{ctx}: {audit:?} {after:?}");
    }
}

#[test]
fn what_a_restore_undid_is_dropped_when_it_is_too_old() {
    let disks = Disks::new(Some(Duration::from_secs(2)));
    let store = disks.open();
    load(&store);
    store.create_snapshot("start", "main").unwrap();
    disks.commits(&store, "main", 300);
    let undone_ms = 1_000_300;
    disks.clock.advance(1);
    store.restore_snapshot("start", "main").unwrap();
    let row = |branch: &str| store.get(branch, b"00000").unwrap().unwrap();
    assert_eq!(row("main"), vec![0; 100]);

    store.vacuum().unwrap();
    store
        .create_branch_at_time("undone", "main", undone_ms)
        .unwrap();
    assert_ne!(row("undone"), vec![0; 100]);
    store.delete_branch("undone").unwrap();
    let before = exact_audit(&store, "young");

    disks.clock.advance(3_000);
    store.vacuum().unwrap();
    let after = exact_audit(&store, "old");
    assert!(after.live < before.live / 2, "{before:?} {after:?}");
    assert_eq!(row("main"), vec![0; 100]);
}

#[test]
fn a_vacuum_notices_when_a_reader_is_done() {
    let disks = Disks::new(Some(Duration::ZERO));
    let store = disks.open();
    load(&store);
    store.create_branch("dev", "main").unwrap();
    disks.commits(&store, "dev", 100);
    let reader = store.read_branch("dev").unwrap();
    store.delete_branch("dev").unwrap();
    disks.clock.advance(1);
    for prune in [
        |s: &KvistStore| s.vacuum().unwrap().pages_freed,
        |s: &KvistStore| s.gc_pages(true).unwrap(),
    ] {
        prune(&store);
        prune(&store);
        exact_audit(&store, "with a reader");
        assert_eq!(prune(&store), 0);
        assert_eq!(reader.range(None, None).unwrap().len(), ROWS as usize + 1);
    }
    drop(reader);
    assert!(store.gc_pages(true).unwrap() > 0);
    assert_eq!(store.stats().commits, 1);
    exact_audit(&store, "without a reader");
}

/// Nothing gets unused here, but the end of the file is.
#[test]
fn a_vacuum_without_garbage_still_cuts_off_the_end_of_the_file() {
    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    store.vacuum().unwrap();
    let before = store.stats().next_page_id;
    let mut wb = WriteBatch::new("main");
    for i in 0..100u32 {
        wb.put(i.to_be_bytes(), vec![2; 20_000]);
    }
    wb.put(vec![0xFF; 5_000], "the key is too long");
    assert!(store.commit(wb).is_err());
    store.checkpoint().unwrap();
    assert!(store.stats().next_page_id > before + 500);

    let (report, reads, _) = disks.count(|| store.vacuum().unwrap());
    assert!(report.pages_truncated > 500, "{report:?}");
    assert_eq!(reads, 0);
    let stats = store.stats();
    assert!(stats.next_page_id <= before + 2, "{stats:?}");
    assert!(disks.data.len().unwrap() <= stats.next_page_id * PAGE_SIZE as u64);
    exact_audit(&store, "cut off");
    let (report, reads, writes) = disks.count(|| store.vacuum().unwrap());
    assert_eq!((report, reads, writes), (Default::default(), 0, 0));
}

#[test]
fn a_vacuum_after_a_crash_finds_pages_that_nobody_knows_about() {
    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    store.create_branch("dev", "main").unwrap();
    disks.commits(&store, "dev", 500);
    store.vacuum().unwrap();
    store.delete_branch("dev").unwrap();
    store.checkpoint().unwrap();
    disks.commits(&store, "main", 5);
    store.wait_durable().unwrap();
    disks.data.disk.drop_unsynced();
    disks.wal.drop_unsynced();
    drop(store);

    let store = disks.open();
    assert!(store.gc_pages(true).unwrap() > 500);
    assert_eq!(store.stats().commits, 7);
    exact_audit(&store, "after a crash");
}

/// Commits share nearly all pages, so what a branch leaves behind does not depend on how much
/// history there is besides it.
#[test]
fn deleting_a_branch_does_not_read_the_history_of_others() {
    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    disks.commits(&store, "main", 3_000);
    let agent = |commits| {
        store.create_branch("agent", "main").unwrap();
        disks.commits(&store, "agent", commits);
    };
    agent(10);
    store.delete_branch("agent").unwrap();
    let (_, all, _) = disks.count(|| store.gc_pages(true).unwrap());

    // Nobody has looked at these pages yet, and nobody needs to.
    agent(100);
    store.delete_branch("agent").unwrap();
    let (freed, reads, _) = disks.count(|| store.gc_pages(true).unwrap());
    assert!(freed >= 200, "{freed}");
    assert_eq!(reads, 0);
    exact_audit(&store, "not counted");

    agent(100);
    store.create_branch("other", "main").unwrap();
    store.delete_branch("other").unwrap();
    disks.commits(&store, "main", 1);
    store.create_branch("tmp", "main").unwrap();
    disks.commits(&store, "tmp", 1);
    store.delete_branch("tmp").unwrap();
    // Counts the pages of `agent`.
    store.gc_pages(true).unwrap();
    store.delete_branch("agent").unwrap();
    let (freed, reads, _) = disks.count(|| store.gc_pages(true).unwrap());
    assert!(freed >= 200, "{freed}");
    assert!(reads < 100 && reads * 5 < all, "{reads}, not {all}");
    exact_audit(&store, "counted");
}

/// The copy must not have pages that are neither used nor free, whatever happens while it is made.
#[test]
fn a_backup_after_a_vacuum_accounts_for_every_page() {
    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    store.checkpoint().unwrap();
    store.vacuum().unwrap();
    let backup = store.read_checkpoint().unwrap();
    // Uses all pages that are free by now.
    store.checkpoint().unwrap();
    disks.commits(&store, "main", 100);
    store.checkpoint().unwrap();

    let copy = Disks::new(None);
    for pid in 0..backup.total_pages() {
        let page = backup.read_page_checked(pid).unwrap();
        copy.data.write_at(pid * PAGE_SIZE as u64, &page).unwrap();
    }
    let audit = copy.open().audit().unwrap();
    assert_eq!(audit.leaked, []);
}

#[test]
fn a_vacuum_with_nothing_to_free_makes_commits_durable() {
    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    store.vacuum().unwrap();
    disks.commits(&store, "main", 10);
    assert_eq!(store.vacuum().unwrap(), Default::default());
    disks.data.disk.drop_unsynced();
    disks.wal.drop_unsynced();
    drop(store);
    assert_eq!(disks.open().stats().commits, 12);
}

#[test]
fn unreadable_pages_only_matter_while_they_are_used() {
    let mut failed = 0;
    for seed in 0..8 {
        let mut rng = StdRng::seed_from_u64(seed);
        let disks = Disks::new(Some(Duration::from_millis(50)));
        let store = disks.open();
        load(&store);
        for round in 0..12 {
            let ctx = format!("seed={seed} round={round}");
            for _ in 0..rng.random_range(1..60) {
                disks.clock.advance(1);
                let mut wb = WriteBatch::new("main");
                for _ in 0..rng.random_range(1..20) {
                    wb.put(format!("{:05}", rng.random_range(0..3_000)), vec![1; 300]);
                }
                store.commit(wb).unwrap();
            }
            store.checkpoint().unwrap();
            let bad = rng.random_range(3..store.stats().next_page_id);
            disks.data.bad_page.store(bad, SeqCst);
            let first = store.vacuum();
            disks.data.bad_page.store(0, SeqCst);
            failed += u32::from(first.is_err());
            // Whatever the one before has missed.
            store.vacuum().unwrap();
            exact_audit(&store, &ctx);
        }
    }
    assert!(failed > 0);

    let disks = Disks::new(None);
    let store = disks.open();
    load(&store);
    store.create_branch("dev", "main").unwrap();
    disks.commits(&store, "dev", 1_500);
    let unused = store.stats().next_page_id - 10;
    disks.commits(&store, "main", 1_000);
    store.checkpoint().unwrap();
    store.delete_branch("dev").unwrap();
    disks.data.bad_page.store(unused, SeqCst);
    assert!(store.gc_pages(true).unwrap() > 1_500);
}

/// Commits that are made while GC runs are not part of what it has counted.
#[test]
fn vacuums_run_while_branches_come_and_go() {
    const KEYS: u32 = 1_000;
    let value = |key: u32, times: usize| format!("{key:05}").repeat(times);
    for retention_ms in [0, 30] {
        let config = StoreConfig {
            cache_pages: 64,
            sync_wal_on_commit: false,
            auto_checkpoint_wal_bytes: 200_000,
            background_checkpoints: true,
            history_retention: Some(Duration::from_millis(retention_ms)),
        };
        let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
        let store = KvistStore::open_with_io(data, wal, Arc::new(SystemClock), config).unwrap();
        let mut wb = WriteBatch::new("main");
        for key in 0..KEYS {
            wb.put(format!("{key:05}"), value(key, 30));
        }
        store.commit(wb).unwrap();

        let stop = AtomicBool::new(false);
        /// Also if there is a panic, or the others would never end.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        std::thread::scope(|scope| {
            for t in 0..3u64 {
                let (store, stop) = (&store, &stop);
                scope.spawn(move || {
                    let _stop = Stop(stop);
                    let mut rng = StdRng::seed_from_u64(t);
                    let mine = format!("t{t}");
                    while !stop.load(SeqCst) {
                        match store.create_branch(&mine, "main") {
                            Ok(_) | Err(StoreError::BranchAlreadyExists(_)) => {}
                            // The head has moved on, and a vacuum dropped it.
                            Err(StoreError::CommitNotFound(_)) => continue,
                            Err(e) => panic!("{e}"),
                        }
                        for _ in 0..rng.random_range(1..40) {
                            let on = if rng.random_bool(0.3) { "main" } else { &mine };
                            let mut wb = WriteBatch::new(on);
                            for _ in 0..rng.random_range(1..6) {
                                let key = rng.random_range(0..KEYS);
                                let times = if rng.random_bool(0.05) { 2_000 } else { 30 };
                                wb.put(format!("{key:05}"), value(key, times));
                            }
                            store.commit(wb).unwrap();
                        }
                        let snapshot = store.read_branch(&mine).unwrap();
                        if rng.random_bool(0.7) {
                            store.delete_branch(&mine).unwrap();
                        }
                        let rows = snapshot.range(None, None).unwrap();
                        assert_eq!(rows.len(), KEYS as usize);
                        for (key, value) in rows {
                            assert!(value.chunks(5).all(|part| part == key), "{key:?}");
                        }
                    }
                });
            }
            let _stop = Stop(&stop);
            let end = std::time::Instant::now() + Duration::from_secs(3);
            for i in 0.. {
                if std::time::Instant::now() > end || stop.load(SeqCst) {
                    break;
                }
                match i % 5 {
                    0 => assert!(store.gc_pages(true).is_ok()),
                    1 => assert!(store.gc_pages(false).is_ok()),
                    _ => assert!(store.vacuum().is_ok()),
                }
                if i % 3 == 0 {
                    assert_eq!(store.audit().unwrap().leaked, []);
                }
            }
        });
        store.gc_pages(true).unwrap();
        store.vacuum().unwrap();
        exact_audit(&store, "at the end");
    }
}
