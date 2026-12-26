//! Random writes to the B+Tree, checked against a `BTreeMap` and against the rules of the tree.
//! For a longer run: `KVIST_FUZZ_SEEDS=500 cargo test --release -p kvist-store --test tree_fuzz`

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kvist_store::page::{HEADER_SIZE, MAX_INLINE_VAL_LEN, MAX_KEY_LEN, PAGE_SIZE};
use kvist_store::{
    KvistStore, MergeStrategy, SimClock, SimIo, StoreConfig, StoreError, WriteBatch,
};
use rand::prelude::*;
use rand::rngs::StdRng;

type Map = BTreeMap<Vec<u8>, Vec<u8>>;
type Kv = (Vec<u8>, Vec<u8>);

const CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

fn seeds(default: u64) -> std::ops::Range<u64> {
    let var = |name, default| std::env::var(name).map_or(default, |n| n.parse().unwrap());
    let first = var("KVIST_FUZZ_SEED", 0);
    first..first + var("KVIST_FUZZ_SEEDS", default)
}

struct Disks {
    data: Arc<SimIo>,
    wal: Arc<SimIo>,
    clock: Arc<SimClock>,
}

impl Disks {
    fn new() -> Self {
        Self {
            data: Arc::default(),
            wal: Arc::default(),
            clock: Arc::new(SimClock::new(1_000)),
        }
    }

    fn open(&self) -> KvistStore {
        let config = StoreConfig {
            // Small enough to read pages back from the disk.
            cache_pages: 512,
            sync_wal_on_commit: false,
            auto_checkpoint_wal_bytes: 512 * 1024,
            history_retention: Some(Duration::ZERO),
        };
        KvistStore::open_with_io(
            self.data.clone(),
            self.wal.clone(),
            self.clock.clone(),
            config,
        )
        .unwrap()
    }
}

/// No page may be lost, used twice, or both used and free.
fn audit(store: &KvistStore, ctx: &str) {
    let audit = store.audit().unwrap_or_else(|e| panic!("{ctx}: {e}"));
    assert_eq!(audit.leaked, [], "{ctx}: {audit:?}");
}

fn dump(store: &KvistStore, branch: &str) -> Vec<Kv> {
    let snap = store.read_branch(branch).unwrap();
    snap.range(None, None).unwrap()
}

fn same(found: &[Kv], expected: &Map, ctx: &str) {
    let same = found.len() == expected.len()
        && (found.iter().zip(expected)).all(|((k, v), (ek, ev))| k == ek && v == ev);
    assert!(same, "{ctx}: {} rows, not {}", found.len(), expected.len());
}

#[derive(Clone, Copy, Debug)]
enum Keys {
    Ascending,
    Descending,
    Sawtooth,
    /// Few distinct keys, so most writes replace something.
    Dense,
    /// Long keys that only differ at the end: internal pages hold just three.
    Long,
    /// Any length from none to the maximum.
    AnyLength,
}

fn key(rng: &mut StdRng, keys: Keys, i: u32) -> Vec<u8> {
    match keys {
        Keys::Ascending => i.to_be_bytes().to_vec(),
        Keys::Descending => (u32::MAX - i).to_be_bytes().to_vec(),
        Keys::Sawtooth => [(i % 40).to_be_bytes(), (i / 40).to_be_bytes()].concat(),
        Keys::Dense => format!("k{:03}", rng.random_range(0..400)).into_bytes(),
        Keys::Long => {
            let mut k = vec![b'x'; MAX_KEY_LEN - 4];
            k.extend(rng.random_range(0..600u32).to_be_bytes());
            k
        }
        Keys::AnyLength => {
            let len = match rng.random_range(0..10) {
                0 => 0,
                1 => MAX_KEY_LEN,
                2 => rng.random_range(0..=MAX_KEY_LEN),
                _ => rng.random_range(1..12),
            };
            // Few different bytes, so that keys are often prefixes of others.
            (0..len)
                .map(|_| *[0u8, 1, 0xFF].choose(rng).unwrap())
                .collect()
        }
    }
}

