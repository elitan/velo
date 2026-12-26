//! Restores and checks that take longer than a request. A named pipe takes the place of the archive,
//! so a check goes on for as long as the test wants.
#![cfg(unix)]

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{Server, Target, within};

const RESTORE: &str = "backups.recoverFromBackup";
const GOOD: &[u8] = b"what the backup was";
const BAD: &[u8] = b"what the disk made of it";

/// The same job as the cron one of the server.
#[derive(Serialize, Deserialize)]
struct Maintenance;

impl northstack::Job for Maintenance {
    const KIND: &'static str = "backups.maintenance";
}

async fn maintain(srv: &Server) {
    northstack::jobs::enqueue(&*srv.db, &Maintenance)
        .await
        .unwrap();
    let app = server::build();
    let jobs = app.jobs_ref();
    jobs.run_pending(&srv.db, srv.state.clone()).await.unwrap();
}

/// A server that answers long restores after `wait`, and a project with a table `t` of one row.
async fn setup(wait: Duration) -> (Server, Target) {
    let srv = Server::start_with(|c| c.backup_wait = wait).await;
    let main = srv.project("Alpha").await;
    let input = json!({ "id": main.id, "protected": false });
    srv.call("branches.setProtected", input).await;
    run(&srv, main.id, "CREATE TABLE t (id INT)").await;
    run(&srv, main.id, "INSERT INTO t VALUES (1)").await;
    (srv, main)
}

const SHORT: Duration = Duration::from_millis(150);

async fn run(srv: &Server, branch: Uuid, sql: &str) -> Value {
    let input = json!({ "branchId": branch, "sql": sql });
    srv.call("explorer.runSql", input).await["result"]["rows"].take()
}

async fn count(srv: &Server, branch: Uuid) -> String {
    let rows = run(srv, branch, "SELECT count(*) FROM t").await;
    rows[0][0].as_str().unwrap().to_string()
}

async fn vault_list(srv: &Server, of: &Target) -> Value {
    let input = json!({ "projectId": of.project_id });
    srv.call("backups.list", input).await
}

