//! Backups in the pack format: round trip, consistency under writes, damage, and the older format
//! with one file per page.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use kvist_db::pack::{restore_pack, write_pack};
use kvist_db::{
    KvistDb, KvistDbManager, LocalObjectStore, PAGE_SIZE, Session, Value, push_to_object_store,
    sha256_path,
};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kvist-pack-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn seeded_manager(dir: &Path) -> KvistDbManager {
    let mgr = KvistDbManager::new(dir).unwrap();
    let store = mgr.get_or_open_store("p").unwrap();
    Session::new(store, "main")
        .execute_sql(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
             INSERT INTO t SELECT i, 'row ' || i FROM generate_series(1, 5000) AS i",
        )
        .unwrap();
    mgr
}

fn count(mgr: &KvistDbManager, branch: &str) -> Value {
    let store = mgr.get_or_open_store("p").unwrap();
    let mut session = Session::new(store, branch);
    let mut res = session.execute_sql("SELECT count(*) FROM t").unwrap();
    res[0].rows[0].remove(0)
}

/// Change the live data and drop the pinned snapshot, so that a restore must use the files.
fn forget_live_copy(mgr: &KvistDbManager, backup: &str) {
    mgr.delete_snapshot("p", &format!("_bk_{backup}")).unwrap();
    let store = mgr.get_or_open_store("p").unwrap();
    let mut session = Session::new(store, "main");
    session.execute_sql("DELETE FROM t WHERE id > 10").unwrap();
}

