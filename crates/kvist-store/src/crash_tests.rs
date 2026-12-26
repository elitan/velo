//! Crashes at any moment of a checkpoint, a vacuum or a recovery, with commits running alongside.
//!
//! The deterministic simulation in `dst` only crashes between two operations of one thread. Here,
//! every write and sync of a real multi-threaded run is recorded. Any prefix of that recording is
//! a possible crash: what was synced is there, and anything later may be there, missing or torn.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use parking_lot::Mutex;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::{KvistStore, Result, SimIo, StorageIo, StoreConfig, SystemClock, WriteBatch};

const DATA: usize = 0;
const WAL: usize = 1;

enum Event {
    Write(usize, u64, Vec<u8>),
    Truncate(usize, u64),
    /// Everything before the event with this number is on disk.
    Synced(usize, usize),
    /// Two threads wrote to a file at once. The older content could end up on top.
    Overlap,
    /// The commit `n` of writer `t` was acknowledged.
    Acked(u32, u32),
}

type Log = Arc<Mutex<Vec<Event>>>;

struct RecordingIo {
    inner: SimIo,
    file: usize,
    log: Log,
    /// Makes room for commits in the middle of a checkpoint.
    sync_time: Duration,
    writing: Mutex<()>,
}

impl StorageIo for RecordingIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> Result<()> {
        let alone = self.writing.try_lock();
        if alone.is_none() {
            self.log.lock().push(Event::Overlap);
        }
        if self.file == DATA && !self.sync_time.is_zero() {
            std::thread::sleep(self.sync_time / 10);
        }
        let mut log = self.log.lock();
        log.push(Event::Write(self.file, o, b.to_vec()));
        self.inner.write_at(o, b)
    }
    fn sync(&self) -> Result<()> {
        let start = self.log.lock().len();
        std::thread::sleep(self.sync_time);
        self.log.lock().push(Event::Synced(self.file, start));
        // Only this recording decides what is durable.
        Ok(())
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn truncate(&self, len: u64) -> Result<()> {
        let mut log = self.log.lock();
        log.push(Event::Truncate(self.file, len));
        self.inner.truncate(len)
    }
}

type Files = [Vec<u8>; 2];

/// What the files can look like after a crash right after the first `cut` events.
fn crash(before: &Files, log: &[Event], cut: usize, rng: &mut StdRng) -> Files {
    let mut files = before.clone();
    let mut durable = [0; 2];
    for ev in &log[..cut] {
        if let Event::Synced(f, start) = *ev {
            durable[f] = durable[f].max(start);
        }
    }
    // Usually some of the later writes made it, but sometimes none or all.
    let chance = [0.0, 0.5, 0.9, 1.0][rng.random_range(0..4)];
    for (i, ev) in log[..cut].iter().enumerate() {
        match ev {
            Event::Write(f, offset, data) => {
                let mut n = data.len();
                if i >= durable[*f] {
                    if !rng.random_bool(chance) {
                        continue;
                    }
                    if chance < 1.0 && rng.random_bool(0.3) {
                        n = rng.random_range(0..n);
                    }
                }
                let (file, start) = (&mut files[*f], *offset as usize);
                if file.len() < start + n {
                    file.resize(start + n, 0);
                }
                file[start..start + n].copy_from_slice(&data[..n]);
            }
            Event::Truncate(f, len) if i < durable[*f] || rng.random_bool(chance) => {
                files[*f].resize(*len as usize, 0);
            }
            _ => {}
        }
    }
    files
}

/// Open `files`, recording all changes to them.
fn open(files: &Files, sync_time: Duration, retention: Option<Duration>) -> (KvistStore, Log) {
    let log = Log::default();
    let io = |file: usize| {
        let inner = SimIo::new();
        inner.write_at(0, &files[file]).unwrap();
        inner.sync().unwrap();
        Arc::new(RecordingIo {
            inner,
            file,
            log: log.clone(),
            sync_time,
            writing: Mutex::default(),
        })
    };
    let config = StoreConfig {
        cache_pages: 64,
        auto_checkpoint_wal_bytes: 16 * 1024,
        history_retention: retention,
        ..StoreConfig::default()
    };
    let store = KvistStore::open_with_io(io(DATA), io(WAL), Arc::new(SystemClock), config);
    (store.expect("recovery failed"), log)
}

