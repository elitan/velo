//! Data files and logs written by older versions, and by newer ones that this one cannot read.
//!
//! `fixtures/first_release.bin` was written by the first version of the store (commit f838cdc97)
//! and `fixtures/first_release.txt` is what that version read from it. Its log has a snapshot, a
//! merge, a reset and new branches that no checkpoint includes.
//!
//! To check many files of an old version, put each into a directory with `kvist.data`, `kvist.wal`
//! and `model.txt` (see [`model`]), and run
//! `KVIST_COMPAT_DIR=<parent> cargo test -p kvist-store --test on_disk_compat -- all_of_a_directory`

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kvist_store::page::{PAGE_SIZE, Page, PageKind, checksum64_prefix16};
use kvist_store::superblock::{SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE, Superblock};
use kvist_store::wal::{WAL_HEADER_SIZE, WAL_MAGIC, WalOp, encode_wal_op};
use kvist_store::{
    KvOp, KvistStore, MergeStrategy, PageId, Result, SimClock, SimIo, StorageIo, StoreConfig,
    StoreError,
};
use rand::prelude::*;
use rand::rngs::StdRng;

/// When the files get opened again. They were written before.
const LATER: u64 = 1_000_000;

fn read_all(io: &SimIo) -> Vec<u8> {
    let mut buf = vec![0; io.len().unwrap() as usize];
    io.read_at(0, &mut buf).unwrap();
    buf
}

struct Disk {
    data: Arc<SimIo>,
    wal: Arc<SimIo>,
    clock: Arc<SimClock>,
}

impl Disk {
    fn new(data: &[u8], wal: &[u8], now: u64) -> Self {
        let file = |bytes: &[u8]| {
            let io = SimIo::new();
            io.write_at(0, bytes).unwrap();
            io.sync().unwrap();
            Arc::new(io)
        };
        Self {
            data: file(data),
            wal: file(wal),
            clock: Arc::new(SimClock::new(now)),
        }
    }

    fn open(&self) -> Result<KvistStore> {
        let config = StoreConfig {
            cache_pages: 512,
            ..StoreConfig::default()
        };
        self.clock.advance(10);
        KvistStore::open_with_io(
            self.data.clone(),
            self.wal.clone(),
            self.clock.clone(),
            config,
        )
    }

    fn image(&self) -> Image {
        Image {
            data: read_all(&self.data),
            wal: read_all(&self.wal),
        }
    }
}

/// A data file and its log.
#[derive(Clone)]
struct Image {
    data: Vec<u8>,
    wal: Vec<u8>,
}

impl Image {
    /// Two files, each behind its packed size. They are packed as literal bytes and runs of
    /// zeros in turn, each behind its length.
    fn unpack(mut src: &[u8]) -> Self {
        fn len(src: &mut &[u8]) -> usize {
            u32::from_le_bytes(*src.split_off(..4).unwrap().first_chunk().unwrap()) as usize
        }
        let mut file = || {
            let size = len(&mut src);
            let mut packed = src.split_off(..size).unwrap();
            let mut out = Vec::new();
            while !packed.is_empty() {
                let literal = len(&mut packed);
                out.extend_from_slice(packed.split_off(..literal).unwrap());
                let zeros = len(&mut packed);
                out.resize(out.len() + zeros, 0);
            }
            out
        };
        let (data, wal) = (file(), file());
        Self { data, wal }
    }

    fn first_release() -> (Self, &'static str) {
        (
            Self::unpack(include_bytes!("fixtures/first_release.bin")),
            include_str!("fixtures/first_release.txt"),
        )
    }

    fn disk(&self) -> Disk {
        Disk::new(&self.data, &self.wal, LATER)
    }

    /// Everything in the store, if it opens and all of it can be read.
    fn read(&self) -> Result<String> {
        try_model(&self.disk().open()?)
    }

    fn page(&mut self, pid: PageId) -> &mut [u8; PAGE_SIZE] {
        let at = pid as usize * PAGE_SIZE;
        (&mut self.data[at..at + PAGE_SIZE]).try_into().unwrap()
    }

