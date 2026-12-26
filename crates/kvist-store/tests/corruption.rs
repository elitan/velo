//! Damaged and forged data files. Whatever is in the file, the store must neither panic, nor hang,
//! nor return wrong rows: it returns an error, or still has everything.
//! For a longer run: `KVIST_FUZZ_SEEDS=20000 cargo test --release -p kvist-store --test corruption`

use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use kvist_store::page::{HEADER_SIZE, PAGE_SIZE, Page, PageKind};
use kvist_store::superblock::{SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE, Superblock};
use kvist_store::{
    FIRST_DATA_PAGE, KvistStore, MergeStrategy, PageId, Result, SimClock, SimIo, StorageIo,
    StoreConfig, StoreError, WriteBatch,
};
use rand::prelude::*;
use rand::rngs::StdRng;

type Kv = (Vec<u8>, Vec<u8>);
type RawPage = [u8; PAGE_SIZE];

fn seeds(default: u64) -> std::ops::Range<u64> {
    let var = |name, default| std::env::var(name).map_or(default, |n| n.parse().unwrap());
    let first = var("KVIST_FUZZ_SEED", 0);
    first..first + var("KVIST_FUZZ_SEEDS", default)
}

/// The contents of a data file and of a WAL file.
#[derive(Clone)]
struct Image {
    data: Vec<u8>,
    wal: Vec<u8>,
}

fn read_all(io: &SimIo) -> Vec<u8> {
    let mut buf = vec![0; io.len().unwrap() as usize];
    io.read_at(0, &mut buf).unwrap();
    buf
}

fn disk(bytes: &[u8]) -> Arc<SimIo> {
    let io = SimIo::new();
    io.write_at(0, bytes).unwrap();
    io.sync().unwrap();
    Arc::new(io)
}

fn open(data: &Arc<SimIo>, wal: &Arc<SimIo>) -> Result<KvistStore> {
    let config = StoreConfig {
        cache_pages: 512,
        history_retention: Some(Duration::ZERO),
        ..StoreConfig::default()
    };
    let clock = Arc::new(SimClock::new(1_000));
    KvistStore::open_with_io(data.clone(), wal.clone(), clock, config)
}

impl Image {
    fn of(data: &SimIo, wal: &SimIo) -> Self {
        Self {
            data: read_all(data),
            wal: read_all(wal),
        }
    }

    /// Two branches with trees of three levels, and values that need overflow pages.
    fn sample() -> Self {
        let (data, wal) = (Arc::default(), Arc::default());
        let store = open(&data, &wal).unwrap();
        for part in 0..3u32 {
            let mut wb = WriteBatch::new("main");
            for i in (part..900).step_by(3) {
                // Long keys make for more internal pages.
                let key = [i.to_be_bytes().as_slice(), &[b'k'; 90]].concat();
                let len = if i % 50 == 0 { 9_000 } else { 60 };
                wb.put(key, vec![i as u8; len]);
            }
            store.commit(wb).unwrap();
        }
        store.create_branch("dev", "main").unwrap();
        for i in 0..40u32 {
            store
                .put("dev", [b"dev", &i.to_be_bytes()[..]].concat(), [1; 30])
                .unwrap();
        }
        store.create_snapshot("snap", "dev").unwrap();
        store.checkpoint().unwrap();
        drop(store);
        Self::of(&data, &wal)
    }

    fn open(&self) -> Result<KvistStore> {
        open(&disk(&self.data), &disk(&self.wal))
    }

    fn pages(&self) -> PageId {
        (self.data.len() / PAGE_SIZE) as PageId
    }

    fn page(&mut self, pid: PageId) -> &mut RawPage {
        let at = pid as usize * PAGE_SIZE;
        (&mut self.data[at..at + PAGE_SIZE]).try_into().unwrap()
    }

