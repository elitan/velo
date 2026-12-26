use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use kvist_db::{
    LocalObjectStore, ObjectStore, StoreConfig, TierError, TierManifest, Value,
    cold_recover_from_object_store, open_lazy_from_object_store, pull_branch_delta,
    push_tiered_branch_delta, push_to_object_store,
};
use kvist_store::KvistStore;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tempfile::TempDir;

use crate::{damage_root_page, seeds, sql};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Op {
    Put,
    Get,
    Exists,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    Status(u16),
    Timeout,
    Missing,
    /// Half of the object.
    CutOff,
    /// One bit is wrong.
    BitFlip,
}

type Hook = Arc<dyn Fn(Op, &str) -> Fault + Send + Sync>;

/// Object storage in memory. `hook` decides about every request.
#[derive(Default)]
struct Bucket {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    hook: Mutex<Option<Hook>>,
    requests: AtomicUsize,
}

impl Bucket {
    fn on_request(&self, hook: impl Fn(Op, &str) -> Fault + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Arc::new(hook));
    }

    fn heal(&self) {
        *self.hook.lock().unwrap() = None;
    }

    fn request(&self, op: Op, key: &str) -> Result<Fault, TierError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let hook = self.hook.lock().unwrap().clone();
        match hook.map_or(Fault::None, |hook| hook(op, key)) {
            Fault::Status(status) => Err(TierError::Http {
                status,
                body: "injected".into(),
            }),
            Fault::Timeout => {
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "injected").into())
            }
            Fault::Missing => Err(TierError::Http {
                status: 404,
                body: "NoSuchKey".into(),
            }),
            other => Ok(other),
        }
    }
}

impl ObjectStore for Bucket {
    fn put_object(&self, key: &str, bytes: &[u8]) -> Result<(), TierError> {
        self.request(Op::Put, key)?;
        let mut objects = self.objects.lock().unwrap();
        objects.insert(key.to_string(), bytes.to_vec());
        Ok(())
    }

    fn get_object(&self, key: &str) -> Result<Vec<u8>, TierError> {
        let fault = self.request(Op::Get, key)?;
        let found = self.objects.lock().unwrap().get(key).cloned();
        let mut bytes = found.ok_or(TierError::Http {
            status: 404,
            body: "NoSuchKey".into(),
        })?;
        match fault {
            Fault::CutOff => bytes.truncate(bytes.len() / 2),
            Fault::BitFlip => {
                let middle = bytes.len() / 2;
                bytes[middle] ^= 4;
            }
            _ => {}
        }
        Ok(bytes)
    }

    fn exists(&self, key: &str) -> Result<bool, TierError> {
        self.request(Op::Exists, key)?;
        Ok(self.objects.lock().unwrap().contains_key(key))
    }
}

/// A database with 400 rows, already in the bucket.
fn pushed(dir: &TempDir) -> (KvistStore, Arc<Bucket>) {
    let store = KvistStore::open(dir.path().join("src"), StoreConfig::default()).unwrap();
    let x = "x".repeat(300);
    sql(
        &store,
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
             INSERT INTO t SELECT i, '{x}' || i FROM generate_series(1, 400) i"
        ),
    );
    let bucket = Arc::new(Bucket::default());
    push_to_object_store(&store, "db", &*bucket).unwrap();
    (store, bucket)
}

fn dynamic(bucket: &Arc<Bucket>) -> Arc<dyn ObjectStore> {
    bucket.clone()
}

fn is_page(key: &str) -> bool {
    key.contains("/pages/")
}

fn count(store: &KvistStore) -> i64 {
    match sql(store, "SELECT count(*) FROM t")[0][0] {
        Value::Int64(n) => n,
        ref other => panic!("{other:?}"),
    }
}