async fn backup(srv: &Server, of: &Target) -> String {
    let before = vault_list(srv, of).await["backups"]
        .as_array()
        .unwrap()
        .len();
    let input = json!({ "projectId": of.project_id });
    // It may take longer than `backup_wait`.
    let _ = srv.try_call("backups.create", input).await;
    within(30, "a backup", async {
        loop {
            let list = vault_list(srv, of).await;
            let made = list["backups"].as_array().unwrap();
            let is_running = srv.state.backups.is_running(of.project_id);
            if made.len() > before && made[0]["status"] == "ready" && !is_running {
                return made[0]["id"].as_str().unwrap().to_string();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// A backup whose check waits for [`Held::end`].
struct Held {
    pipe: PathBuf,
    vault: PathBuf,
    aside: PathBuf,
    backup: String,
    row: (String, Option<String>),
}

impl Held {
    async fn new(srv: &Server, of: &Target, backup: &str) -> Self {
        let kvistdb = &srv.state.kvistdb;
        let vault = kvistdb.backup_vault_dir(&of.project_id.to_string(), backup);
        let turn = Uuid::now_v7();
        let at = |kind: &str| srv.dir.path().join(format!("{kind}-{turn}"));
        let (pipe, aside) = (at("pipe"), at("aside"));
        std::fs::rename(&vault, &aside).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let good = at("good");
        std::fs::write(&good, GOOD).unwrap();
        let id: Uuid = backup.parse().unwrap();
        let row = sqlx::query_as("SELECT archive_path, sha256 FROM backups WHERE id = $1")
            .bind(id)
            .fetch_one(&*srv.db)
            .await
            .unwrap();
        set_archive(
            srv,
            id,
            pipe.to_str().unwrap(),
            &kvist_db::sha256_path(&good).await.unwrap(),
        )
        .await;
        Self {
            pipe,
            vault,
            aside,
            backup: backup.to_string(),
            row,
        }
    }

    /// Wait until a check reads the archive.
    async fn reached(&self) -> File {
        let pipe = self.pipe.clone();
        let open = move || File::options().write(true).open(pipe);
        let opened = within(20, "a check", tokio::task::spawn_blocking(open)).await;
        opened.unwrap().unwrap()
    }

    /// Let the check read `content`, and put the real archive back.
    async fn end(self, srv: &Server, mut check: File, content: &[u8]) {
        check.write_all(content).unwrap();
        std::fs::rename(&self.aside, &self.vault).unwrap();
        let (path, sha256) = &self.row;
        let id = self.backup.parse().unwrap();
        set_archive(srv, id, path, sha256.as_deref().unwrap()).await;
    }
}

impl Drop for Held {
    /// If the test failed, nobody may wait for the pipe forever.
    fn drop(&mut self) {
        let _ = File::options().read(true).write(true).open(&self.pipe);
    }
}

async fn set_archive(srv: &Server, backup: Uuid, path: &str, sha256: &str) {
    sqlx::query("UPDATE backups SET archive_path = $1, sha256 = $2 WHERE id = $3")
        .bind(path)
        .bind(sha256)
        .bind(backup)
        .execute(&*srv.db)
        .await
        .unwrap();
}

fn in_place(backup: &str) -> Value {
    json!({ "backupId": backup, "mode": "restore_in_place" })
}

fn as_new(backup: &str, name: &str) -> Value {
    json!({ "backupId": backup, "mode": "new_branch", "newBranchName": name })
}

/// Ask until the answer is not that the restore goes on.
async fn until_done(srv: &Server, input: &Value) -> Result<Value, String> {
    within(60, "a restore", async {
        loop {
            match srv.try_call(RESTORE, input.clone()).await {
                Ok(out) if out["status"] == "running" => {}
                res => return res.map_err(|err| err.message),
            }
        }
    })
    .await
}

/// Wait until no restore runs. Returns those in the list.
async fn ended(srv: &Server, of: &Target) -> Vec<Value> {
    within(30, "the end of all restores", async {
        loop {
            let restores = vault_list(srv, of).await["restores"].take();
            let restores = restores.as_array().unwrap().clone();
            if restores.iter().all(|r| r["status"] != "running") {
                return restores;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

async fn safety_snapshots(srv: &Server, of: &Target) -> Vec<Value> {
    let input = json!({ "projectId": of.project_id });
    let list = srv.call("snapshots.list", input).await;
    let mut all = list["snapshots"].as_array().unwrap().clone();
    all.retain(|s| s["name"].as_str().unwrap().starts_with("pre-restore-"));
    all
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_restore_is_answered_in_time_and_runs_once() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    run(&srv, main.id, "INSERT INTO t VALUES (2)").await;
    let held = Held::new(&srv, &main, &id).await;

    let first = srv.call(RESTORE, in_place(&id)).await;
    assert_eq!(first["status"], "running", "{first}");
    let check = held.reached().await;
    for _ in 0..3 {
        let again = srv.call(RESTORE, in_place(&id)).await;
        assert_eq!(again["restore"]["id"], first["restore"]["id"], "{again}");
    }
    let list = vault_list(&srv, &main).await;
    let restores = list["restores"].as_array().unwrap();
    assert_eq!(restores.len(), 1);
    assert_eq!(restores[0]["status"], "running");
    assert_eq!(restores[0]["backupId"], json!(id));
    assert_eq!(restores[0]["branchSlug"], "main");
    assert_eq!(restores[0]["branchId"], json!(main.id));

    // The branch is in use until the end, and what is written meanwhile is in the snapshot.
    run(&srv, main.id, "INSERT INTO t VALUES (3)").await;
    assert_eq!(count(&srv, main.id).await, "3");
    held.end(&srv, check, GOOD).await;
    let after = ended(&srv, &main).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["status"], "done", "{after:?}");
    assert!(after[0]["finishedAt"].is_string());
    assert_eq!(count(&srv, main.id).await, "1");

    let done = until_done(&srv, &in_place(&id)).await.unwrap();
    assert_eq!(done["branch"]["branch"]["id"], json!(main.id));
    let snapshots = safety_snapshots(&srv, &main).await;
    assert_eq!(snapshots.len(), 1, "it ran once");
    assert_eq!(done["safetySnapshotName"], snapshots[0]["name"]);
    assert!(ended(&srv, &main).await.is_empty(), "somebody got the end");
    let input = json!({ "branchId": main.id, "snapshotId": snapshots[0]["id"] });
    srv.call("snapshots.rollback", input).await;
    assert_eq!(count(&srv, main.id).await, "3");
    srv.settle("a long restore").await;
}

/// The caller was told that the restore runs, and then the archive turns out to be damaged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_checksum_after_the_answer_restores_nothing() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    run(&srv, main.id, "INSERT INTO t VALUES (2)").await;
    for input in [in_place(&id), as_new(&id, "back")] {
        let held = Held::new(&srv, &main, &id).await;
        let first = srv.call(RESTORE, input.clone()).await;
        assert_eq!(first["status"], "running");
        let check = held.reached().await;
        held.end(&srv, check, BAD).await;

        let after = ended(&srv, &main).await;
        assert_eq!(after[0]["status"], "failed", "{after:?}");
        let reason = after[0]["error"].as_str().unwrap();
        assert!(reason.contains("checksum mismatch"), "{reason}");
        assert_eq!(count(&srv, main.id).await, "2");
        assert!(safety_snapshots(&srv, &main).await.is_empty());
        srv.settle("a failed restore").await;

        let err = srv.error(RESTORE, input.clone()).await;
        assert!(err.contains("the last restore of this backup"), "{err}");
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(ended(&srv, &main).await.is_empty());
        // The real archive is back.
        let out = until_done(&srv, &input).await.unwrap();
        let restored = out["branch"]["branch"]["id"].as_str().unwrap();
        assert_eq!(count(&srv, restored.parse().unwrap()).await, "1");
        if input["mode"] == "restore_in_place" {
            let snapshot = &safety_snapshots(&srv, &main).await[0]["id"];
            let input = json!({ "branchId": main.id, "snapshotId": snapshot });
            srv.call("snapshots.rollback", input).await;
            srv.call("snapshots.delete", json!({ "id": snapshot }))
                .await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_restore_at_a_time_writes_to_a_branch() {
    let (srv, main) = setup(SHORT).await;
    let [one, two] = [backup(&srv, &main).await, backup(&srv, &main).await];
    for (first, second) in [
        (in_place(&one), in_place(&two)),
        (as_new(&one, "back"), as_new(&two, "Back")),
    ] {
        let held = Held::new(&srv, &main, &one).await;
        srv.call(RESTORE, first.clone()).await;
        let check = held.reached().await;
        let err = srv.error(RESTORE, second).await;
        assert!(err.contains("already being restored"), "{err}");
        // Other branches do not have to wait.
        let other = format!("other-{}", first["mode"].as_str().unwrap().len());
        let input = as_new(&two, &other);
        until_done(&srv, &input).await.unwrap();
        held.end(&srv, check, GOOD).await;
        until_done(&srv, &first).await.unwrap();
        srv.settle("two restores").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_in_use_is_not_deleted() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    // No scheduled backups.
    let policy = json!({
        "projectId": main.project_id, "pitrRetentionHours": 168, "backupRetentionDays": 30,
        "scheduleIntervalHours": 0,
    });
    srv.call("backups.updatePolicy", policy).await;
    let expire = "UPDATE backups SET expires_at = '2000-01-01T00:00:00+00:00'";
    let calls = [
        (RESTORE, as_new(&id, "back")),
        ("backups.verify", json!({ "id": id })),
    ];
    for (name, input) in calls {
        let held = Held::new(&srv, &main, &id).await;
        let _ = srv.try_call(name, input).await;
        let check = held.reached().await;
        let err = srv.error("backups.delete", json!({ "id": id })).await;
        assert!(err.contains("being checked or restored"), "{err}");
        sqlx::query(expire).execute(&*srv.db).await.unwrap();
        maintain(&srv).await;
        let list = vault_list(&srv, &main).await;
        assert_eq!(list["backups"].as_array().unwrap().len(), 1, "{name}");
        held.end(&srv, check, GOOD).await;
        if name == RESTORE {
            assert_eq!(ended(&srv, &main).await[0]["status"], "done");
        }
    }
    within(20, "retention", async {
        while vault_list(&srv, &main).await["backups"] != json!([]) {
            maintain(&srv).await;
        }
    })
    .await;
    srv.settle("retention").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_check_keeps_its_result_for_the_next_call() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    let input = json!({ "id": id });
    for (content, valid) in [(BAD, false), (GOOD, true)] {
        let held = Held::new(&srv, &main, &id).await;
        let err = srv.error("backups.verify", input.clone()).await;
        assert!(err.contains("still being checked"), "{err}");
        let check = held.reached().await;
        held.end(&srv, check, content).await;
        let out = within(30, "a check", async {
            loop {
                match srv.try_call("backups.verify", input.clone()).await {
                    Err(err) if err.message.contains("still being checked") => {}
                    res => return res.unwrap(),
                }
            }
        })
        .await;
        assert_eq!(out["valid"], valid);
    }
}

/// Whoever hung up was not told that it goes on, and goes on writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_in_place_that_nobody_waits_for_changes_nothing() {
    let (srv, main) = setup(Duration::from_secs(20)).await;
    let id = backup(&srv, &main).await;
    run(&srv, main.id, "INSERT INTO t VALUES (2)").await;
    for is_back in [false, true] {
        let held = Held::new(&srv, &main, &id).await;
        let call = srv.try_call(RESTORE, in_place(&id));
        let answer = tokio::time::timeout(Duration::from_millis(100), call).await;
        assert!(answer.is_err(), "{answer:?}");
        let check = held.reached().await;
        // The same call again is somebody who waits.
        let again = async {
            if is_back {
                let out = srv.call(RESTORE, in_place(&id)).await;
                assert_eq!(out["status"], "done");
            }
        };
        let end = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            held.end(&srv, check, GOOD).await;
        };
        tokio::join!(again, end);
        assert!(ended(&srv, &main).await.is_empty());
        let left = if is_back { "1" } else { "2" };
        assert_eq!(count(&srv, main.id).await, left);
        let taken = safety_snapshots(&srv, &main).await.len();
        assert_eq!(taken, usize::from(is_back));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protecting_a_branch_stops_a_restore_that_runs() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    run(&srv, main.id, "INSERT INTO t VALUES (2)").await;
    let held = Held::new(&srv, &main, &id).await;
    srv.call(RESTORE, in_place(&id)).await;
    let check = held.reached().await;
    let input = json!({ "id": main.id, "protected": true });
    srv.call("branches.setProtected", input).await;
    held.end(&srv, check, GOOD).await;
    let after = ended(&srv, &main).await;
    let reason = after[0]["error"].as_str().unwrap();
    assert!(reason.contains("protected"), "{reason}");
    assert_eq!(count(&srv, main.id).await, "2");
    assert!(safety_snapshots(&srv, &main).await.is_empty());
}

/// A result that somebody has seen, or that no longer exists, does not answer a new wish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_restore_is_not_answered_with_an_old_one() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    for mut input in [in_place(&id), as_new(&id, "back")] {
        let is_new = input["mode"] == "new_branch";
        let held = Held::new(&srv, &main, &id).await;
        srv.call(RESTORE, input.clone()).await;
        let check = held.reached().await;
        held.end(&srv, check, GOOD).await;
        let old = ended(&srv, &main).await.remove(0);
        assert_eq!(old["status"], "done");
        let branch: Uuid = old["branchId"].as_str().unwrap().parse().unwrap();
        run(&srv, branch, "INSERT INTO t VALUES (2)").await;
        if is_new {
            srv.call("branches.delete", json!({ "id": branch })).await;
        } else {
            input["seen"] = json!([old["id"]]);
        }
        let out = until_done(&srv, &input).await.unwrap();
        let restored = &out["branch"]["branch"]["id"];
        assert_eq!(*restored != old["branchId"], is_new);
        let restored = restored.as_str().unwrap().parse().unwrap();
        assert_eq!(count(&srv, restored).await, "1");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_stops_ends_a_restore() {
    let (srv, main) = setup(SHORT).await;
    let id = backup(&srv, &main).await;
    run(&srv, main.id, "INSERT INTO t VALUES (2)").await;
    let held = Held::new(&srv, &main, &id).await;
    srv.call(RESTORE, in_place(&id)).await;
    let mut check = held.reached().await;
    srv.state.kvistdb.stop_long_work();
    // Only a part arrives, and the pipe stays open: the check ends on its own.
    check.write_all(b"what").unwrap();
    let after = ended(&srv, &main).await;
    assert_eq!(after[0]["status"], "failed", "{after:?}");
    assert_eq!(count(&srv, main.id).await, "2");
    assert!(safety_snapshots(&srv, &main).await.is_empty());
}

/// The process ends in the middle of a restore: before the new branch is there, or before SQLite
/// knows about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_start_removes_half_a_restore() {
    let (srv, main) = setup(Duration::from_secs(20)).await;
    let dev = srv.branch(&main, "dev").await;
    let id = backup(&srv, &main).await;
    let pid = main.project_id.to_string();
    let kvistdb = &srv.state.kvistdb;
    let vault = kvistdb.backup_vault_dir(&pid, &id);
    let before = srv.disagreements().await;
    assert!(before.is_empty(), "{before:#?}");
    for has_snapshot in [true, false] {
        if !has_snapshot {
            kvistdb.delete_snapshot(&pid, &format!("_bk_{id}")).unwrap();
        }
        // "dev" exists already, so its restore never got further than this.
        for (slug, is_published) in [("half", false), ("half", true), ("dev", false)] {
            let prepared = kvistdb
                .prepare_restore(&pid, &id, &vault, "main", Some(slug))
                .unwrap();
            if is_published {
                let branch = Uuid::now_v7().to_string();
                kvistdb
                    .publish_restore_as_branch(&prepared, &pid, &branch, slug)
                    .unwrap();
                kvistdb.stop_branch(&branch);
            }
            std::mem::forget(prepared);
            server::ops::reconcile_on_startup(&srv.state).await.unwrap();
            let store = kvistdb.get_or_open_store(&pid).unwrap();
            let mut names: Vec<_> = store.list_branches().into_iter().map(|b| b.name).collect();
            names.sort();
            assert_eq!(names, ["dev", "main"], "{slug}, published: {is_published}");
        }
        assert_eq!(count(&srv, dev.id).await, "1");
        let out = srv.call(RESTORE, as_new(&id, "half")).await;
        let restored = &out["branch"]["branch"]["id"];
        srv.call("branches.delete", json!({ "id": restored })).await;
    }
}