    /// Change a page and give it a valid checksum again.
    fn forge(&mut self, pid: PageId, change: impl FnOnce(&mut Page)) {
        let raw = self.page(pid);
        let mut page = Page {
            data: Box::new(*raw),
        };
        change(&mut page);
        let mut sealed = Vec::new();
        page.write_sealed(&mut sealed);
        raw.copy_from_slice(&sealed);
    }

    fn forge_superblocks(&mut self, change: impl Fn(&mut Superblock)) {
        for pid in [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE] {
            let mut sb = Superblock::decode(self.page(pid)).unwrap();
            change(&mut sb);
            *self.page(pid) = sb.encode();
        }
    }

    fn find(&mut self, kind: PageKind) -> Vec<PageId> {
        (FIRST_DATA_PAGE..self.pages())
            .filter(|&pid| {
                let raw = *self.page(pid);
                Page::from_bytes(pid, raw).is_ok_and(|p| p.kind() == kind)
            })
            .collect()
    }

    fn root(&self, branch: &str) -> PageId {
        let store = self.open().unwrap();
        store.read_branch(branch).unwrap().root_page()
    }
}

fn rows(store: &KvistStore, branch: &str) -> Result<Vec<Kv>> {
    store.read_branch(branch)?.range(None, None)
}

/// Use everything that reads or changes trees. Returns the rows of both branches.
fn use_store(image: &Image, probe: &[u8]) -> Result<[Vec<Kv>; 2]> {
    let (data, wal) = (disk(&image.data), disk(&image.wal));
    let store = open(&data, &wal)?;
    let found = [rows(&store, "main")?, rows(&store, "dev")?];

    // None of these may give up because one of the others failed.
    let snap = store.read_snapshot("snap");
    let _ = store.get("main", probe);
    let _ = store.get_with("dev", probe, |v| v.len());
    if let Ok(snap) = &snap {
        let mut cursor = snap.cursor(None, None);
        while let Ok(c) = &mut cursor
            && c.next_batch(100).is_ok_and(|b| !b.is_empty())
        {}
        let _ = snap.for_each_prefix::<()>(b"", |_, _| Ok(true));
        let _ = snap.range_rev_limit(None, None, usize::MAX);
        let _ = snap.estimate_range(None, None);
        let _ = snap.estimate_range(Some(probe), None);
        let _ = snap.parallel_for_each_prefix(
            b"",
            || 0,
            |n, _, v| {
                *n += v.len();
                Ok::<_, ()>(true)
            },
        );
    }
    drop(snap);
    let _ = store.audit();
    let _ = store.diff_branches("main", "dev");
    let _ = store.put("dev", probe, vec![5; 5_000]);
    let _ = store.delete("dev", probe);
    let _ = store.merge_branch("dev", "main", MergeStrategy::SourceWins);
    let mut bulk = WriteBatch::new("main");
    let mut clear = WriteBatch::new("dev");
    for i in 0..200u32 {
        bulk.put([&[0xFF; 9], &i.to_be_bytes()[..]].concat(), [6; 50]);
        clear.delete(&found[1][i as usize * 4 % found[1].len()].0[..]);
    }
    let _ = store.commit(bulk);
    let _ = store.commit(clear);
    let _ = store.create_branch_at_time("old", "main", 1_000);
    let _ = store.commit_history("main", 1_000);
    let _ = store.checkpoint();
    let _ = store.vacuum();
    let _ = rows(&store, "main");
    drop(store);
    let _ = open(&data, &wal).and_then(|s| rows(&s, "main"));
    Ok(found)
}

/// Fail instead of hanging. A panic in `f` fails the test as well.
fn finishes<T: Send + 'static>(ctx: String, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(f()));
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(res) => res,
        Err(RecvTimeoutError::Timeout) => panic!("{ctx}: hangs"),
        Err(RecvTimeoutError::Disconnected) => panic!("{ctx}: panicked"),
    }
}

fn is_corrupt<T>(res: Result<T>) -> bool {
    matches!(
        res,
        Err(StoreError::CorruptPage { .. }
            | StoreError::CorruptSuperblock(_)
            | StoreError::Serialization(_))
    )
}