#[tokio::test]
async fn a_pack_restores_after_the_live_copy_is_gone() {
    let dir = temp_dir("roundtrip");
    let mgr = seeded_manager(&dir);
    let export = mgr.export_backup("p", "main", "b1").unwrap();
    assert!(!mgr.backup_vault_dir("p", "b1").exists());
    mgr.publish_backup("p", "b1").unwrap();
    assert!(!export.staging_dir.exists());

    let vault = mgr.backup_vault_dir("p", "b1");
    assert_eq!(sha256_path(&vault).await.unwrap(), export.sha256);
    assert_eq!(std::fs::read_dir(&vault).unwrap().count(), 2);

    forget_live_copy(&mgr, "b1");
    assert_eq!(count(&mgr, "main"), Value::Int64(10));
    mgr.restore_backup_in_place("p", "b1", "main").unwrap();
    assert_eq!(count(&mgr, "main"), Value::Int64(5000));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_damaged_pack_is_rejected_and_the_branch_stays_as_it_is() {
    let dir = temp_dir("damage");
    let mgr = seeded_manager(&dir);
    mgr.export_backup("p", "main", "b1").unwrap();
    mgr.publish_backup("p", "b1").unwrap();
    forget_live_copy(&mgr, "b1");

    let vault = mgr.backup_vault_dir("p", "b1");
    let (data, manifest) = (vault.join("data.pack"), vault.join("manifest.json"));
    let good = std::fs::read(&data).unwrap();
    let good_manifest = std::fs::read_to_string(&manifest).unwrap();

    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 1;
    let mut longer = good.clone();
    longer.extend([0; 4096]);
    let cut_page = &good[..good.len() - 4096];
    let cut_byte = &good[..good.len() - 1];
    for (what, bytes) in [
        ("flipped bit", &flipped[..]),
        ("extra page", &longer[..]),
        ("missing page", cut_page),
        ("missing byte", cut_byte),
        ("empty", &[]),
    ] {
        std::fs::write(&data, bytes).unwrap();
        let err = mgr.restore_backup_in_place("p", "b1", "main").unwrap_err();
        assert!(err.to_string().contains("damaged backup"), "{what}: {err}");
        assert_eq!(count(&mgr, "main"), Value::Int64(10), "{what}");
    }
    std::fs::write(&data, &good).unwrap();

    for (what, text) in [
        ("cut", good_manifest[..20].to_string()),
        ("other backup", good_manifest.replace("\"b1\"", "\"b2\"")),
        (
            "newer",
            good_manifest.replace("kvist-pack-1", "kvist-pack-9"),
        ),
    ] {
        std::fs::write(&manifest, text).unwrap();
        mgr.restore_backup_in_place("p", "b1", "main").unwrap_err();
        assert_eq!(count(&mgr, "main"), Value::Int64(10), "{what}");
    }
    std::fs::write(&manifest, &good_manifest).unwrap();

    std::fs::remove_file(&data).unwrap();
    mgr.restore_backup_in_place("p", "b1", "main").unwrap_err();
    std::fs::write(&data, &good).unwrap();
    mgr.restore_backup_in_place("p", "b1", "main").unwrap();
    assert_eq!(count(&mgr, "main"), Value::Int64(5000));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Commits, checkpoints and freed pages between the chunks must not get into the pack.
#[test]
fn a_pack_is_one_consistent_snapshot_under_writes() {
    let dir = temp_dir("writes");
    let db = KvistDb::open(dir.join("src")).unwrap();
    db.execute(
        "CREATE TABLE a (id INT PRIMARY KEY, n INT);
         INSERT INTO a SELECT i, 100 FROM generate_series(1, 60000) AS i",
    )
    .unwrap();
    let calls = Cell::new(0);
    let write = |_| {
        calls.set(calls.get() + 1);
        if calls.get() > 1 {
            let (from, to) = (calls.get(), 60000 - calls.get());
            db.execute(&format!(
                "BEGIN; UPDATE a SET n = n - 7 WHERE id = {from};
                 UPDATE a SET n = n + 7 WHERE id = {to};
                 INSERT INTO a VALUES ({}, 100); COMMIT",
                60000 + from
            ))
            .unwrap();
            db.store().checkpoint().unwrap();
        }
        Ok(())
    };
    let report = write_pack(db.store(), "b", &dir.join("bk"), &write).unwrap();
    // One call for the size, and one per 256 pages: the work grows with the chunks, not the pages.
    assert!(calls.get() > 3, "the test needs several chunks");
    assert_eq!(calls.get(), 1 + report.total_pages.div_ceil(256));

    let (pack, target) = (dir.join("bk"), dir.join("target"));
    let store = restore_pack(&pack, "b", &target, &|_| Ok(())).unwrap();
    let res = Session::new(store, "main")
        .execute_sql("SELECT count(*), sum(n), min(n), max(n) FROM a")
        .unwrap();
    let expected = [60000, 6_000_000, 100, 100].map(Value::Int64);
    assert_eq!(res[0].rows, [expected]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_restore_needs_room_and_an_empty_folder() {
    let dir = temp_dir("room");
    let db = KvistDb::open(dir.join("src")).unwrap();
    db.execute("CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
    let pack = dir.join("bk");
    let report = write_pack(db.store(), "b", &pack, &|_| Ok(())).unwrap();
    let size = report.total_pages * PAGE_SIZE as u64;
    let room = |free: u64| {
        move |bytes: u64| match bytes <= free {
            true => Ok(()),
            false => Err(std::io::Error::other("disk full")),
        }
    };

    let target = dir.join("target");
    let err = restore_pack(&pack, "b", &target, &room(size - 1));
    assert!(err.err().unwrap().to_string().contains("disk full"));
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);

    for name in ["kvist.data", "kvist.wal"] {
        std::fs::write(target.join(name), "other").unwrap();
        let err = restore_pack(&pack, "b", &target, &room(size))
            .err()
            .unwrap();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(std::fs::read(target.join(name)).unwrap(), b"other");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        std::fs::remove_file(target.join(name)).unwrap();
    }
    restore_pack(&pack, "b", &target, &room(size)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn backups_with_one_file_per_page_still_restore() {
    let dir = temp_dir("old");
    let mgr = seeded_manager(&dir);
    mgr.create_snapshot("p", "_bk_b1", "main").unwrap();
    let vault = mgr.backup_vault_dir("p", "b1");
    let store = mgr.get_or_open_store("p").unwrap();
    push_to_object_store(&store, "b1", &LocalObjectStore::new(&vault).unwrap()).unwrap();
    forget_live_copy(&mgr, "b1");

    mgr.restore_backup_to_new_branch("p", "b1", "id", "old")
        .await
        .unwrap();
    assert_eq!(count(&mgr, "old"), Value::Int64(5000));
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The checksum of the pack would match, although the backup is useless.
#[test]
fn a_damaged_page_fails_the_backup_unless_it_is_unused() {
    let dir = temp_dir("bad-page");
    let db = KvistDb::open(dir.join("src")).unwrap();
    let store = db.store();
    let fill = |table: &str| {
        db.execute(&format!(
            "CREATE TABLE {table} (id INT PRIMARY KEY, v TEXT);
             INSERT INTO {table} SELECT i, 'row ' || i FROM generate_series(1, 5000) AS i"
        ))
        .unwrap();
        store.read_branch("main").unwrap().root_page()
    };
    // The pages of the first table end up unused in the middle of the file.
    let unused = fill("gone");
    fill("t");
    db.execute("DROP TABLE gone").unwrap();
    store.set_history_retention(Some(std::time::Duration::ZERO));
    std::thread::sleep(std::time::Duration::from_millis(5));
    store.vacuum().unwrap();
    let used = store.read_branch("main").unwrap().root_page();
    assert!(used != unused && unused < store.stats().next_page_id);
    let backup = |name: &str| write_pack(store, "b", &dir.join(name), &|_| Ok(()));
    let data_file = dir.join("src/kvist.data");
    let flip = |page: u64| {
        let mut data = std::fs::read(&data_file).unwrap();
        data[page as usize * PAGE_SIZE + 2000] ^= 0xff;
        std::fs::write(&data_file, data).unwrap();
    };

    flip(unused);
    backup("unused").unwrap();
    flip(used);
    let err = backup("bad").unwrap_err();
    assert!(err.to_string().contains("page"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}