    fn superblocks(&mut self) -> [Option<Superblock>; 2] {
        [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE].map(|pid| Superblock::decode(self.page(pid)).ok())
    }

    /// Change the encoded branches and commits of the last checkpoint.
    fn change_dag(&mut self, change: impl FnOnce(&mut Vec<u8>)) {
        let mut sb = (self.superblocks().into_iter().flatten())
            .max_by_key(|sb| sb.generation)
            .unwrap();
        let raw = self.page(sb.dag_meta_page);
        let old = Page::from_bytes(sb.dag_meta_page, *raw).unwrap();
        assert_eq!(old.payload_len(), sb.dag_meta_len as usize, "one page");
        let mut dag = old.payload_slice().to_vec();
        change(&mut dag);
        let mut page = Page::new(PageKind::Meta, old.tx_id());
        page.set_payload(&dag, 0);
        let mut sealed = Vec::new();
        page.write_sealed(&mut sealed);
        raw.copy_from_slice(&sealed);
        sb.dag_meta_len = dag.len() as u64;
        for pid in [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE] {
            *self.page(pid) = sb.encode();
        }
    }

    /// Where each record of the log starts, and where the last one ends.
    fn records(&self) -> Vec<usize> {
        let mut ends = vec![0];
        while let Some(header) = self.wal[*ends.last().unwrap()..].first_chunk::<8>()
            && header[..4] == WAL_MAGIC
        {
            let len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
            ends.push(ends.last().unwrap() + WAL_HEADER_SIZE + len);
        }
        ends
    }

    fn add_record(&mut self, lsn: u64, payload: &[u8]) {
        let end = *self.records().last().unwrap();
        self.wal.truncate(end);
        self.wal.extend(record(lsn, payload));
    }
}

fn record(lsn: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = WAL_MAGIC.to_vec();
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(lsn.to_le_bytes());
    let checksum = checksum64_prefix16(out[..].try_into().unwrap(), payload);
    out.extend(checksum.to_le_bytes());
    out.extend(payload);
    out
}

fn model(store: &KvistStore) -> String {
    try_model(store).unwrap()
}

/// What is in each branch and snapshot: `key hash length` for each row.
fn try_model(store: &KvistStore) -> Result<String> {
    use std::fmt::Write;
    let fnv = |v: &[u8]| {
        v.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        })
    };
    let mut out = String::new();
    let mut rows = |title: String, snap: kvist_store::ReadSnapshot| -> Result<()> {
        writeln!(out, "{title}").unwrap();
        for (k, v) in snap.range(None, None)? {
            let key = String::from_utf8_lossy(&k);
            writeln!(out, "{key} {:x} {}", fnv(&v), v.len()).unwrap();
        }
        Ok(())
    };
    let mut branches = store.list_branches();
    branches.sort_by(|a, b| a.name.cmp(&b.name));
    for b in branches {
        let title = format!("branch {} {}", b.name, b.head.0);
        rows(title, store.read_branch(&b.name)?)?;
    }
    let mut snapshots = store.list_snapshots();
    snapshots.sort_by(|a, b| a.name.cmp(&b.name));
    for s in snapshots {
        let title = format!("snapshot {} {}", s.name, s.commit.0);
        rows(title, store.read_snapshot(&s.name)?)?;
    }
    Ok(out)
}