/// Damage that the checksums are there for.
#[test]
fn a_damaged_file_gives_errors_and_never_wrong_rows() {
    let sample = Image::sample();
    let intact = use_store(&sample, b"").unwrap();
    let mut errors = 0;
    for seed in seeds(100) {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut image = sample.clone();
        // Page 0 is not used.
        let pid = rng.random_range(1..image.pages());
        let what = rng.random_range(0..5);
        match what {
            0 => {
                let at = rng.random_range(0..PAGE_SIZE);
                image.page(pid)[at] ^= 1 << rng.random_range(0..8);
            }
            1 => *image.page(pid) = [0; PAGE_SIZE],
            2 => rng.fill(&mut image.page(pid)[..]),
            // Only the first sectors got written.
            3 => image.page(pid)[512 * rng.random_range(1..8)..].fill(0),
            _ => {
                let len = rng.random_range(PAGE_SIZE..image.data.len());
                image.data.truncate(len);
            }
        }
        let probe = sample_key(&mut rng);
        let ctx = format!("seed={seed} page={pid} what={what}");
        let intact = intact.clone();
        errors += finishes(ctx.clone(), move || match use_store(&image, &probe) {
            Ok(found) => {
                assert!(found == intact, "{ctx}: wrong rows");
                0
            }
            Err(e) => {
                let what = e.to_string();
                assert!(is_corrupt::<()>(Err(e)), "{ctx}: {what}");
                1
            }
        });
    }
    assert!(errors > 0);
}

fn sample_key(rng: &mut StdRng) -> Vec<u8> {
    let i: u32 = rng.random_range(0..900);
    [i.to_be_bytes().as_slice(), &[b'k'; 90]].concat()
}

/// Checksums do not protect against pages that were written wrong, or by someone else.
#[test]
fn forged_pages_never_panic_or_hang() {
    let sample = Image::sample();
    for seed in seeds(200) {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut image = sample.clone();
        let end = image.pages();
        let ids = [0, 1, FIRST_DATA_PAGE, end - 1, end, 1 << 51, u64::MAX];
        for _ in 0..rng.random_range(1..4) {
            let pid = rng.random_range(FIRST_DATA_PAGE..end);
            let other: PageId = match rng.random_range(0..3) {
                0 => pid,
                1 => *ids.choose(&mut rng).unwrap(),
                _ => rng.random_range(FIRST_DATA_PAGE..end),
            };
            let n16 = match rng.random_range(0..3) {
                0 => *[0, 1, 63, 64, 4095, 4096, u16::MAX]
                    .choose(&mut rng)
                    .unwrap(),
                1 => rng.random_range(0..PAGE_SIZE as u16),
                _ => rng.random(),
            };
            image.forge(pid, |p| {
                // Another change may have hit the same page before.
                let is_tree = p.check_layout().is_ok()
                    && matches!(p.kind(), PageKind::Leaf | PageKind::Internal);
                let n = if is_tree { p.entry_count().max(1) } else { 1 };
                let slot = HEADER_SIZE + 2 * rng.random_range(0..n);
                match rng.random_range(0..12) {
                    0 => p.data[4] = rng.random_range(1..=4),
                    1 => p.set_entry_count(n16),
                    2 => p.set_free_start(n16),
                    3 => p.set_free_end(n16),
                    4 => p.set_extra(other),
                    5 => p.set_payload_len(n16 as usize),
                    6 if is_tree => p.data[slot..slot + 2].copy_from_slice(&n16.to_le_bytes()),
                    // Somewhere in a cell: lengths, flags, page ids and keys.
                    7..10 if is_tree => {
                        let cell = p.slot_offset((slot - HEADER_SIZE) / 2);
                        let at = (cell + rng.random_range(0..12)).min(PAGE_SIZE - 1);
                        p.data[at] = rng.random();
                    }
                    10 if is_tree && p.kind() == PageKind::Internal => {
                        let child = rng.random_range(0..=p.entry_count());
                        p.internal_set_child_at(child, other);
                    }
                    _ => {
                        let at = rng.random_range(0..PAGE_SIZE);
                        p.data[at] = rng.random();
                    }
                }
            });
        }
        let probe = sample_key(&mut rng);
        finishes(format!("seed={seed}"), move || {
            let _ = use_store(&image, &probe);
        });
    }
}