/// S3 answers 503 whenever it scales. That used to fail the query or the backup.
#[test]
fn short_outages_are_not_noticed() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    // The first two requests for every eighth object fail.
    let seen = Mutex::new(HashMap::new());
    bucket.on_request(move |op, key| {
        let mut seen = seen.lock().unwrap();
        let nth_object = seen.len();
        let (nth_object, requests) = (seen.entry((op, key.to_string()))).or_insert((nth_object, 0));
        *requests += 1;
        if *nth_object % 8 != 0 || *requests > 2 {
            return Fault::None;
        }
        match (*nth_object / 8 + *requests) % 5 {
            0 => Fault::Status(503),
            1 => Fault::Status(500),
            2 if op == Op::Get && is_page(key) => Fault::BitFlip,
            3 if op == Op::Get && is_page(key) => Fault::CutOff,
            _ => Fault::Timeout,
        }
    });
    let (lazy, _io) =
        open_lazy_from_object_store("db", dynamic(&bucket), &dir.path().join("lazy")).unwrap();
    assert_eq!(count(&lazy), 400);
    sql(&store, "INSERT INTO t VALUES (401, 'new')");
    push_to_object_store(&store, "db", &*bucket).unwrap();
    let cold = cold_recover_from_object_store("db", &*bucket, &dir.path().join("cold")).unwrap();
    assert_eq!(count(&cold), 401);
}

/// An outage used to be reported as a corrupt page.
#[test]
fn long_outages_are_errors_that_go_away() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    let cache = dir.path().join("lazy");
    let (lazy, _io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    for fault in [Fault::Status(503), Fault::Timeout] {
        bucket.on_request(move |_, _| fault);
        let before = bucket.requests.load(Ordering::SeqCst);
        let snap = lazy.read_branch("main").unwrap();
        let err = snap.range(None, None).unwrap_err();
        assert!(matches!(err, kvist_store::StoreError::Io(_)), "{err}");
        let requests = bucket.requests.load(Ordering::SeqCst) - before;
        assert!((2..10).contains(&requests), "{requests} requests");
        // Writes need pages as well, and must not leave anything half done.
        assert!(lazy.put("main", "\u{2}zzz", "x").is_err());
        assert!(cold_recover_from_object_store("db", &*bucket, &dir.path().join("cold")).is_err());
    }
    bucket.heal();
    assert_eq!(count(&lazy), 400);
    sql(&lazy, "INSERT INTO t VALUES (401, 'new')");
    drop((lazy, _io));
    let (lazy, _io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    assert_eq!(count(&lazy), 401);
}

#[test]
fn damaged_objects_are_never_used() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    let target = dir.path().join("cold");
    for fault in [Fault::Missing, Fault::CutOff, Fault::BitFlip] {
        bucket.on_request(move |op, key| match op == Op::Get && is_page(key) {
            true => fault,
            false => Fault::None,
        });
        assert!(cold_recover_from_object_store("db", &*bucket, &target).is_err());
        let lazy = open_lazy_from_object_store("db", dynamic(&bucket), &dir.path().join("lazy"));
        assert!(lazy.is_err(), "{fault:?}");
        // The manifest itself.
        bucket.on_request(move |op, key| match op == Op::Get && !is_page(key) {
            true => fault,
            false => Fault::None,
        });
        assert!(cold_recover_from_object_store("db", &*bucket, &target).is_err());
    }
    bucket.heal();
    let files: Vec<_> = std::fs::read_dir(&target).unwrap().flatten().collect();
    assert!(files.iter().all(|f| f.file_name() == "kvist.lock"));
    let cold = cold_recover_from_object_store("db", &*bucket, &target).unwrap();
    assert_eq!(count(&cold), 400);
}

/// The pages that a manifest does not mention used to be restored as zeros, without an error.
#[test]
fn incomplete_manifests_are_refused() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    let bytes = bucket.get_object("db/manifest.json").unwrap();
    let good: TierManifest = serde_json::from_slice(&bytes).unwrap();
    let damage: [fn(&mut TierManifest); 5] = [
        |m| drop(m.pages.remove(4)),
        |m| m.pages[4].page_id = 5,
        |m| m.pages[4].page_id = u64::MAX / 2,
        |m| m.total_pages += 1,
        |m| m.total_pages = u64::MAX,
    ];
    for (i, damage) in damage.iter().enumerate() {
        let mut manifest = good.clone();
        damage(&mut manifest);
        let bytes = serde_json::to_vec(&manifest).unwrap();
        bucket.put_object("db/manifest.json", &bytes).unwrap();
        let cold = cold_recover_from_object_store("db", &*bucket, &dir.path().join("cold"));
        assert!(matches!(cold, Err(TierError::Manifest(_))), "damage {i}");
        let lazy = open_lazy_from_object_store("db", dynamic(&bucket), &dir.path().join("lazy"));
        assert!(matches!(lazy, Err(TierError::Manifest(_))), "damage {i}");
    }
}