/// Open files of an older version, and use everything that reads or changes what it wrote.
fn upgrade(image: &Image, expected: &str) {
    let disk = image.disk();
    let check = |store: &KvistStore, step: &str| {
        assert!(model(store) == expected, "{step}:\n{}", model(store));
    };
    let store = disk.open().unwrap();
    check(&store, "open");
    store.checkpoint().unwrap();
    store.gc_pages(false).unwrap();
    check(&store, "GC");
    drop(store);
    let store = disk.open().unwrap();
    check(&store, "open again");
    store.gc_pages(true).unwrap();
    check(&store, "GC of commits");
    let audit = store.audit().map(|a| a.leaked);
    // Older versions could leave leaves at different depths.
    if !matches!(&audit, Err(e) if e.to_string().contains("same depth")) {
        assert_eq!(audit.unwrap(), []);
    }

    // Each branch gets new rows, and a restore brings back what was there.
    let before = disk.clock.advance(10);
    for b in store.list_branches() {
        disk.clock.advance(10);
        let fork = format!("fork-{}", b.name);
        store.create_branch(&fork, &b.name).unwrap();
        for i in 0..50 {
            let key = format!("key{:05}", i * 11);
            store.put(&fork, key, vec![i as u8; 200]).unwrap();
        }
        store
            .merge_branch(&fork, &b.name, MergeStrategy::SourceWins)
            .unwrap();
        let get = |branch: &str| store.read_branch(branch).unwrap().range(None, None);
        assert_eq!(get(&b.name).unwrap(), get(&fork).unwrap());
        store
            .restore_branch_at_time(&b.name, None, &b.name, before)
            .unwrap();
        store.delete_branch(&fork).unwrap();
    }
    let contents = |m: &str| {
        let title = |l: &str| l.starts_with("branch ") || l.starts_with("snapshot ");
        let strip = |l: &str| match title(l) {
            true => l.rsplit_once(' ').unwrap().0.to_string(),
            false => l.to_string(),
        };
        m.lines().map(strip).collect::<Vec<_>>()
    };
    assert!(
        contents(&model(&store)) == contents(expected),
        "{}",
        model(&store)
    );
    store.set_history_retention(Some(Duration::ZERO));
    disk.clock.advance(10);
    store.vacuum().unwrap();
    drop(store);
    let store = disk.open().unwrap();
    assert!(
        contents(&model(&store)) == contents(expected),
        "{}",
        model(&store)
    );
}

#[test]
fn files_of_the_first_release_upgrade() {
    let (image, expected) = Image::first_release();
    upgrade(&image, expected);
}

/// Both superblocks have the same position in the log.
#[test]
fn a_damaged_superblock_of_the_first_release_loses_nothing() {
    let (image, expected) = Image::first_release();
    for pid in [SUPERBLOCK_A_PAGE, SUPERBLOCK_B_PAGE] {
        let mut damaged = image.clone();
        damaged.page(pid)[20] ^= 1;
        upgrade(&damaged, expected);
    }
}

/// `main` with a merge and a value on overflow pages, a second branch and a
/// snapshot. Checkpointed.
fn sample() -> Disk {
    let disk = Disk::new(&[], &[], 1_000);
    let store = disk.open().unwrap();
    for i in 0..30 {
        disk.clock.advance(1);
        store.put("main", format!("key{i}"), vec![i; 100]).unwrap();
        if i == 10 {
            store.create_branch("dev", "main").unwrap();
            store.create_snapshot("snap", "main").unwrap();
            store.put("dev", "large", vec![7; 9_000]).unwrap();
        }
    }
    store
        .merge_branch("dev", "main", MergeStrategy::SourceWins)
        .unwrap();
    store.checkpoint().unwrap();
    disk
}

/// Each version added a field to the end of the branches and commits.
#[test]
fn branches_and_commits_of_every_older_version_upgrade() {
    let mut image = sample().image();
    let expected = image.read().unwrap();
    let branch_ids = 8 + 2 * 8;
    for (field, size) in [
        ("next rowid", 8),
        ("history floor", 8),
        ("branch ids", branch_ids),
    ] {
        println!("without {field}");
        image.change_dag(|dag| dag.truncate(dag.len() - size));
        upgrade(&image, &expected);
    }
    // Cut off in the middle of the oldest part.
    for size in [1, 4, 8, 20] {
        let mut damaged = image.clone();
        damaged.change_dag(|dag| dag.truncate(dag.len() - size));
        damaged.read().unwrap_err();
    }
}