#[test]
fn forged_superblocks_never_panic_or_hang() {
    let sample = Image::sample();
    let end = sample.pages();
    let values = [
        0,
        1,
        2,
        FIRST_DATA_PAGE,
        end - 1,
        end,
        1 << 51,
        1 << 63,
        u64::MAX,
    ];
    for field in 0..7 {
        for value in values {
            let mut image = sample.clone();
            image.forge_superblocks(|sb| match field {
                0 => sb.generation = value,
                1 => sb.next_page_id = value,
                2 => sb.commit_seq = value,
                3 => sb.dag_meta_page = value,
                4 => sb.dag_meta_len = value,
                5 => sb.wal_checkpoint_lsn = value,
                _ => sb.version = value as u32,
            });
            finishes(format!("field {field} = {value}"), move || {
                let _ = use_store(&image, b"dev");
            });
        }
    }
}

/// Pages that lead back to themselves or to others that were already read.
#[test]
fn cycles_are_errors() {
    let mut sample = Image::sample();
    let root = sample.root("main");
    let overflow = sample.find(PageKind::Overflow);
    let ways: Vec<(&str, Image)> = {
        let with = |name, pid, change: &dyn Fn(&mut Page)| {
            let mut image = sample.clone();
            image.forge(pid, |p| change(p));
            (name, image)
        };
        vec![
            with("first child", root, &|p| p.internal_set_child_at(0, root)),
            with("last child", root, &|p| p.set_extra(root)),
            with("same child twice", root, &|p| {
                p.set_extra(p.internal_child_at(0));
            }),
            with("no separators", root, &|p| {
                *p = Page::rebuild_internal(1, &[], root);
            }),
        ]
    };
    for (name, image) in ways {
        finishes(name.into(), move || {
            let (data, wal) = (disk(&image.data), disk(&image.wal));
            let store = open(&data, &wal).unwrap();
            assert!(is_corrupt(rows(&store, "main")), "{name}: range");
            assert!(is_corrupt(store.audit()), "{name}: audit");
            let snap = store.read_branch("main").unwrap();
            let mut cursor = snap.cursor(None, None);
            let streamed = loop {
                match cursor.as_mut().map(|c| c.next_batch(1_000)) {
                    Ok(Ok(rows)) if rows.is_empty() => break false,
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) | Err(_) => break true,
                }
            };
            assert!(streamed, "{name}: cursor");
            let res = snap.for_each_prefix::<()>(b"", |_, _| Ok(true));
            assert!(res.is_err(), "{name}: prefix");
            assert!(
                is_corrupt(snap.estimate_range(None, None)),
                "{name}: estimate"
            );
        });
    }

    // Every overflow page leads to itself, or to nothing.
    for next in [None, Some(0)] {
        let mut image = sample.clone();
        for &pid in &overflow {
            image.forge(pid, |p| {
                // Leaves alone the ends of the chains.
                if p.extra() != 0 {
                    p.set_extra(next.unwrap_or(pid));
                }
            });
        }
        finishes(format!("overflow {next:?}"), move || {
            let store = image.open().unwrap();
            let long = [0u32.to_be_bytes().as_slice(), &[b'k'; 90]].concat();
            // Used to be a value that was too short, or one with the wrong contents.
            assert!(is_corrupt(store.get("main", &long)), "{next:?}");
            assert!(is_corrupt(rows(&store, "main")), "{next:?}");
        });
    }
}