/// A slow backup that finished after a newer one used to replace it.
#[test]
fn a_slow_push_does_not_replace_a_newer_one() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    sql(&store, "INSERT INTO t VALUES (401, 'slow')");
    let (started_tx, started) = mpsc::channel();
    let (go_on, wait) = mpsc::channel::<()>();
    let (first, wait) = (AtomicUsize::new(0), Mutex::new(wait));
    bucket.on_request(move |op, _| {
        if op == Op::Put && first.fetch_add(1, Ordering::SeqCst) == 0 {
            started_tx.send(()).unwrap();
            // Until the other push is done. It may have to wait for this one, though.
            let _ = wait
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(300));
        }
        Fault::None
    });
    std::thread::scope(|s| {
        s.spawn(|| push_to_object_store(&store, "db", &*bucket).unwrap());
        started.recv().unwrap();
        sql(&store, "INSERT INTO t VALUES (402, 'fast')");
        push_to_object_store(&store, "db", &*bucket).unwrap();
        let _ = go_on.send(());
    });
    let cold = cold_recover_from_object_store("db", &*bucket, &dir.path().join("cold")).unwrap();
    assert_eq!(count(&cold), 402);
}

#[test]
fn a_push_that_fails_at_any_point_leaves_the_last_one_intact() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    let mut expected = 400;
    for fail_at in 0.. {
        sql(
            &store,
            &format!("INSERT INTO t VALUES ({}, 'x')", 1_000 + fail_at),
        );
        let puts = AtomicUsize::new(0);
        bucket.on_request(move |op, _| match op {
            Op::Put if puts.fetch_add(1, Ordering::SeqCst) == fail_at => Fault::Status(403),
            _ => Fault::None,
        });
        let res = push_to_object_store(&store, "db", &*bucket);
        bucket.heal();
        if res.is_ok() {
            assert!(fail_at > 4);
            expected = 400 + fail_at as i64 + 1;
        }
        let target = TempDir::new().unwrap();
        let cold = cold_recover_from_object_store("db", &*bucket, target.path()).unwrap();
        assert_eq!(count(&cold), expected, "failed at {fail_at}");
        if res.is_ok() {
            break;
        }
    }
}

/// The branch had moved on from the ref, so it could not be opened again to push the new commits.
#[test]
fn a_pulled_branch_with_local_commits_can_be_opened_again() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    kvist_db::push_branch_delta(&store, "db", "main", &*bucket).unwrap();
    let cache = dir.path().join("lazy");
    let pull = || pull_branch_delta("db", "main", dynamic(&bucket), &cache).unwrap();
    for checkpoint in [false, true] {
        let (lazy, io, _) = pull();
        let id = 500 + i64::from(checkpoint);
        sql(&lazy, &format!("INSERT INTO t VALUES ({id}, 'local')"));
        if checkpoint {
            lazy.checkpoint().unwrap();
        }
        drop((lazy, io));
    }
    let (lazy, io, _) = pull();
    assert_eq!(count(&lazy), 402);
    push_tiered_branch_delta(&lazy, &io, "db", "main", &*bucket).unwrap();
    drop((lazy, io));
    let (lazy, _io, _) = pull();
    assert_eq!(count(&lazy), 402);
}