fn value(rng: &mut StdRng) -> Vec<u8> {
    let len = match rng.random_range(0..40) {
        0..20 => rng.random_range(0..40),
        20..30 => rng.random_range(40..400),
        30..36 => rng.random_range(400..=MAX_INLINE_VAL_LEN),
        36..39 => rng.random_range(MAX_INLINE_VAL_LEN + 1..3 * CAPACITY),
        _ => *[CAPACITY, CAPACITY + 1, 2 * CAPACITY].choose(rng).unwrap(),
    };
    let mut v = vec![0; len];
    rng.fill(&mut v[..]);
    v
}

fn check_reads(store: &KvistStore, expected: &Map, rng: &mut StdRng, probe: &[u8], ctx: &str) {
    let snap = store.read_branch("main").unwrap();
    let want = expected.get(probe);
    assert_eq!(snap.get(probe).unwrap().as_ref(), want, "{ctx}");
    assert_eq!(store.get("main", probe).unwrap().as_ref(), want, "{ctx}");
    let with = store.get_with("main", probe, |v| v.to_vec()).unwrap();
    assert_eq!(with.as_ref(), want, "{ctx}");

    // Bounds that exist, that do not, that are open, and that are the wrong way round.
    let mut bound = || match rng.random_range(0..4) {
        0 => None,
        1 => Some(probe.to_vec()),
        2 => expected.keys().choose(rng).cloned(),
        _ => Some((0..rng.random_range(0..4)).map(|_| rng.random()).collect()),
    };
    let (from, to) = (bound(), bound());
    let want: Vec<Kv> = expected
        .iter()
        .filter(|(k, _)| from.as_ref().is_none_or(|f| *k >= f))
        .filter(|(k, _)| to.as_ref().is_none_or(|t| *k < t))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert!(
        snap.range(from.as_deref(), to.as_deref()).unwrap() == want,
        "{ctx}: range {from:?}..{to:?}"
    );
    let estimate = snap.estimate_range(from.as_deref(), to.as_deref()).unwrap();
    // No level can have more than 256 pages for this few rows, so all of them are read.
    if want.len() <= 250 {
        assert_eq!(estimate, want.len() as u64, "{ctx}: {from:?}..{to:?}");
    } else {
        assert!(estimate > 0, "{ctx}: {from:?}..{to:?}");
    }
    let limit = rng.random_range(0..20);
    let limited = snap.range_limit(from.as_deref(), to.as_deref(), Some(limit));
    assert!(
        limited.unwrap() == want[..limit.min(want.len())],
        "{ctx}: limit {limit}"
    );
    let limit = limit * rng.random_range(1..100);
    let backward = snap.range_rev_limit(from.as_deref(), to.as_deref(), limit);
    let last = want.iter().rev().take(limit);
    assert!(
        backward.unwrap().iter().eq(last),
        "{ctx}: last {limit} of {from:?}..{to:?}"
    );
    let mut cursor = snap.cursor(from.as_deref(), to.clone()).unwrap();
    let mut streamed = Vec::new();
    loop {
        let batch = cursor.next_batch(rng.random_range(1..50)).unwrap();
        if batch.is_empty() {
            break;
        }
        streamed.extend(batch);
    }
    assert!(streamed == want, "{ctx}: cursor {from:?}..{to:?}");

    let prefix = &probe[..rng.random_range(0..=probe.len().min(3))];
    let want: Vec<Kv> = expected
        .iter()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut found = Vec::new();
    let res = snap.for_each_prefix::<()>(prefix, |k, v| {
        found.push((k.to_vec(), v.to_vec()));
        Ok(true)
    });
    assert!(res.is_ok() && found == want, "{ctx}: prefix {prefix:?}");
    let parts = snap.parallel_for_each_prefix(prefix, Vec::new, |rows: &mut Vec<Kv>, k, v| {
        rows.push((k.to_vec(), v.to_vec()));
        Ok::<_, ()>(true)
    });
    assert!(
        parts.is_ok_and(|p| p.concat() == want),
        "{ctx}: parallel {prefix:?}"
    );
}

