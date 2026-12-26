//! A page cache that is far too small, on a disk that fails.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kvist_store::{KvistStore, SimClock, SimIo, StorageIo, StoreConfig, WriteBatch};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

/// Loses everything since the last sync when a sync fails, as Linux may do.
#[derive(Default)]
struct FaultyDisk {
    disk: SimIo,
    /// Fail the sync that this many others come before. 0 = never.
    fail_sync: AtomicU64,
    /// Fail the write that this many others come before. 0 = never.
    fail_write: AtomicU64,
    failed: AtomicBool,
}

impl FaultyDisk {
    fn due(&self, countdown: &AtomicU64) -> bool {
        let dec = |n: u64| n.checked_sub(1);
        let due = countdown.try_update(Ordering::SeqCst, Ordering::SeqCst, dec) == Ok(1);
        self.failed.fetch_or(due, Ordering::SeqCst);
        due
    }
}

impl StorageIo for FaultyDisk {
    fn read_at(&self, o: u64, b: &mut [u8]) -> kvist_store::Result<usize> {
        self.disk.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> kvist_store::Result<()> {
        if self.due(&self.fail_write) {
            self.disk.write_at(o, &b[..b.len() / 2])?;
            return Err(std::io::Error::other("injected write error").into());
        }
        self.disk.write_at(o, b)
    }
    fn sync(&self) -> kvist_store::Result<()> {
        if self.due(&self.fail_sync) {
            self.disk.drop_unsynced();
            return Err(std::io::Error::other("injected sync error").into());
        }
        self.disk.sync()
    }
    fn len(&self) -> kvist_store::Result<u64> {
        self.disk.len()
    }
    fn truncate(&self, len: u64) -> kvist_store::Result<()> {
        self.disk.truncate(len)
    }
}

struct Disks {
    data: Arc<FaultyDisk>,
    wal: Arc<FaultyDisk>,
    clock: Arc<SimClock>,
}

impl Disks {
    fn new() -> Self {
        Self {
            data: Arc::default(),
            wal: Arc::default(),
            clock: Arc::new(SimClock::new(1_000_000)),
        }
    }

