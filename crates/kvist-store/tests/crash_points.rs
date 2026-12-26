//! Power cuts at every single disk operation of a checkpoint and a vacuum, and what the WAL looks
//! like when its file is used again.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use kvist_store::wal::{KvOp, Wal, WalOp, WalReader};
use kvist_store::{
    KvistStore, OsFileIo, PAGE_SIZE, SimClock, SimIo, StorageIo, StoreConfig, WriteBatch,
};
use rand::SeedableRng;
use rand::rngs::StdRng;

type Rows = BTreeMap<Vec<u8>, Vec<u8>>;

/// The power goes out after a number of writes, syncs and truncations, counted over both files.
struct PowerCut {
    disk: Arc<SimIo>,
    left: Arc<AtomicUsize>,
}

impl PowerCut {
    fn step(&self) -> kvist_store::Result<()> {
        let dec = |n: usize| n.checked_sub(1);
        match (self.left).try_update(Ordering::SeqCst, Ordering::SeqCst, dec) {
            Ok(_) => Ok(()),
            Err(_) => Err(std::io::Error::other("power cut").into()),
        }
    }
}

impl StorageIo for PowerCut {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.disk.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        // The write that is cut off still gets to the disk, perhaps in part.
        let res = self.step();
        if res.is_ok() || !b.is_empty() && self.left.load(Ordering::SeqCst) == 0 {
            self.disk.write_at(o, b)?;
        }
        res
    }
    fn sync(&self) -> kvist_store::Result<()> {
        self.step()?;
        self.disk.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.disk.len()
    }
    fn truncate(&self, len: u64) -> kvist_store::Result<()> {
        let res = self.step();
        self.disk.truncate(len)?;
        res
    }
    fn preallocate(&self, _: u64) -> kvist_store::Result<()> {
        // In smaller steps than a real file, to get to the end of it now and then.
        let len = self.disk.len()?;
        self.disk.truncate(len.next_multiple_of(4096) + 4096)
    }
}

struct Disks {
    data: Arc<SimIo>,
    wal: Arc<SimIo>,
    clock: Arc<SimClock>,
    left: Arc<AtomicUsize>,
}

impl Disks {
    fn new() -> Self {
        Self {
            data: Arc::default(),
            wal: Arc::default(),
            clock: Arc::new(SimClock::new(1_000_000)),
            left: Arc::new(AtomicUsize::new(usize::MAX)),
        }
    }

    fn open(&self, auto_checkpoint_wal_bytes: u64) -> KvistStore {
        let io = |disk: &Arc<SimIo>| {
            Arc::new(PowerCut {
                disk: Arc::clone(disk),
                left: Arc::clone(&self.left),
            })
        };
        let config = StoreConfig {
            auto_checkpoint_wal_bytes,
            history_retention: Some(Duration::ZERO),
            ..StoreConfig::default()
        };
        KvistStore::open_with_io(io(&self.data), io(&self.wal), self.clock.clone(), config).unwrap()
    }

    /// Lose what was not synced, and turn the power on again.
    fn crash(&self, rng: &mut StdRng) {
        self.data.simulate_crash(rng);
        self.wal.simulate_crash(rng);
        self.left.store(usize::MAX, Ordering::SeqCst);
    }
}

fn rows(store: &KvistStore) -> Rows {
    let snap = store.read_branch("main").unwrap();
    snap.range(None, None).unwrap().into_iter().collect()
}

fn bulk(store: &KvistStore, rows: std::ops::Range<u32>, value: Option<&[u8]>) {
    let mut batch = WriteBatch::new("main");
    for i in rows {
        let key = format!("bulk{i:05}");
        match value {
            Some(v) => batch.put(key, v),
            None => batch.delete(key),
        };
    }
    store.commit(batch).unwrap();
}

/// A store with a lot of unused space at the end of the file.
fn with_deleted_rows(disks: &Disks) -> KvistStore {
    let store = disks.open(0);
    store.put("main", "keep", vec![7u8; 9_000]).unwrap();
    store.create_snapshot("before", "main").unwrap();
    bulk(&store, 0..600, Some(&[1; 400]));
    store.checkpoint().unwrap();
    bulk(&store, 0..600, None);
    disks.clock.advance(10);
    store.vacuum().unwrap();
    // From here on, the root is among the first pages.
    store.put("main", "small", "x").unwrap();
    disks.clock.advance(10);
    store
}