/// A newer version may add fields as well. The next checkpoint would drop them.
#[test]
fn branches_and_commits_of_a_newer_version_are_an_error() {
    let disk = sample();
    let store = disk.open().unwrap();
    // This adds what the restore undid, which is the last field so far.
    let before = disk.clock.advance(10);
    store.put("main", "late", "1").unwrap();
    disk.clock.advance(10);
    store
        .restore_branch_at_time("main", None, "main", before)
        .unwrap();
    store.checkpoint().unwrap();
    drop(store);
    let image = disk.image();
    image.read().unwrap();
    for more in [&[0][..], &[1, 0, 0, 0], &[0; 8]] {
        let mut newer = image.clone();
        newer.change_dag(|dag| dag.extend(more));
        let err = newer.read().unwrap_err();
        assert!(matches!(err, StoreError::Serialization(_)), "{err}");
    }
}

#[test]
fn a_newer_superblock_is_an_error() {
    let image = sample().image();
    for version in [0, 2, u32::MAX] {
        // Also if the other one could still be read.
        for changed in [&[SUPERBLOCK_A_PAGE][..], &[SUPERBLOCK_B_PAGE], &[1, 2]] {
            let mut newer = image.clone();
            for &pid in changed {
                let mut sb = Superblock::decode(newer.page(pid)).unwrap();
                sb.version = version;
                *newer.page(pid) = sb.encode();
            }
            let disk = newer.disk();
            let Err(err) = disk.open() else {
                panic!("opened version {version}")
            };
            assert!(err.to_string().contains("unsupported version"), "{err}");
            assert!(disk.image().data == newer.data, "changed the file");
        }
    }
}

/// The payloads that a newer version may write and this one cannot read.
fn newer_records() -> Vec<Vec<u8>> {
    let put = encode_wal_op(&WalOp::CommitBatch {
        branch: "main".into(),
        ops: vec![KvOp::Put {
            key: b"newer".to_vec(),
            value: b"1".to_vec(),
        }],
        timestamp_ms: LATER,
        message: String::new(),
    });
    let mut unknown_kv = put.clone();
    let tag = put.len() - (4 + 5 + 4 + 1) - 1;
    assert_eq!(unknown_kv[tag], 1);
    unknown_kv[tag] = 3;
    vec![
        vec![200, 1, 2, 3],
        [&put[..], b"a new field"].concat(),
        unknown_kv,
    ]
}

/// The log used to end at such a record, and was cut off there.
#[test]
fn log_records_of_a_newer_version_are_an_error() {
    for payload in newer_records() {
        let disk = sample();
        disk.open().unwrap().put("main", "known", "1").unwrap();
        let mut image = disk.image();
        let last = image.superblocks()[0].as_ref().unwrap().wal_checkpoint_lsn + 1;
        assert_eq!(image.records().len(), 2);
        image.add_record(last + 1, &payload);
        image.add_record(
            last + 2,
            &encode_wal_op(&WalOp::DeleteSnapshot {
                name: "snap".into(),
            }),
        );

        let disk = image.disk();
        let Err(err) = disk.open() else {
            panic!("opened a log with {payload:?}")
        };
        assert!(matches!(err, StoreError::CorruptWal { .. }), "{err}");
        assert!(disk.image().wal == image.wal, "changed the log");
    }
}

/// A clean exit of the newer version makes a checkpoint, but its records may still be in the log.
#[test]
fn log_records_of_a_newer_version_do_not_matter_after_a_checkpoint() {
    for payload in newer_records() {
        let mut image = sample().image();
        let checkpoint = image.superblocks()[0].as_ref().unwrap().wal_checkpoint_lsn;
        image.wal.clear();
        image.add_record(checkpoint - 1, &payload);
        image.add_record(checkpoint, &payload);
        let expected = image.read().unwrap();
        upgrade(&image, &expected);

        let drop_snapshot = WalOp::DeleteSnapshot {
            name: "snap".into(),
        };
        image.add_record(checkpoint + 1, &encode_wal_op(&drop_snapshot));
        let store = image.disk().open().unwrap();
        assert!(
            store.list_snapshots().is_empty(),
            "lost the record after it"
        );
    }
}