/// If only the last request of a push failed, the cache did not belong to the new manifest, and had
/// changes. So it could not be opened again.
#[test]
fn a_cache_can_be_opened_after_a_push_that_failed_at_any_point() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    let mut cache = dir.path().join("lazy");
    let mut expected = 400;
    for fail_at in 0.. {
        let (lazy, io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
        assert_eq!(count(&lazy), expected, "before {fail_at}");
        expected += 1;
        sql(
            &lazy,
            &format!("INSERT INTO t VALUES ({}, 'x')", 1_000 + fail_at),
        );
        let puts = AtomicUsize::new(0);
        let (from, to) = (cache.clone(), dir.path().join(format!("crash{fail_at}")));
        let crashed = to.clone();
        bucket.on_request(move |op, _| match op {
            Op::Put if puts.fetch_add(1, Ordering::SeqCst) == fail_at => {
                copy_dir(&from, &to);
                Fault::Status(403)
            }
            _ => Fault::None,
        });
        let res = push_tiered_branch_delta(&lazy, &io, "db", "main", &*bucket);
        bucket.heal();
        drop((lazy, io));
        if res.is_ok() {
            assert!(fail_at > 5);
            break;
        }
        // Go on with what a crash would have left.
        if fail_at % 2 == 0 {
            cache = crashed;
        }
    }
    let (lazy, _io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    assert_eq!(count(&lazy), expected);
}

/// The answer got lost, but the manifest had arrived.
#[test]
fn a_push_without_an_answer_may_have_worked() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    let cache = dir.path().join("lazy");
    let (lazy, io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    for (id, arrives) in [(401, true), (402, false)] {
        sql(&lazy, &format!("INSERT INTO t VALUES ({id}, 'x')"));
        let to = Arc::downgrade(&bucket);
        bucket.on_request(move |op, key| {
            if op == Op::Put && key.ends_with("/manifest.json") {
                let bucket = to.upgrade().unwrap();
                let mut objects = bucket.objects.lock().unwrap();
                let newest = objects.iter().filter(|(k, _)| k.contains("/manifests/"));
                let newest = newest.max_by_key(|(_, bytes)| {
                    let manifest: TierManifest = serde_json::from_slice(bytes).unwrap();
                    manifest.generation
                });
                let bytes = newest.unwrap().1.clone();
                if arrives {
                    objects.insert(key.to_string(), bytes);
                }
                return Fault::Status(400);
            }
            Fault::None
        });
        assert!(push_tiered_branch_delta(&lazy, &io, "db", "main", &*bucket).is_err());
        bucket.heal();
    }
    drop((lazy, io));
    let (lazy, _io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    assert_eq!(count(&lazy), 402);
}

/// The recovery used to write the log of the cache to pages that then were fetched again.
#[test]
fn a_recovery_that_fails_leaves_the_cache_as_it_was() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    // Leave free pages behind, which are in the backup but which the cache does not fetch.
    sql(
        &store,
        "UPDATE t SET v = v || 'y'; DELETE FROM t WHERE id <= 200",
    );
    store.set_history_retention(Some(Duration::ZERO));
    store.vacuum().unwrap();
    push_to_object_store(&store, "db", &*bucket).unwrap();
    let cache = dir.path().join("lazy");
    let (lazy, io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    let before = count(&lazy);
    sql(&lazy, "INSERT INTO t VALUES (1001, 'local')");
    drop((lazy, io));
    // The log cannot be moved out of the way.
    let blocker = cache.join("kvist.wal.recover_bak/x");
    std::fs::create_dir_all(&blocker).unwrap();
    assert!(cold_recover_from_object_store("db", &*bucket, &cache).is_err());
    let (lazy, _io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
    assert_eq!(count(&lazy), before + 1);
}

/// Opening a store writes to it, which used to count as a local change of the cache.
#[test]
fn a_cache_that_was_only_read_follows_the_backups() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    let cache = dir.path().join("lazy");
    for rows in 400..404 {
        for _ in 0..2 {
            let (lazy, _io) = open_lazy_from_object_store("db", dynamic(&bucket), &cache).unwrap();
            assert_eq!(count(&lazy), rows);
        }
        sql(&store, &format!("INSERT INTO t VALUES ({}, 'x')", rows + 1));
        push_to_object_store(&store, "db", &*bucket).unwrap();
    }
}

#[test]
fn a_branch_ref_that_does_not_fit_the_manifest_is_refused() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    let (_, bref) = kvist_db::push_branch_delta(&store, "db", "main", &*bucket).unwrap();
    let key = "db/refs/branches/main.json";
    // Older versions did not store the key of the manifest.
    let mut old = serde_json::to_value(&bref).unwrap();
    old.as_object_mut().unwrap().remove("manifest_key");
    let old = serde_json::to_vec(&old).unwrap();
    bucket.put_object(key, &old).unwrap();
    pull_branch_delta("db", "main", dynamic(&bucket), &dir.path().join("fits")).unwrap();
    sql(&store, "INSERT INTO t VALUES (401, 'x')");
    push_to_object_store(&store, "db", &*bucket).unwrap();
    let pulled = pull_branch_delta("db", "main", dynamic(&bucket), &dir.path().join("newer"));
    assert!(matches!(pulled, Err(TierError::Manifest(_))));
}

/// The metadata of the cache stayed behind. It said that most pages had to be fetched, which then
/// replaced those that had changed since the recovery.
#[test]
fn a_recovery_into_a_cache_replaces_all_of_it() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    let target = dir.path().join("both");
    drop(open_lazy_from_object_store("db", dynamic(&bucket), &target).unwrap());
    let cold = cold_recover_from_object_store("db", &*bucket, &target).unwrap();
    cold.set_history_retention(Some(Duration::ZERO));
    for i in 0..4 {
        sql(&cold, &format!("UPDATE t SET v = 'changed {i}'"));
        std::thread::sleep(Duration::from_millis(3));
        cold.vacuum().unwrap();
    }
    drop(cold);
    match open_lazy_from_object_store("db", dynamic(&bucket), &target) {
        Ok((lazy, _io)) => assert_eq!(
            sql(&lazy, "SELECT count(*) FROM t WHERE v = 'changed 3'"),
            [[Value::Int64(400)]]
        ),
        Err(e) => assert!(matches!(e, TierError::Manifest(_)), "{e}"),
    }
    let store = KvistStore::open(&target, StoreConfig::default()).unwrap();
    assert_eq!(
        sql(&store, "SELECT count(*) FROM t WHERE v = 'changed 3'"),
        [[Value::Int64(400)]]
    );
}