/// Either superblock can get lost at any time after a checkpoint, together with nothing else.
#[test]
fn one_damaged_superblock_loses_nothing() {
    // Even and odd numbers of checkpoints, as they take turns.
    for checkpoints in 1..5u32 {
        let (data, wal) = (Arc::default(), Arc::default());
        let store = open(&data, &wal).unwrap();
        for i in 0..checkpoints {
            store.put("main", i.to_be_bytes(), [1; 10]).unwrap();
            store.checkpoint().unwrap();
        }
        for in_wal in [0, 3u32] {
            for i in 0..in_wal {
                store.put("main", (100 + i).to_be_bytes(), [1; 10]).unwrap();
            }
            let image = Image::of(&data, &wal);
            for pid in [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE] {
                for damage in 0..3 {
                    let mut image = image.clone();
                    match damage {
                        0 => image.page(pid)[20] ^= 0x10,
                        1 => *image.page(pid) = [0; PAGE_SIZE],
                        _ => image.page(pid)[50..].fill(0xA5),
                    }
                    let ctx = format!("{checkpoints} checkpoints, {in_wal} later, page {pid}");
                    let (data, wal) = (disk(&image.data), disk(&image.wal));
                    for _ in 0..2 {
                        let store = open(&data, &wal).unwrap_or_else(|e| panic!("{ctx}: {e}"));
                        let found = rows(&store, "main").unwrap().len();
                        assert_eq!(found, (checkpoints + in_wal) as usize, "{ctx}");
                        store.audit().unwrap();
                        store.checkpoint().unwrap();
                    }
                }
            }
        }
    }
}

/// A crash between the writes of the two superblocks, or a database of an older version. Opening it
/// drops the log that the older superblock needs.
#[test]
fn opening_replaces_an_older_superblock() {
    let (data, wal) = (Arc::default(), Arc::default());
    let store = open(&data, &wal).unwrap();
    store.put("main", b"first".to_vec(), [1; 10]).unwrap();
    store.checkpoint().unwrap();
    let mut old = Image::of(&data, &wal);
    store.put("main", b"second".to_vec(), [1; 10]).unwrap();
    let log = Image::of(&data, &wal).wal;
    store.checkpoint().unwrap();
    let mut image = Image::of(&data, &wal);
    image.wal = log;
    let latest = Superblock::decode(image.page(SUPERBLOCK_A_PAGE)).unwrap();
    let latest = latest.slot_page_id();
    let older = SUPERBLOCK_A_PAGE + SUPERBLOCK_B_PAGE - latest;
    *image.page(older) = *old.page(older);

    let (data, wal) = (disk(&image.data), disk(&image.wal));
    drop(open(&data, &wal).unwrap());
    let mut image = Image::of(&data, &wal);
    *image.page(latest) = [0xA5; PAGE_SIZE];
    assert_eq!(rows(&image.open().unwrap(), "main").unwrap().len(), 2);
}