#[test]
fn a_power_cut_at_any_point_of_a_vacuum_loses_nothing() {
    let mut cuts = 0;
    for cut_after in 0.. {
        let mut done = false;
        for seed in 0..4 {
            let disks = Disks::new();
            let store = with_deleted_rows(&disks);
            let expected = rows(&store);
            let before = disks.data.len().unwrap();
            disks.left.store(cut_after, Ordering::SeqCst);
            done = store.vacuum().is_ok();
            disks.crash(&mut StdRng::seed_from_u64(cut_after as u64 * 31 + seed));
            drop(store);

            let store = disks.open(0);
            let ctx = format!("cut_after={cut_after} seed={seed}");
            assert_eq!(rows(&store), expected, "{ctx}");
            let snap = store.read_snapshot("before").unwrap();
            assert_eq!(snap.get(b"keep").unwrap().unwrap().len(), 9_000, "{ctx}");

            // Pages that are used again must not belong to anything else.
            bulk(&store, 0..200, Some(&[2; 400]));
            store.checkpoint().unwrap();
            drop(store);
            let store = disks.open(0);
            assert_eq!(rows(&store).len(), expected.len() + 200, "{ctx}");
            bulk(&store, 0..200, None);
            disks.clock.advance(10);
            store.vacuum().unwrap();
            store.put("main", "small", "x").unwrap();
            disks.clock.advance(10);
            store.vacuum().unwrap();
            assert_eq!(rows(&store), expected, "{ctx}");
            let (len, pages) = (disks.data.len().unwrap(), store.stats().next_page_id);
            assert!(len <= pages * PAGE_SIZE as u64, "{ctx}");
            assert!(len < before / 2, "{ctx}: {before} -> {len}");
        }
        cuts = cut_after;
        if done {
            break;
        }
    }
    assert!(cuts > 8, "{cuts}");
}

/// What survives must always be the first commits, at least all that were reported as durable.
#[test]
fn a_power_cut_while_the_wal_is_reused_leaves_no_gap_and_no_old_records() {
    for cut_after in 0..150 {
        let disks = Disks::new();
        let mut rng = StdRng::seed_from_u64(cut_after as u64);
        let mut survived = 0u32;
        // Lost records of one run must not show up behind those of the next.
        for run in 0..3 {
            let store = disks.open(1_500);
            let from = survived;
            disks.left.store(cut_after, Ordering::SeqCst);
            let mut durable = from;
            // Records of the same size, so that old and new ones begin at the same places.
            for i in from..from + 40 {
                let value = format!("{run}:{i:04}:{}", "v".repeat(60));
                if store.put("main", format!("{i:04}"), value).is_err() {
                    break;
                }
                durable = i + 1;
            }
            // First, or a checkpoint in the background goes on once the power is back.
            drop(store);
            disks.crash(&mut rng);

            let store = disks.open(1_500);
            let ctx = format!("cut_after={cut_after} run={run}");
            let found = rows(&store);
            survived = found.len() as u32;
            assert!(survived >= durable, "{ctx}: {survived} of {durable}");
            for (i, (key, value)) in found.iter().enumerate() {
                assert_eq!(key, format!("{i:04}").as_bytes(), "{ctx}");
                if i as u32 >= from {
                    assert!(value.starts_with(format!("{run}:").as_bytes()), "{ctx}");
                }
            }
        }
    }
}

fn put(key: u64) -> WalOp {
    WalOp::CommitBatch {
        branch: "main".into(),
        ops: vec![KvOp::Put {
            key: key.to_be_bytes().to_vec(),
            // Makes a record of 128 bytes.
            value: vec![key as u8; 62],
        }],
        timestamp_ms: 1,
        message: String::new(),
    }
}

/// Append records up to `last_lsn`.
fn append(wal: &mut Wal, io: &dyn StorageIo, last_lsn: u64) {
    let ops: Vec<_> = (wal.current_lsn() + 1..=last_lsn).map(put).collect();
    wal.append_batch(io, &ops, true).unwrap();
}

fn lsns(reader: &mut WalReader<'_>) -> Vec<u64> {
    std::iter::from_fn(|| reader.next_record().unwrap())
        .map(|r| r.lsn)
        .collect()
}

#[test]
fn old_records_are_not_read_again() {
    let io = SimIo::new();
    let mut wal = Wal::new(1, 0);
    append(&mut wal, &io, 40);
    assert_eq!(wal.write_offset(), 40 * 128);
    let mut first_sector = [0u8; 512];
    io.read_at(0, &mut first_sector).unwrap();

    wal.reset_after_checkpoint(&io).unwrap();
    assert!(Wal::is_blank(&io).unwrap());
    assert_eq!(io.len().unwrap(), 40 * 128, "the file is kept");
    assert_eq!(lsns(&mut WalReader::new(&io, 40).unwrap()), []);

    append(&mut wal, &io, 50);
    assert!(!Wal::is_blank(&io).unwrap());
    let mut reader = WalReader::new(&io, 40).unwrap();
    assert_eq!(lsns(&mut reader), (41..=50).collect::<Vec<_>>());
    let wal = reader.into_wal(true).unwrap();
    assert_eq!((wal.current_lsn(), wal.write_offset()), (50, 10 * 128));

    // The first sector of the new records got lost, but not the ones after it.
    io.write_at(0, &first_sector).unwrap();
    let mut reader = WalReader::new(&io, 40).unwrap();
    assert_eq!(lsns(&mut reader), [1, 2, 3, 4]);
    let wal = reader.into_wal(false).unwrap();
    assert_eq!((wal.current_lsn(), wal.write_offset()), (40, 0));
    assert_eq!(io.len().unwrap(), 0);
}