#[test]
fn random_writes_match_a_btreemap() {
    let all = [
        Keys::Ascending,
        Keys::Descending,
        Keys::Sawtooth,
        Keys::Dense,
        Keys::Long,
        Keys::AnyLength,
    ];
    for seed in seeds(12) {
        let keys = all[seed as usize % all.len()];
        let mut rng = StdRng::seed_from_u64(seed);
        let disks = Disks::new();
        let mut store = disks.open();
        let mut expected = Map::new();
        let mut next = 0u32;
        for step in 0..70 {
            let ctx = format!("seed={seed} step={step} {keys:?}");
            let mut wb = WriteBatch::new("main");
            // Grow, shrink, and sometimes remove everything.
            let deletes = [0.1, 0.5, 0.9, 1.0][step / 6 % 4];
            // 128 writes or more are loaded in bulk.
            let writes = *[1, 5, 60, 128, 300].choose(&mut rng).unwrap();
            for _ in 0..writes {
                next += 1;
                if rng.random_bool(deletes) {
                    let k = match expected.keys().choose(&mut rng) {
                        Some(k) if rng.random_bool(0.9) => k.clone(),
                        _ => key(&mut rng, keys, next),
                    };
                    expected.remove(&k);
                    wb.delete(k);
                } else {
                    let (k, v) = (key(&mut rng, keys, next), value(&mut rng));
                    expected.insert(k.clone(), v.clone());
                    wb.put(k, v);
                }
            }
            if step % 24 == 23 {
                for k in std::mem::take(&mut expected).into_keys() {
                    wb.delete(k);
                }
            }
            store.commit(wb).unwrap();
            disks.clock.advance(1);
            match rng.random_range(0..12) {
                0 => {
                    drop(store);
                    store = disks.open();
                }
                1 | 2 => {
                    store.vacuum().unwrap();
                }
                _ => {}
            }
            same(&dump(&store, "main"), &expected, &ctx);
            audit(&store, &ctx);
            let probe = match expected.keys().choose(&mut rng) {
                Some(k) if rng.random_bool(0.7) => k.clone(),
                _ => key(&mut rng, keys, next),
            };
            check_reads(&store, &expected, &mut rng, &probe, &ctx);
        }
    }
}

/// Each load used to add a level to the tree when most of the one before was deleted, until
/// walking the tree overflowed the stack.
#[test]
fn deleting_most_of_what_was_appended_does_not_grow_the_tree() {
    let disks = Disks::new();
    let store = disks.open();
    let mut expected = Map::new();
    let key = |round: u32, i: u32| [round.to_be_bytes(), i.to_be_bytes()].concat();
    for round in 0..100 {
        let mut load = WriteBatch::new("main");
        for i in 0..160 {
            load.put(key(round, i), vec![7; if i < 159 { 40 } else { 800 }]);
        }
        store.commit(load).unwrap();
        let mut most = WriteBatch::new("main");
        for i in 0..159 {
            most.delete(key(round, i));
        }
        store.commit(most).unwrap();
        expected.insert(key(round, 159), vec![7; 800]);
        // Also checks that all leaves are at the same depth.
        audit(&store, &format!("round {round}"));
    }
    same(&dump(&store, "main"), &expected, "at the end");
    disks.clock.advance(1);
    store.vacuum().unwrap();
    let audit = store.audit().unwrap();
    assert!(audit.live < 50, "100 rows need {audit:?}");
}

/// Go from every interesting size to every other one, while a branch and a snapshot keep the old
/// value, also within one commit.
#[test]
fn values_can_change_to_any_size() {
    let sizes = [
        0,
        1,
        8,
        MAX_INLINE_VAL_LEN - 1,
        MAX_INLINE_VAL_LEN,
        MAX_INLINE_VAL_LEN + 1,
        PAGE_SIZE / 4,
        PAGE_SIZE / 2,
        CAPACITY - 1,
        CAPACITY,
        CAPACITY + 1,
        PAGE_SIZE,
        PAGE_SIZE + 1,
        2 * CAPACITY,
        2 * CAPACITY + 1,
        64 * 1024,
        256 * 1024,
    ];
    let value =
        |len: usize, tag: usize| -> Vec<u8> { (0..len).map(|i| (i / 7 + tag) as u8).collect() };
    let disks = Disks::new();
    let mut store = disks.open();
    for (i, &from) in sizes.iter().enumerate() {
        for (j, &to) in sizes.iter().enumerate() {
            let ctx = format!("{from} -> {to}");
            store.put("main", "k", value(from, i)).unwrap();
            store.create_branch("old", "main").unwrap();
            store.create_snapshot("old", "main").unwrap();
            let mut wb = WriteBatch::new("main");
            // The first two never get to be seen.
            wb.put("k", value(to, 99)).put("gone", value(to, 98));
            wb.put("k", value(to, j)).delete("gone");
            store.commit(wb).unwrap();
            audit(&store, &ctx);
            if (i + j) % 5 == 0 {
                store.gc_pages(true).unwrap();
            }
            if (i + j) % 16 == 0 {
                drop(store);
                store = disks.open();
            }
            let snapshot = store.read_snapshot("old").unwrap();
            assert!(snapshot.get(b"k").unwrap() == Some(value(from, i)), "{ctx}");
            assert!(
                store.get("old", b"k").unwrap() == Some(value(from, i)),
                "{ctx}"
            );
            assert!(
                store.get("main", b"k").unwrap() == Some(value(to, j)),
                "{ctx}"
            );
            assert_eq!(dump(&store, "main").len(), 1, "{ctx}");
            drop(snapshot);
            store.delete_branch("old").unwrap();
            store.delete_snapshot("old").unwrap();
        }
        disks.clock.advance(1);
        store.delete("main", "k").unwrap();
        store.vacuum().unwrap();
        audit(&store, "deleted");
    }
}