    fn open(&self, cache_pages: usize) -> KvistStore {
        let config = StoreConfig {
            cache_pages,
            history_retention: Some(std::time::Duration::ZERO),
            ..StoreConfig::default()
        };
        let (data, wal) = (self.data.clone(), self.wal.clone());
        KvistStore::open_with_io(data, wal, self.clock.clone(), config).unwrap()
    }
}

/// Pages counted as written before the sync, so a failed one lost them: readers then got an error,
/// or an old page that was at the same place.
#[test]
fn a_failed_background_sync_loses_no_pages() {
    let disks = Disks::new();
    let store = disks.open(16);
    let key = |i: u32| format!("{i:05}").into_bytes();
    let fill = |store: &KvistStore, value: u8| {
        for chunk in 0..100 {
            let mut batch = WriteBatch::new("main");
            for i in 0..50 {
                batch.put(key(chunk * 50 + i), vec![value; 700]);
            }
            store.commit(batch).unwrap();
        }
    };
    fill(&store, 1);
    disks.data.fail_sync.store(3, Ordering::SeqCst);
    fill(&store, 2);
    assert!(disks.data.failed.load(Ordering::SeqCst));
    for i in 0..5_000 {
        let value = store.get("main", &key(i)).unwrap().unwrap();
        assert_eq!(value, [2; 700], "row {i}");
    }
    assert!(store.checkpoint().is_err());
    drop(store);
    let store = disks.open(16);
    let snap = store.read_branch("main").unwrap();
    let rows = snap.range(None, None).unwrap();
    assert!(rows.len() == 5_000 && rows.iter().all(|(_, v)| *v == [2; 700]));
}

#[test]
fn waiting_for_durability_writes_failed_records_again() {
    let disks = Disks::new();
    let store = disks.open(16);
    store.wait_durable().unwrap();
    disks.wal.fail_sync.store(1, Ordering::SeqCst);
    assert!(store.put("main", "k", "v").is_err());
    disks.wal.fail_sync.store(1, Ordering::SeqCst);
    assert!(store.wait_durable().is_err());
    store.wait_durable().unwrap();
    drop(store);
    disks.data.disk.drop_unsynced();
    disks.wal.disk.drop_unsynced();
    let value = disks.open(16).get("main", b"k").unwrap();
    assert_eq!(value.unwrap(), b"v");
}

/// Several writers, readers, checkpoints and vacuums, until the disk fails at a random point.
#[test]
fn acknowledged_writes_survive_disk_errors_under_cache_pressure() {
    const WRITERS: u64 = 3;
    for seed in 0..12 {
        let mut rng = StdRng::seed_from_u64(seed);
        let disks = Disks::new();
        // Per writer: the last round that it got an answer for.
        let mut acked = [0u64; WRITERS as usize];
        for _ in 0..3 {
            let store = disks.open([4, 8, 16][seed as usize % 3]);
            let (disk, limit) = match rng.random_range(0..3) {
                0 => (&disks.wal, 60),
                _ => (&disks.data, 40),
            };
            let countdown = match rng.random_bool(0.5) {
                true => &disk.fail_sync,
                false => &disk.fail_write,
            };
            countdown.store(rng.random_range(1..limit), Ordering::SeqCst);

            let done = AtomicBool::new(false);
            std::thread::scope(|s| {
                let writers: Vec<_> = (0..WRITERS)
                    .map(|w| {
                        let (store, start) = (&store, acked[w as usize]);
                        s.spawn(move || {
                            let mut last = start;
                            for round in start + 1..start + 60 {
                                let mut batch = WriteBatch::new("main");
                                for i in 0..12 {
                                    let mut value = vec![w as u8; 600];
                                    value[..8].copy_from_slice(&round.to_le_bytes());
                                    batch.put(
                                        format!("{w}/{:03}", (round * 7 + i * 13) % 200),
                                        value,
                                    );
                                }
                                batch.put(format!("{w}/round"), round.to_le_bytes());
                                match store.commit(batch) {
                                    Ok(_) => last = round,
                                    Err(_) => break,
                                }
                            }
                            last
                        })
                    })
                    .collect();
                s.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        disks.clock.advance(1);
                        let _ = store.checkpoint();
                        let _ = store.vacuum();
                        std::thread::yield_now();
                    }
                });
                s.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        // Reads never fail, whatever happens to the writes.
                        let snap = store.read_branch("main").unwrap();
                        check(&snap.range(None, None).unwrap(), WRITERS);
                    }
                });
                for (w, t) in writers.into_iter().enumerate() {
                    acked[w] = t.join().unwrap();
                }
                done.store(true, Ordering::SeqCst);
            });
            drop(store);
            disks.data.fail_sync.store(0, Ordering::SeqCst);
            disks.data.fail_write.store(0, Ordering::SeqCst);
            disks.wal.fail_sync.store(0, Ordering::SeqCst);
            disks.wal.fail_write.store(0, Ordering::SeqCst);
            disks.data.disk.simulate_crash(&mut rng);
            disks.wal.disk.simulate_crash(&mut rng);
            let store = disks.open(8);
            let snap = store.read_branch("main").unwrap();
            let rounds = check(&snap.range(None, None).unwrap(), WRITERS);
            for (w, acked) in acked.iter_mut().enumerate() {
                assert!(rounds[w] >= *acked, "seed {seed}: writer {w} lost {acked}");
                *acked = rounds[w];
            }
        }
    }
}

/// Every row must be what its writer wrote last, up to the round it has committed.
fn check(rows: &[(Vec<u8>, Vec<u8>)], writers: u64) -> Vec<u64> {
    let rows: BTreeMap<String, &Vec<u8>> = rows
        .iter()
        .map(|(k, v)| (String::from_utf8(k.clone()).unwrap(), v))
        .collect();
    let number = |v: &[u8]| u64::from_le_bytes(v[..8].try_into().unwrap());
    (0..writers)
        .map(|w| {
            let last = rows.get(&format!("{w}/round")).map_or(0, |v| number(v));
            let mut expected = BTreeMap::new();
            for round in 1..=last {
                for i in 0..12 {
                    expected.insert(format!("{w}/{:03}", (round * 7 + i * 13) % 200), round);
                }
            }
            for (key, round) in &expected {
                assert_eq!(rows.get(key).map(|v| number(v)), Some(*round), "{key}");
            }
            last
        })
        .collect()
}