/// The backup used to include the damaged page, with a matching SHA-256.
#[test]
fn a_damaged_page_does_not_get_into_a_backup() {
    let dir = TempDir::new().unwrap();
    let (store, bucket) = pushed(&dir);
    damage_root_page(&dir.path().join("src"), &store);
    let err = push_to_object_store(&store, "db", &*bucket).unwrap_err();
    assert!(err.to_string().contains("corrupt page"), "{err}");
    let cold = cold_recover_from_object_store("db", &*bucket, &dir.path().join("cold")).unwrap();
    assert_eq!(count(&cold), 400);
}

/// A recovery that was killed left a file behind that is as large as the database.
#[test]
fn files_of_an_interrupted_recovery_are_removed() {
    let dir = TempDir::new().unwrap();
    let (_store, bucket) = pushed(&dir);
    for name in ["cold", "lazy"] {
        let target = dir.path().join(name);
        std::fs::create_dir_all(&target).unwrap();
        for left in ["kvist.data.recover.1.1.tmp", "kvist.meta.meta.1.7.tmp"] {
            std::fs::write(target.join(left), "left over").unwrap();
        }
        match name {
            "cold" => drop(cold_recover_from_object_store("db", &*bucket, &target).unwrap()),
            _ => drop(open_lazy_from_object_store("db", dynamic(&bucket), &target).unwrap()),
        }
        for file in std::fs::read_dir(&target).unwrap().flatten() {
            let name = file.file_name().into_string().unwrap();
            assert!(!name.ends_with(".tmp"), "{name}");
        }
    }
}