/// A batch that fails used to keep the pages it had taken.
#[test]
fn a_batch_that_fails_takes_no_pages() {
    let store = Disks::new().open();
    store.put("main", "a", vec![1; 5_000]).unwrap();
    let before = store.audit().unwrap();
    for bulk in [false, true] {
        for _ in 0..20 {
            let mut wb = WriteBatch::new("main");
            for i in 0..if bulk { 200u32 } else { 20 } {
                wb.put(i.to_be_bytes(), vec![2; 20_000]);
            }
            wb.put([0xFF; MAX_KEY_LEN + 1], "too long");
            let res = store.commit(wb);
            assert!(matches!(res, Err(StoreError::KeyTooLarge { .. })));
        }
        let after = store.audit().unwrap();
        assert_eq!((after.live, &after.leaked), (before.live, &vec![]));
        assert!(after.free < 1_100, "20 times the same pages: {after:?}");
    }
    assert_eq!(dump(&store, "main").len(), 1);
}

/// A checkpoint used to take pages for the free list itself off that list, and then not need them
/// all: the rest were missing in the list on disk.
#[test]
fn the_free_list_on_disk_is_complete() {
    let disks = Disks::new();
    let mut store = disks.open();
    // Free pages in the middle of the file. The list just needs a second page.
    store.create_branch("tmp", "main").unwrap();
    store.put("tmp", "big", vec![1; 510 * CAPACITY]).unwrap();
    store.put("main", "last", "row").unwrap();
    store.delete_branch("tmp").unwrap();
    store.gc_pages(true).unwrap();
    let before = store.stats().free_pages;
    assert!(before > CAPACITY / 8, "{before}");
    while store.stats().free_pages > before - 40 {
        store.checkpoint().unwrap();
        drop(store);
        store = disks.open();
        audit(&store, &format!("{:?}", store.stats()));
    }
}

/// The metadata of old checkpoints does not pile up from one vacuum to the next.
#[test]
fn vacuums_leave_little_metadata_behind() {
    let disks = Disks::new();
    let store = disks.open();
    for round in 0..20u32 {
        let mut wb = WriteBatch::new("main");
        for i in 0..200u32 {
            wb.put((i * 7 % 200).to_be_bytes(), vec![round as u8; 700]);
        }
        store.commit(wb).unwrap();
        store.checkpoint().unwrap();
        disks.clock.advance(1);
        store.vacuum().unwrap();
        // Of the checkpoint right before the last one.
        let audit = store.audit().unwrap();
        assert!(audit.old_metadata <= 1, "{audit:?}");
    }
}

