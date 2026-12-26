//! Tests for `ReadSnapshot::estimate_range`.

use std::sync::Arc;

use kvist_store::{KvistStore, ReadSnapshot, SimClock, SimIo, StoreConfig, WriteBatch};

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

fn estimate(s: &ReadSnapshot, prefix: &str) -> u64 {
    let end = kvist_store::next_prefix(prefix.as_bytes());
    s.estimate_range(Some(prefix.as_bytes()), end.as_deref())
        .unwrap()
}

fn assert_close(estimate: u64, real: u64) {
    assert!(
        estimate.abs_diff(real) * 100 <= real * 15,
        "estimated {estimate} for {real}"
    );
}

/// Catalog queries ask for the size of every table, so it must not cost a scan of every table.
#[test]
fn estimate_range_is_exact_when_small_and_reads_few_pages_when_large() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store = open(&data, &wal);
    assert_eq!(estimate(&store.read_branch("main").unwrap(), "a"), 0);

    let sizes = [("a", 1u32), ("b", 40), ("c", 700), ("e", 200_000), ("f", 3)];
    let mut wb = WriteBatch::new("main");
    for (p, n) in sizes {
        for i in 0..n {
            wb.put(format!("{p}{i:08}"), vec![b'x'; (i % 120) as usize]);
        }
    }
    // Values too large for a leaf are not read.
    for i in 0..20 {
        wb.put(format!("g{i:08}"), vec![b'y'; 200_000]);
    }
    store.commit(wb).unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let store = open(&data, &wal);
    let snap = store.read_branch("main").unwrap();
    let before = store.stats().cache_misses;
    assert_close(estimate(&snap, "e"), 200_000);
    assert_eq!(estimate(&snap, "g"), 20);
    let read = store.stats().cache_misses - before;
    assert!(read <= 150, "read {read} pages");

    for (p, n) in sizes.into_iter().filter(|(_, n)| *n < 1_000) {
        assert_eq!(estimate(&snap, p), n as u64, "{p}");
    }
    assert_eq!(estimate(&snap, "d"), 0);
    assert_close(snap.estimate_range(None, None).unwrap(), 200_764);
    let (from, to) = (b"e00000010".as_slice(), b"e00000025".as_slice());
    assert_eq!(snap.estimate_range(Some(from), Some(to)).unwrap(), 15);
    assert_eq!(snap.estimate_range(Some(to), Some(from)).unwrap(), 0);
}

#[test]
fn estimate_range_survives_deletes_and_appends() {
    let store = mem();
    let mut wb = WriteBatch::new("main");
    for i in 0..100_000u32 {
        wb.put(format!("t{i:08}"), "some row");
    }
    store.commit(wb).unwrap();
    // Leaves sparse and dense regions, and subtrees of different heights.
    let mut wb = WriteBatch::new("main");
    for i in (0..60_000u32).filter(|i| i % 10 != 0) {
        wb.delete(format!("t{i:08}"));
    }
    store.commit(wb).unwrap();
    for round in 0..20u32 {
        let mut wb = WriteBatch::new("main");
        for i in 0..500 {
            wb.put(format!("t{:08}", 100_000 + round * 500 + i), "some row");
        }
        store.commit(wb).unwrap();
    }
    let snap = store.read_branch("main").unwrap();
    let real = snap.scan_prefix(b"t").unwrap().len() as u64;
    assert_eq!(real, 56_000);
    assert_close(estimate(&snap, "t"), real);

    let mut wb = WriteBatch::new("main");
    for i in (0..110_000u32).filter(|i| *i != 77) {
        wb.delete(format!("t{i:08}"));
    }
    wb.put("t00000077", "last row");
    store.commit(wb).unwrap();
    assert_eq!(estimate(&store.read_branch("main").unwrap(), "t"), 1);
}

/// Almost all rows are in one of many subtrees. Skipping some subtrees would miss or multiply it.
#[test]
fn estimate_range_finds_the_one_dense_subtree() {
    let (data, wal) = (Arc::new(SimIo::new()), Arc::new(SimIo::new()));
    let store = open(&data, &wal);
    let n = 600_000u32;
    let mut wb = WriteBatch::new("main");
    for i in 0..n {
        wb.put(format!("t{i:08}"), "some row in a table");
    }
    store.commit(wb).unwrap();
    let keep = |i: u32| i / 5_000 == 41 || i.is_multiple_of(10_000);
    let mut wb = WriteBatch::new("main");
    for i in (0..n).filter(|i| !keep(*i)) {
        wb.delete(format!("t{i:08}"));
    }
    store.commit(wb).unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let store = open(&data, &wal);
    let snap = store.read_branch("main").unwrap();
    let before = store.stats().cache_misses;
    let guess = estimate(&snap, "t");
    let read = store.stats().cache_misses - before;
    assert_close(guess, (0..n).filter(|i| keep(*i)).count() as u64);
    assert!(read <= 600, "read {read} pages");
}

#[test]
fn sample_positions_are_distinct_and_in_order() {
    use kvist_store::btree::sample_positions;
    for (len, count) in [
        (0, 0),
        (1, 1),
        (5, 5),
        (33, 32),
        (8_192, 512),
        (1_000_003, 256),
    ] {
        let picked: Vec<_> = sample_positions(len, count).collect();
        assert_eq!(picked.len(), count);
        assert!(picked.is_sorted_by(|a, b| a < b), "{len} {count}");
        assert!(picked.iter().all(|i| *i < len));
        if len == count {
            assert_eq!(picked, (0..len).collect::<Vec<_>>());
        }
    }
    // Even and odd positions both occur, whatever the stride.
    let even = sample_positions(8_192, 512).filter(|i| i % 2 == 0).count();
    assert!((180..=332).contains(&even), "{even}");
}