#[test]
fn keys_cannot_leave_the_directory() {
    let dir = TempDir::new().unwrap();
    let bucket = LocalObjectStore::new(dir.path().join("bucket")).unwrap();
    std::fs::write(dir.path().join("secret"), "x").unwrap();
    for key in ["../secret", "a/../../secret", "/etc/hosts"] {
        assert!(bucket.put_object(key, b"y").is_err(), "{key}");
        assert!(bucket.get_object(key).is_err(), "{key}");
    }
    assert_eq!(std::fs::read(dir.path().join("secret")).unwrap(), b"x");
    bucket.put_object("a/b..c", b"y").unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for file in std::fs::read_dir(from).unwrap().flatten() {
        std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
}

/// Random writes, checkpoints, vacuums, pushes, reopens and crashes of a lazily opened database,
/// with an object store that fails all the time.
#[test]
fn a_lazy_database_never_differs_from_what_was_committed() {
    for seed in seeds(3) {
        let mut rng = StdRng::seed_from_u64(seed);
        let dir = TempDir::new().unwrap();
        let bucket = Arc::new(Bucket::default());
        let mut model = BTreeMap::new();
        {
            let store = KvistStore::open(dir.path().join("src"), StoreConfig::default()).unwrap();
            for i in 0..200u32 {
                let (key, value) = (i.to_be_bytes().to_vec(), vec![i as u8; 400]);
                store.put("main", key.clone(), value.clone()).unwrap();
                model.insert(key, value);
            }
            push_to_object_store(&store, "db", &*bucket).unwrap();
        }
        // More than one in a row is rare enough for the retries.
        let faults = Mutex::new((StdRng::seed_from_u64(seed), 0));
        bucket.on_request(move |_, _| {
            let mut faults = faults.lock().unwrap();
            let (rng, in_a_row) = &mut *faults;
            let fails = rng.random_bool(if *in_a_row == 0 { 0.005 } else { 0.5 });
            if *in_a_row == 2 || !fails {
                *in_a_row = 0;
                return Fault::None;
            }
            *in_a_row += 1;
            [Fault::Status(503), Fault::Timeout][rng.random_range(0..2)]
        });

        let mut cache = dir.path().join("lazy0");
        let mut pushed = model.clone();
        let open = |cache: &Path| {
            let opened = open_lazy_from_object_store("db", dynamic(&bucket), cache).unwrap();
            opened.0.set_history_retention(Some(Duration::ZERO));
            opened
        };
        let mut opened = Some(open(&cache));
        for step in 0..70 {
            let (store, io) = opened.as_ref().unwrap();
            match rng.random_range(0..12) {
                0..=5 => {
                    let mut batch = kvist_store::WriteBatch::new("main");
                    let start = rng.random_range(0..300u32);
                    let delete = rng.random_bool(0.4);
                    for i in start..start + rng.random_range(1..80) {
                        let key = i.to_be_bytes().to_vec();
                        if delete {
                            batch.delete(key.clone());
                            model.remove(&key);
                        } else {
                            let value = vec![step as u8; rng.random_range(1..900)];
                            batch.put(key.clone(), value.clone());
                            model.insert(key, value);
                        }
                    }
                    store.commit(batch).unwrap();
                }
                6 => store.checkpoint().unwrap(),
                7 => {
                    std::thread::sleep(Duration::from_millis(2));
                    store.vacuum().unwrap();
                }
                8 => {
                    push_tiered_branch_delta(store, io, "db", "main", &*bucket).unwrap();
                    pushed = model.clone();
                }
                9 => {
                    drop(opened.take());
                    opened = Some(open(&cache));
                }
                10 => {
                    // The process gets killed: whatever is in the files now is all there is.
                    let crashed = dir.path().join(format!("lazy{}", step + 1));
                    copy_dir(&cache, &crashed);
                    drop(opened.take());
                    cache = crashed;
                    opened = Some(open(&cache));
                }
                _ => {
                    let target = TempDir::new().unwrap();
                    let cold = cold_recover_from_object_store("db", &*bucket, target.path());
                    let snap = cold.unwrap().read_branch("main").unwrap();
                    let rows: BTreeMap<_, _> =
                        snap.range(None, None).unwrap().into_iter().collect();
                    assert!(
                        rows == pushed,
                        "seed {seed}, step {step}: the backup is wrong"
                    );
                }
            }
            if step % 7 == 0 {
                let snap = opened.as_ref().unwrap().0.read_branch("main").unwrap();
                let rows: BTreeMap<_, _> = snap.range(None, None).unwrap().into_iter().collect();
                assert!(rows == model, "seed {seed}, step {step}: wrong rows");
            }
        }
    }
}