/// Older versions left this behind if they crashed between a checkpoint and emptying the WAL.
#[test]
fn records_after_a_checkpoint_may_skip_the_ones_it_made_durable() {
    let io = SimIo::new();
    let mut wal = Wal::new(1, 0);
    append(&mut wal, &io, 7);
    append(&mut Wal::new(11, wal.write_offset()), &io, 12);
    let read = |checkpoint| lsns(&mut WalReader::new(&io, checkpoint).unwrap());
    assert_eq!(read(10), [1, 2, 3, 4, 5, 6, 7, 11, 12]);
    assert_eq!(read(5), [1, 2, 3, 4, 5, 6, 7]);

    // The same happened again at the next checkpoint.
    append(&mut Wal::new(16, wal.write_offset() + 2 * 128), &io, 17);
    assert_eq!(read(15), [1, 2, 3, 4, 5, 6, 7, 11, 12, 16, 17]);
    let mut reader = WalReader::new(&io, 15).unwrap();
    lsns(&mut reader);
    assert_eq!(reader.into_wal(false).unwrap().current_lsn(), 17);
}

#[test]
fn a_checkpoint_gives_back_most_of_a_large_wal() {
    let io = SimIo::new();
    let mut wal = Wal::new(1, 0);
    let huge = |n| WalOp::DeleteBranch {
        name: "b".repeat(n),
    };
    wal.append_batch(&io, &[huge(10 << 20), huge(10 << 20)], true)
        .unwrap();
    wal.reset_after_checkpoint(&io).unwrap();
    assert_eq!(io.len().unwrap(), 16 << 20);
    append(&mut wal, &io, 5);
    assert_eq!(lsns(&mut WalReader::new(&io, 2).unwrap()), [3, 4, 5]);
}

/// Remembers the largest read.
struct MeasuredIo(SimIo, AtomicU64);

impl StorageIo for MeasuredIo {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.1.fetch_max(b.len() as u64, Ordering::SeqCst);
        self.0.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        self.0.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        self.0.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.0.len()
    }
    fn truncate(&self, len: u64) -> kvist_store::Result<()> {
        self.0.truncate(len)
    }
}

#[test]
fn recovery_reads_the_wal_in_chunks() {
    let io = MeasuredIo(SimIo::new(), AtomicU64::new(0));
    let mut wal = Wal::new(1, 0);
    append(&mut wal, &io, 20_000);
    let mut reader = WalReader::new(&io, 0).unwrap();
    assert_eq!(lsns(&mut reader), (1..=20_000).collect::<Vec<_>>());
    assert_eq!(io.1.load(Ordering::SeqCst), 256 * 1024);

    // A record that does not fit in a chunk, between small ones, and a torn one at the end.
    let huge = WalOp::DeleteBranch {
        name: "b".repeat(700_000),
    };
    wal.append_batch(&io, &[huge], true).unwrap();
    append(&mut wal, &io, 20_005);
    io.truncate(wal.write_offset() - 1).unwrap();
    let mut reader = WalReader::new(&io, 0).unwrap();
    assert_eq!(lsns(&mut reader), (1..=20_004).collect::<Vec<_>>());
    let wal = reader.into_wal(false).unwrap();
    assert_eq!(io.len().unwrap(), wal.write_offset());
}

#[test]
fn the_files_on_disk_are_reused_and_shrink() {
    let dir = std::env::temp_dir().join(format!("kvist-store-shrink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = StoreConfig {
        history_retention: Some(Duration::ZERO),
        ..StoreConfig::default()
    };
    let len = |name: &str| std::fs::metadata(dir.join(name)).unwrap().len();
    let store = KvistStore::open(&dir, config.clone()).unwrap();
    store.put("main", "keep", "me").unwrap();
    bulk(&store, 0..10_000, Some(&[1; 400]));
    store.checkpoint().unwrap();
    let full = len("kvist.data");
    assert!(full > 4_000_000);
    // The WAL keeps its size, but nothing in it counts any more.
    assert_eq!(len("kvist.wal"), 8 * 1024 * 1024);
    assert!(Wal::is_blank(&OsFileIo::open_read_only(dir.join("kvist.wal")).unwrap()).unwrap());

    bulk(&store, 0..10_000, None);
    store.checkpoint().unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let first = store.vacuum().unwrap();
    let after_first = len("kvist.data");
    // The next commit moves the root to the start of the file.
    store.put("main", "small", "x").unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let second = store.vacuum().unwrap();
    let small = len("kvist.data");
    println!("{full} -> {after_first} ({first:?}) -> {small} ({second:?})");
    assert!(small < full / 20, "{full} -> {small}");
    assert!(small <= store.stats().next_page_id * PAGE_SIZE as u64);
    drop(store);

    let store = KvistStore::open(&dir, config).unwrap();
    assert_eq!(rows(&store).len(), 2);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