/// A crash in the middle of a checkpoint, right when it wrote the newest superblock.
#[test]
fn a_torn_superblock_falls_back_to_the_older_one_and_its_log() {
    let disk = sample();
    let store = disk.open().unwrap();
    store.put("main", "after", vec![1; 5_000]).unwrap();
    store.create_branch("late", "main").unwrap();
    store.create_snapshot("latesnap", "dev").unwrap();
    store.delete("late", "key3").unwrap();
    let expected = model(&store);
    let before = disk.image();
    store.checkpoint().unwrap();
    drop(store);
    let mut after = disk.image();
    let newest = after.superblocks()[0].clone().unwrap();
    let slot = newest.slot_page_id();
    let other = SUPERBLOCK_A_PAGE + SUPERBLOCK_B_PAGE - slot;
    let mut old = before.clone();
    let old_page = *old.page(other);
    for written in [0, 1, 30, 71] {
        // The log starts over only after both superblocks are on the disk.
        let mut torn = after.clone();
        torn.wal.clone_from(&before.wal);
        *torn.page(other) = old_page;
        let new = newest.encode();
        *torn.page(slot) = *old.page(slot);
        torn.page(slot)[..written].copy_from_slice(&new[..written]);
        torn.page(slot)[written..72].fill(0xAA);
        upgrade(&torn, &expected);
    }
}

/// Damage anything, anywhere. The store must return an error, or everything up to some record of
/// the log.
#[test]
fn damaged_files_of_the_first_release_lose_nothing_silently() {
    let var = |name, default| std::env::var(name).map_or(default, |n| n.parse().unwrap());
    let first: u64 = var("KVIST_FUZZ_SEED", 0);
    let (image, expected) = Image::first_release();
    let records = image.records();
    assert_eq!(records.last(), Some(&image.wal.len()));
    let states: Vec<String> = (records.iter())
        .map(|&end| {
            let mut cut = image.clone();
            cut.wal.truncate(end);
            cut.read().unwrap()
        })
        .collect();
    assert_eq!(states.last().unwrap(), expected);

    let (mut failed, mut intact) = (0, 0);
    for seed in first..first + var("KVIST_FUZZ_SEEDS", 1_500) {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut damaged = image.clone();
        let is_wal = rng.random_bool(0.4);
        let file = match is_wal {
            true => &mut damaged.wal,
            false => &mut damaged.data,
        };
        // Where the damage starts.
        let mut at = rng.random_range(0..file.len());
        match rng.random_range(0..6) {
            0 | 1 => file[at] ^= 1 << rng.random_range(0..8),
            2 => file.truncate(at),
            3 => {
                let end = file.len().min(at + rng.random_range(1..5_000));
                file[at..end].fill(*[0, 0xFF].choose(&mut rng).unwrap());
            }
            4 => {
                let from = rng.random_range(0..file.len());
                let n = rng.random_range(1..600).min(file.len() - at.max(from));
                file.copy_within(from..from + n, at);
            }
            _ => {
                at = file.len();
                let n = rng.random_range(1..10_000);
                file.extend((0..n).map(|_| rng.random::<u8>()));
            }
        }
        match damaged.read() {
            Err(_) => failed += 1,
            Ok(found) => {
                intact += 1;
                // A log may always end early, as a crash does that too.
                let kept = match is_wal {
                    true => records.iter().rposition(|&end| end <= at).unwrap(),
                    false => states.len() - 1,
                };
                assert!(states[kept..].contains(&found), "seed {seed}:\n{found}");
            }
        }
    }
    println!("{failed} failed, {intact} opened");
}

#[test]
fn all_of_a_directory() {
    let Ok(parent) = std::env::var("KVIST_COMPAT_DIR") else {
        return;
    };
    for dir in std::fs::read_dir(parent).unwrap() {
        let dir = dir.unwrap().path();
        println!("{}", dir.display());
        let read = |name: &str| std::fs::read(Path::new(&dir).join(name)).unwrap();
        let expected = String::from_utf8(read("model.txt")).unwrap();
        let image = Image {
            data: read("kvist.data"),
            wal: read("kvist.wal"),
        };
        upgrade(&image, &expected);
    }
}