/// Branches and snapshots come and go in any order, and each keeps its own contents.
#[test]
fn branches_never_see_the_pages_of_others() {
    for seed in seeds(4) {
        let mut rng = StdRng::seed_from_u64(seed);
        let disks = Disks::new();
        let mut store = disks.open();
        let mut branches = BTreeMap::from([("main".to_string(), Map::new())]);
        let mut snapshots: BTreeMap<String, Map> = BTreeMap::new();
        for step in 0..160 {
            let ctx = format!("seed={seed} step={step}");
            let on = branches.keys().choose(&mut rng).unwrap().clone();
            match rng.random_range(0..20) {
                0..9 => {
                    let mut wb = WriteBatch::new(&on);
                    let rows = branches.get_mut(&on).unwrap();
                    for _ in 0..*[1, 10, 150].choose(&mut rng).unwrap() {
                        let k = key(&mut rng, Keys::Dense, 0);
                        if rng.random_bool(0.6) {
                            let v = value(&mut rng);
                            rows.insert(k.clone(), v.clone());
                            wb.put(k, v);
                        } else {
                            rows.remove(&k);
                            wb.delete(k);
                        }
                    }
                    store.commit(wb).unwrap();
                }
                9..11 if branches.len() < 7 => {
                    let name = format!("b{step}");
                    store.create_branch(&name, &on).unwrap();
                    branches.insert(name, branches[&on].clone());
                }
                11 if on != "main" => {
                    store.delete_branch(&on).unwrap();
                    branches.remove(&on);
                }
                12 if snapshots.len() < 5 => {
                    let name = format!("s{step}");
                    store.create_snapshot(&name, &on).unwrap();
                    snapshots.insert(name, branches[&on].clone());
                }
                13 => {
                    if let Some(name) = snapshots.keys().choose(&mut rng).cloned() {
                        if rng.random_bool(0.5) {
                            store.delete_snapshot(&name).unwrap();
                            snapshots.remove(&name);
                        } else {
                            store.restore_snapshot(&name, &on).unwrap();
                            branches.insert(on, snapshots[&name].clone());
                        }
                    }
                }
                14 => {
                    let from = branches.keys().choose(&mut rng).unwrap().clone();
                    if from != on {
                        store
                            .merge_branch(&from, &on, MergeStrategy::SourceWins)
                            .unwrap();
                        // `src/dst.rs` checks what a merge does.
                        let merged = dump(&store, &on).into_iter().collect();
                        branches.insert(on, merged);
                    }
                }
                15 | 16 => {
                    store.vacuum().unwrap();
                    audit(&store, &ctx);
                }
                17 => {
                    store.gc_pages(true).unwrap();
                    audit(&store, &ctx);
                }
                18 => {
                    drop(store);
                    store = disks.open();
                }
                _ => store.checkpoint().unwrap(),
            }
            disks.clock.advance(1);
            if step % 4 == 0 {
                audit(&store, &ctx);
                for (name, rows) in &branches {
                    same(&dump(&store, name), rows, &format!("{ctx} branch {name}"));
                }
                for (name, rows) in &snapshots {
                    let found = store.read_snapshot(name).unwrap().range(None, None);
                    same(&found.unwrap(), rows, &format!("{ctx} snapshot {name}"));
                }
            }
        }
    }
}

/// Starting threads takes longer than reading a few rows, however many pages they fill.
#[test]
fn scans_of_few_rows_use_one_thread() {
    let store = Disks::new().open();
    let mut wb = WriteBatch::new("main");
    for i in 0..5_000u32 {
        let (table, value) = if i < 60 { (b'a', 850) } else { (b'b', 40) };
        wb.put([&[table][..], &i.to_be_bytes()].concat(), vec![1; value]);
    }
    store.commit(wb).unwrap();
    let snap = store.read_branch("main").unwrap();
    let workers = |prefix| {
        let count = |rows: &mut u32, _: &[u8], _: &[u8]| {
            *rows += 1;
            Ok::<_, ()>(true)
        };
        let rows = snap.parallel_for_each_prefix(prefix, || 0, count).unwrap();
        (rows.len(), rows.iter().sum())
    };
    assert_eq!(workers(b"a"), (1, 60));
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let (threads, rows) = workers(b"b");
    assert_eq!((threads > 1, rows), (cores > 1, 4_940));
}

/// Workers used to go on with their next subtree after they were told to stop.
#[test]
fn parallel_scans_stop_when_told_to() {
    let store = Disks::new().open();
    let mut wb = WriteBatch::new("main");
    for i in 0..20_000u32 {
        wb.put(i.to_be_bytes(), [1; 40]);
    }
    store.commit(wb).unwrap();
    let snap = store.read_branch("main").unwrap();
    let seen = snap.parallel_for_each_prefix(
        b"",
        || 0,
        |seen, _, _| {
            *seen += 1;
            Ok::<_, ()>(false)
        },
    );
    assert!(seen.is_ok_and(|workers| workers.iter().all(|&n| n == 1)));
}