/// Older versions could add a level to the tree over and over. Those trees can be too high for
/// recursion, but nothing is wrong with them.
#[test]
fn trees_that_are_much_too_high_still_work() {
    const ROWS: u32 = 3_000;
    let key = |i: u32| i.to_be_bytes();
    let (data, wal) = (Arc::default(), Arc::default());
    let store = open(&data, &wal).unwrap();
    // Few rows for each leaf, and pages that nothing uses any more: they get to be the levels.
    let mut wb = WriteBatch::new("main");
    for i in 0..ROWS {
        wb.put(key(i), vec![i as u8; 890]);
    }
    store.commit(wb).unwrap();
    let mut expected = rows(&store, "main").unwrap();
    store
        .put("main", b"huge".to_vec(), vec![1; 1_200 * PAGE_SIZE])
        .unwrap();
    store.delete("main", b"huge".to_vec()).unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let mut image = Image::of(&data, &wal);
    let root = image.root("main");
    let mut leaves: Vec<(Vec<u8>, PageId)> = Vec::new();
    let mut todo = vec![root];
    while let Some(pid) = todo.pop() {
        let page = Page::from_bytes(pid, *image.page(pid)).unwrap();
        if page.kind() == PageKind::Internal {
            let children = (0..=page.entry_count()).rev();
            todo.extend(children.map(|i| page.internal_child_at(i)));
        } else {
            leaves.push((page.leaf_key(0).to_vec(), pid));
        }
    }
    assert!(leaves.len() > 700, "{} leaves", leaves.len());
    let mut unused = image.find(PageKind::Overflow);
    unused.truncate(leaves.len() - 2);
    unused.push(root);
    let mut top = leaves[0].1;
    for (pid, (first_key, leaf)) in unused.into_iter().zip(&leaves[1..]) {
        image.forge(pid, |p| {
            *p = Page::rebuild_internal(1, &[(first_key.clone(), top)], *leaf);
        });
        top = pid;
    }
    assert_eq!(top, root);

    let store = image.open().unwrap();
    assert!(rows(&store, "main").unwrap() == expected);
    let snap = store.read_branch("main").unwrap();
    let streamed = snap.cursor(None, None).unwrap().next_batch(usize::MAX);
    assert!(streamed.unwrap() == expected);
    let estimate = snap.estimate_range(None, None).unwrap();
    assert_eq!(estimate, expected.len() as u64);
    for i in [0, 1, ROWS / 2, ROWS - 1] {
        assert_eq!(store.get("main", &key(i)).unwrap().unwrap()[0], i as u8);
    }
    for branch in ["load", "delete", "merge"] {
        store.create_branch(branch, "main").unwrap();
    }
    // Each of these is the first write to a tree that is too high.
    store.put("merge", key(1), [9; 5]).unwrap();
    store.put("main", key(0), [8; 5]).unwrap();
    store.delete("delete", key(0).to_vec()).unwrap();
    let mut load = WriteBatch::new("load");
    for i in 0..200 {
        load.put(key(ROWS + i), [7; 5]);
    }
    store.commit(load).unwrap();
    assert!(rows(&store, "delete").unwrap() == expected[1..]);
    let loaded = rows(&store, "load").unwrap();
    assert!(loaded.len() == expected.len() + 200 && loaded.starts_with(&expected));
    expected[0].1 = vec![8; 5];
    assert!(rows(&store, "main").unwrap() == expected);
    let merged = store.merge_branch("merge", "main", MergeStrategy::AbortOnConflict);
    assert!(merged.unwrap().conflicts.is_empty());
    expected[1].1 = vec![9; 5];
    assert!(rows(&store, "main").unwrap() == expected);
}

/// The log of a data file that is not there, or is older than it, must not be applied: it changes
/// rows that are missing.
#[test]
fn a_log_that_does_not_fit_the_data_file_is_an_error() {
    let (data, wal) = (Arc::default(), Arc::default());
    let store = open(&data, &wal).unwrap();
    for i in 0..5u32 {
        store.put("main", i.to_be_bytes(), [1; 10]).unwrap();
    }
    store.checkpoint().unwrap();
    let old = Image::of(&data, &wal);
    for i in 5..10u32 {
        store.put("main", i.to_be_bytes(), [1; 10]).unwrap();
    }
    store.checkpoint().unwrap();
    store.put("main", "last", "row").unwrap();
    let new = Image::of(&data, &wal);

    let mix = |data: &[u8], wal: &[u8]| {
        Image {
            data: data.to_vec(),
            wal: wal.to_vec(),
        }
        .open()
    };
    assert_eq!(
        rows(&mix(&new.data, &new.wal).unwrap(), "main")
            .unwrap()
            .len(),
        11
    );
    assert!(is_corrupt(mix(&old.data, &new.wal)), "restored an old copy");
    assert!(is_corrupt(mix(&[], &new.wal)), "no data file");
    let mut wiped = new.data.clone();
    wiped[..3 * PAGE_SIZE].fill(0);
    assert!(is_corrupt(mix(&wiped, &new.wal)), "no superblocks");
    assert!(is_corrupt(mix(&wiped, &[])), "neither superblocks nor log");
    // A log that starts over after a checkpoint has no records, but it is there.
    store.checkpoint().unwrap();
    let blank = Image::of(&data, &wal).wal;
    assert!(is_corrupt(mix(&[], &blank)), "no data file, empty log");
}