fn branch(t: u32) -> &'static str {
    ["main", "dev"][t as usize % 2]
}

/// Commit `n` of writer `t` adds one key, and overwrites the number of the last commit.
fn commit(store: &KvistStore, t: u32, n: u32) {
    let mut wb = WriteBatch::new(branch(t));
    // Now and then a value that needs overflow pages.
    let size = if n.is_multiple_of(40) { 9_000 } else { 100 };
    wb.put(format!("{t}/{n:06}"), n.to_string().repeat(size / 6));
    wb.put(format!("{t}/last"), n.to_string());
    store.commit(wb).unwrap();
}

/// Every commit is there completely or not at all, without gaps, and none is lost that was
/// acknowledged. Returns the last commit of each writer.
fn verify(store: &KvistStore, writers: u32, acked: &BTreeMap<u32, u32>) -> Vec<u32> {
    let mut last = Vec::new();
    for t in 0..writers {
        let snap = store.read_branch(branch(t)).unwrap();
        let mut rows = snap.scan_prefix(format!("{t}/").as_bytes()).unwrap();
        let n = match rows.pop() {
            Some((key, val)) => {
                assert_eq!(key, format!("{t}/last").into_bytes());
                String::from_utf8(val).unwrap().parse::<u32>().unwrap()
            }
            None => 0,
        };
        let known = acked.get(&t).copied().unwrap_or(0);
        assert!(n >= known, "writer {t} lost commits {n}..{known}");
        assert_eq!(rows.len(), n as usize);
        for (i, (key, val)) in (1..).zip(rows) {
            assert_eq!(key, format!("{t}/{i:06}").into_bytes());
            assert!(val.starts_with(i.to_string().as_bytes()));
        }
        last.push(n);
    }
    last
}

#[test]
fn a_crash_at_any_moment_loses_nothing() {
    const WRITERS: u32 = 4;
    for (seed, sync_us) in [(1, 0), (2, 300), (3, 3_000)] {
        let mut rng = StdRng::seed_from_u64(seed);
        let sync_time = Duration::from_micros(sync_us);
        let empty = [Vec::new(), Vec::new()];
        let (store, log) = open(&empty, sync_time, Some(Duration::ZERO));
        store.create_branch("dev", "main").unwrap();
        let ready = log.lock().len();
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let writers: Vec<_> = (0..WRITERS)
                .map(|t| {
                    let (store, log) = (&store, &log);
                    sc.spawn(move || {
                        for n in 1..=250 {
                            commit(store, t, n);
                            log.lock().push(Event::Acked(t, n));
                        }
                    })
                })
                .collect();
            let (store, stop) = (&store, &stop);
            sc.spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    match i % 5 {
                        0 => {
                            store.vacuum().unwrap();
                        }
                        1 => store.checkpoint().unwrap(),
                        // As a backup does it. The copy has to be a complete database.
                        2 => {
                            let reader = store.read_checkpoint().unwrap();
                            let pages = 0..reader.total_pages();
                            let copy = pages.flat_map(|p| reader.read_page(p).unwrap());
                            let copy = [copy.collect(), Vec::new()];
                            drop(reader);
                            verify(
                                &open(&copy, Duration::ZERO, None).0,
                                WRITERS,
                                &Default::default(),
                            );
                        }
                        _ => {
                            let name = format!("tmp{i}");
                            store.create_branch(&name, "main").unwrap();
                            store.delete_branch(&name).unwrap();
                        }
                    }
                }
            });
            for w in writers {
                w.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert!(store.stats().checkpoint_generation > 10);
        assert_eq!(store.audit().unwrap().leaked, []);
        drop(store);

        let log = log.lock();
        assert!(!log.iter().any(|ev| matches!(ev, Event::Overlap)));
        for _ in 0..150 {
            let cut = rng.random_range(ready..=log.len());
            let mut acked = BTreeMap::new();
            for ev in &log[..cut] {
                if let Event::Acked(t, n) = *ev {
                    acked.insert(t, n);
                }
            }
            let files = crash(&empty, &log, cut, &mut rng);
            let (store, again) = open(&files, Duration::ZERO, Some(Duration::ZERO));
            let last = verify(&store, WRITERS, &acked);
            // Not one page may have two uses. A crash during a vacuum can leave some unused.
            store.audit().unwrap();

            // What was recovered counts as committed: crash again, during or right after recovery.
            let recovered = again.lock().len();
            commit(&store, 0, last[0] + 1);
            store.checkpoint().unwrap();
            store.vacuum().unwrap();
            commit(&store, 1, last[1] + 1);
            let end = again.lock().len();
            verify(&store, WRITERS, &acked);
            assert_eq!(store.audit().unwrap().leaked, []);
            drop(store);
            let cuts = [rng.random_range(0..=recovered), rng.random_range(0..=end)];
            for cut in cuts {
                let files = crash(&files, &again.lock(), cut, &mut rng);
                let (store, _) = open(&files, Duration::ZERO, None);
                verify(&store, WRITERS, &acked);
            }
        }
    }
}

/// Blocks the first write to the file after `armed` was set, until told to go on.
struct GatedIo {
    inner: SimIo,
    armed: AtomicBool,
    started: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl StorageIo for GatedIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> Result<()> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.started.send(()).unwrap();
            self.resume.lock().recv().unwrap();
        }
        self.inner.write_at(o, b)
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

/// Checkpoints used to keep everybody waiting while they wrote the whole history.
#[test]
fn reads_and_commits_go_on_during_a_checkpoint() {
    let (started, on_start) = mpsc::channel();
    let (go, resume) = mpsc::channel();
    let data = Arc::new(GatedIo {
        inner: SimIo::new(),
        armed: AtomicBool::new(false),
        started,
        resume: Mutex::new(resume),
    });
    let wal = Arc::new(SimIo::new());
    let open = || {
        let (clock, config) = (Arc::new(SystemClock), StoreConfig::default());
        KvistStore::open_with_io(data.clone(), wal.clone(), clock, config).unwrap()
    };
    let store = open();
    for n in 1..=100 {
        commit(&store, 0, n);
    }
    let generation = store.stats().checkpoint_generation;
    data.armed.store(true, Ordering::SeqCst);
    let checkpoint = std::thread::spawn({
        let store = store.clone();
        move || store.checkpoint().unwrap()
    });
    on_start.recv().unwrap();

    // The checkpoint is stuck. If one of these waits for it, the test times out.
    let (done, all_done) = mpsc::channel();
    std::thread::spawn({
        let store = store.clone();
        move || {
            assert!(store.get("main", b"0/last").unwrap().is_some());
            for n in 101..=150 {
                commit(&store, 0, n);
            }
            store.create_branch("late", "main").unwrap();
            done.send(()).unwrap();
        }
    });
    let timeout = Duration::from_secs(30);
    all_done.recv_timeout(timeout).expect("blocked");
    assert_eq!(store.stats().checkpoint_generation, generation);
    go.send(()).unwrap();
    checkpoint.join().unwrap();

    // It includes everything that came in meanwhile, so the WAL is not needed any more.
    assert_eq!(store.stats().wal_bytes, 0);
    let commits =
        |s: &KvistStore| -> Vec<_> { s.latest_commits(usize::MAX).iter().map(|c| c.id).collect() };
    let before = commits(&store);
    drop(store);
    data.inner.drop_unsynced();
    wal.drop_unsynced();
    let store = open();
    assert_eq!(commits(&store), before);
    assert_eq!(verify(&store, 1, &BTreeMap::from([(0, 150)])), [150]);
    store.read_branch("late").unwrap();
}