/// The free list is only as good as the version that wrote it.
#[test]
fn a_bad_free_list_does_not_hand_out_pages_twice() {
    let (data, wal) = (Arc::default(), Arc::default());
    let store = open(&data, &wal).unwrap();
    // Pages that are free, but not at the end of the file, where they would be cut off.
    store.create_branch("tmp", "main").unwrap();
    store.put("tmp", "big", vec![1; 80_000]).unwrap();
    store.put("main", "last", "row").unwrap();
    store.delete_branch("tmp").unwrap();
    store.gc_pages(true).unwrap();
    assert!(store.stats().free_pages > 2, "{:?}", store.stats());
    let sb_page = if store.stats().checkpoint_generation.is_multiple_of(2) {
        SUPERBLOCK_A_PAGE
    } else {
        SUPERBLOCK_B_PAGE
    };
    drop(store);

    let mut image = Image::of(&data, &wal);
    let sb = Superblock::decode(image.page(sb_page)).unwrap();
    image.forge(sb.dag_meta_page, |p| {
        // The list ends 8 bytes per branch and 24 bytes before the end, and has two entries or
        // more: one now is there twice, and one was never allocated.
        let end = HEADER_SIZE + p.payload_len() - 32;
        let last = p.data[end - 8..end].to_vec();
        p.data[end - 16..end - 8].copy_from_slice(&last);
        p.data[end - 24..end - 16].copy_from_slice(&(sb.next_page_id + 1).to_le_bytes());
    });
    let store = image.open().unwrap();
    let mut expected = rows(&store, "main").unwrap();
    for i in 0..40u32 {
        let (k, v) = (i.to_be_bytes().to_vec(), vec![i as u8; 6_000]);
        store.put("main", k.clone(), v.clone()).unwrap();
        expected.push((k, v));
    }
    expected.sort();
    assert!(rows(&store, "main").unwrap() == expected);
    store.audit().unwrap();
}

/// A merge that takes a page from the free list which its own tree uses. It must not follow the
/// circle that comes from that.
#[test]
fn a_used_page_on_the_free_list_does_not_crash_a_merge() {
    let (data, wal) = (Arc::default(), Arc::default());
    let store = open(&data, &wal).unwrap();
    store.create_branch("tmp", "main").unwrap();
    store.put("tmp", "big", vec![1; 80_000]).unwrap();
    let mut wb = WriteBatch::new("main");
    for i in 0..200u32 {
        wb.put(i.to_be_bytes(), vec![1; 400]);
    }
    store.commit(wb).unwrap();
    store.create_branch("dev", "main").unwrap();
    store.put("dev", 0u32.to_be_bytes(), [2; 9]).unwrap();
    store.put("main", 9u32.to_be_bytes(), [3; 9]).unwrap();
    store.delete_branch("tmp").unwrap();
    store.gc_pages(true).unwrap();
    assert!(store.stats().free_pages > 2, "{:?}", store.stats());
    drop(store);

    let mut image = Image::of(&data, &wal);
    let root = image.root("main");
    let root = Page::from_bytes(root, *image.page(root)).unwrap();
    assert_eq!(root.kind(), PageKind::Internal);
    let meta = Superblock::decode(image.page(SUPERBLOCK_A_PAGE)).unwrap();
    image.forge(meta.dag_meta_page, |p| {
        // The list ends 8 bytes per branch and 24 bytes before the end.
        let end = HEADER_SIZE + p.payload_len() - 40;
        p.data[end - 8..end].copy_from_slice(&root.extra().to_le_bytes());
    });
    finishes("merge".into(), move || {
        let store = image.open().unwrap();
        let merged = store.merge_branch("dev", "main", MergeStrategy::AbortOnConflict);
        assert!(is_corrupt(merged));
    });
}
