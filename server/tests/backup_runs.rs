//! Backups run in the background: long ones, concurrent ones, and ones that a crash or the deletion
//! of the project interrupts. A mock S3 server that holds every upload keeps a backup running.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode, Uri};
use kvist_db::KvistDbManager;
use kvist_proxy::BranchRouteTable;
use northstack::testing::{Client, TestDb};
use northstack::{ErrorCode, Realtime};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use uuid::Uuid;

use server::db::{Backup, BackupStatus};
use server::features::backups::reconcile_interrupted_backups;
use server::features::backups::types::{
    BackupRestore, CreateBackupOutput, ListBackupsOutput, RecoverFromBackupOutput, RestoreStatus,
};
use server::features::explorer::types::RunSqlOutput;
use server::features::projects::types::CreateProjectOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

/// What the mock server for S3 and the alert webhook has seen.
#[derive(Default)]
struct Remote {
    /// Paths of the stored objects.
    objects: Mutex<BTreeSet<String>>,
    uploads_started: AtomicUsize,
    refuse_deletes: AtomicBool,
    /// Alerts wait for a permit too.
    hold_alerts: AtomicBool,
    alerts: Mutex<Vec<String>>,
}

impl Remote {
    fn objects(&self) -> Vec<String> {
        self.objects.lock().unwrap().iter().cloned().collect()
    }
}

struct Env {
    client: Client,
    state: AppState,
    project: Uuid,
    root_branch: Uuid,
    /// Every permit lets one S3 upload finish.
    uploads: Arc<Semaphore>,
    remote: Arc<Remote>,
    _db: TestDb,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn new(backup_wait: Duration, request_timeout: Duration) -> Self {
        let uploads = Arc::new(Semaphore::new(0));
        let remote = Arc::new(Remote::default());
        let (gate, seen) = (Arc::clone(&uploads), Arc::clone(&remote));
        let s3 =
            Router::new().fallback(move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let (gate, seen) = (Arc::clone(&gate), Arc::clone(&seen));
                async move {
                    let path = uri.path().to_string();
                    if path == "/alert" {
                        seen.alerts
                            .lock()
                            .unwrap()
                            .push(String::from_utf8(body.to_vec()).unwrap());
                        if seen.hold_alerts.load(Ordering::SeqCst) {
                            gate.acquire().await.unwrap().forget();
                        }
                    } else if method == Method::PUT {
                        seen.uploads_started.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.unwrap().forget();
                        seen.objects.lock().unwrap().insert(path);
                    } else if method == Method::DELETE {
                        if seen.refuse_deletes.load(Ordering::SeqCst) {
                            return StatusCode::FORBIDDEN;
                        }
                        seen.objects.lock().unwrap().remove(&path);
                    }
                    StatusCode::OK
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, s3).await });

        let db = northstack::testing::db(&MIGRATOR).await;
        let dir = tempfile::tempdir().unwrap();
        let realtime = Realtime::new().allow_anonymous();
        let state = AppState::new(
            db.pool(),
            Arc::new(KvistDbManager::new(dir.path()).unwrap()),
            Arc::new(BranchRouteTable::new()),
            realtime.clone(),
            KvistRuntimeConfig {
                s3_access_key_id: Some("key".into()),
                s3_secret_access_key: Some("secret".into()),
                alert_webhook_url: Some(format!("{endpoint}/alert")),
                backup_wait,
                ..KvistRuntimeConfig::default()
            },
        );
        let app = server::build_with_options(realtime, false);
        let client = Client::new(app.router(state.clone(), db.pool(), request_timeout));
        let created: CreateProjectOutput = client
            .call("projects.create", &json!({ "name": "Runs" }))
            .await
            .unwrap();
        let env = Self {
            client,
            state,
            project: created.project.id,
            root_branch: created.root_branch.id,
            uploads,
            remote,
            _db: db,
            _dir: dir,
        };
        env.sql("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
            .await;
        let _: Value = env
            .client
            .call(
                "backups.updatePolicy",
                &json!({
                    "projectId": env.project, "pitrRetentionHours": 168, "backupRetentionDays": 30,
                    "scheduleIntervalHours": 24, "s3Enabled": true, "s3Endpoint": endpoint,
                    "s3Bucket": "b", "s3Region": "us-east-1"
                }),
            )
            .await
            .unwrap();
        env
    }

    async fn sql(&self, sql: &str) -> RunSqlOutput {
        let input =
            json!({ "branchId": self.root_branch, "sql": sql, "confirmProtectedWrite": true });
        self.client.call("explorer.runSql", &input).await.unwrap()
    }

    async fn create(&self, name: &str) -> northstack::RpcResult<Backup> {
        let input = json!({ "projectId": self.project, "name": name });
        let out: CreateBackupOutput = self.client.call("backups.create", &input).await?;
        Ok(out.backup)
    }

    /// Start a backup that takes longer than `backup_wait`, and wait until its upload is held.
    async fn start(&self, name: &str) -> Backup {
        match self.create(name).await {
            Ok(backup) => assert_eq!(backup.status, BackupStatus::Running),
            // A slow machine did not even get to its row in that time.
            Err(err) => assert!(err.message.contains("still starting"), "{err}"),
        }
        self.upload_started().await;
        let mut backups = self.list().await;
        assert_eq!(backups.len(), 1);
        backups.remove(0)
    }

    async fn list(&self) -> Vec<Backup> {
        let input = json!({ "projectId": self.project });
        let out: ListBackupsOutput = self.client.call("backups.list", &input).await.unwrap();
        out.backups
    }

    async fn wait_until(&self, what: &str, done: impl Fn(&[Backup]) -> bool) -> Vec<Backup> {
        for _ in 0..500 {
            let backups = self.list().await;
            if done(&backups) {
                return backups;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out: {what}");
    }

    fn vault(&self, backup: Uuid) -> std::path::PathBuf {
        let kvistdb = &self.state.kvistdb;
        kvistdb.backup_vault_dir(&self.project.to_string(), &backup.to_string())
    }

    fn staging(&self, backup: Uuid) -> std::path::PathBuf {
        let kvistdb = &self.state.kvistdb;
        kvistdb.backup_staging_dir(&self.project.to_string(), &backup.to_string())
    }

    fn has_snapshot(&self, backup: Uuid) -> bool {
        let store = self
            .state
            .kvistdb
            .get_or_open_store(&self.project.to_string());
        let name = format!("_bk_{backup}");
        store
            .unwrap()
            .list_snapshots()
            .iter()
            .any(|s| s.name == name)
    }

    async fn upload_started(&self) {
        for _ in 0..500 {
            if self.remote.uploads_started.load(Ordering::SeqCst) > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no upload started");
    }

    async fn run_ended(&self) {
        for _ in 0..500 {
            if !self.state.backups.is_running(self.project) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the backup is still running");
    }

    /// Run the maintenance job once, in a task of its own.
    fn maintain(&self) -> tokio::task::JoinHandle<()> {
        let state = self.state.clone();
        tokio::spawn(async move {
            let app = server::build_with_options(state.realtime.clone(), false);
            northstack::enqueue(&state.db, &server::features::backups::RunBackupMaintenance)
                .await
                .unwrap();
            app.jobs_ref()
                .run_pending(&state.db, state.clone())
                .await
                .unwrap();
        })
    }

    /// A project without S3, with a scheduled backup that is due.
    async fn second_project(&self) -> CreateProjectOutput {
        let input = json!({ "name": "Second" });
        self.client.call("projects.create", &input).await.unwrap()
    }

    async fn insert_row(&self, status: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO backups (id, project_id, branch_id, branch_slug, name, kind, status,
                                  storage_backend, archive_path, created_at)
             VALUES ($1, $2, $3, 'main', 'x', 'manual', $4, 'local', $5, $6)",
        )
        .bind(id)
        .bind(self.project)
        .bind(self.root_branch)
        .bind(status)
        .bind(self.vault(id).to_string_lossy().to_string())
        .bind(chrono::Utc::now())
        .execute(&self.state.db)
        .await
        .unwrap();
        id
    }
}

fn fill(dir: &Path) {
    std::fs::create_dir_all(dir.join("pages")).unwrap();
    std::fs::write(dir.join("pages/a.pg"), b"x").unwrap();
}

#[tokio::test]
async fn long_backup_answers_running_then_finishes_and_blocks_a_second_one() {
    let env = Env::new(Duration::from_millis(300), Duration::from_secs(30)).await;

    let first = env.start("first").await;
    assert_eq!(first.status, BackupStatus::Running);
    assert_eq!(first.name, "first");
    assert!(env.staging(first.id).exists() && !env.vault(first.id).exists());

    let err = env.create("second").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{err}");
    for rpc in ["backups.delete", "backups.verify"] {
        let res: northstack::RpcResult<Value> =
            env.client.call(rpc, &json!({ "id": first.id })).await;
        assert!(res.unwrap_err().message.contains("still running"));
    }

    let _: Value = env
        .client
        .call("backups.pin", &json!({ "id": first.id, "pinned": true }))
        .await
        .unwrap();

    env.uploads.add_permits(1);
    let done = env
        .wait_until("ready", |b| b[0].status == BackupStatus::Ready)
        .await;
    assert_eq!(done.len(), 1, "the refused backup must not leave a row");
    assert!(done[0].sha256.is_some());
    assert!(done[0].pinned && done[0].expires_at.is_none());
    assert!(!env.staging(first.id).exists() && env.vault(first.id).exists());

    env.sql("DELETE FROM t").await;
    let input = json!({ "backupId": first.id, "mode": "new_branch", "newBranchName": "back" });
    let rpc = "backups.recoverFromBackup";
    let branch = match env.client.call(rpc, &input).await.unwrap() {
        RecoverFromBackupOutput::Done(restored) => restored.branch.branch.id,
        // A slow machine needs longer than `backup_wait`.
        RecoverFromBackupOutput::Running { restore } => loop {
            let input = json!({ "id": restore.id });
            let now: BackupRestore = env.client.call("backups.getRestore", &input).await.unwrap();
            match now.status {
                RestoreStatus::Running => tokio::time::sleep(Duration::from_millis(20)).await,
                RestoreStatus::Done => break now.branch_id.unwrap(),
                RestoreStatus::Failed => panic!("{now:?}"),
            }
        },
    };
    let rows: RunSqlOutput = env
        .client
        .call(
            "explorer.runSql",
            &json!({ "branchId": branch, "sql": "SELECT count(*) FROM t" }),
        )
        .await
        .unwrap();
    assert_eq!(rows.result.rows[0][0].as_deref(), Some("2"));

    env.run_ended().await;
    env.uploads.add_permits(1);
    // The answer can come before the backup is done, so only the list counts.
    let _ = env.create("third").await;
    let backups = env
        .wait_until("both are ready", |b| {
            b.len() == 2 && b.iter().all(|b| b.status == BackupStatus::Ready)
        })
        .await;
    let third = backups.iter().find(|b| b.name == "third").unwrap();
    assert!(!third.pinned && third.expires_at.is_some());
}

#[tokio::test]
async fn short_concurrent_backups_take_turns() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    env.uploads.add_permits(3);
    let (a, b, c) = tokio::join!(env.create("a"), env.create("b"), env.create("c"));
    for backup in [a, b, c] {
        assert_eq!(backup.unwrap().status, BackupStatus::Ready);
    }
}

#[tokio::test]
async fn backup_survives_the_end_of_its_request() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    let input = json!({ "projectId": env.project, "name": "cut off" });
    // A slow machine may not even start the backup before the first request is cut off.
    for tries in 1..=10 {
        let app = server::build_with_options(env.state.realtime.clone(), false);
        let timeout = tries * Duration::from_millis(500);
        let client = Client::new(app.router(env.state.clone(), env.state.db.clone(), timeout));
        let (status, _) = client
            .post_raw("/rpc/backups.create", serde_json::to_vec(&input).unwrap())
            .await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        if !env.list().await.is_empty() {
            break;
        }
    }
    env.uploads.add_permits(1);
    let done = env
        .wait_until("ready", |b| b[0].status == BackupStatus::Ready)
        .await;
    assert!(env.vault(done[0].id).exists());
}

#[tokio::test]
async fn failed_backup_leaves_no_files_and_no_snapshot() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    // A file where the folder of the project's backups belongs.
    let folder = env.vault(Uuid::nil()).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
    std::fs::write(&folder, b"in the way").unwrap();

    env.create("fails").await.unwrap_err();
    let row = &env.list().await[0];
    assert_eq!(row.status, BackupStatus::Failed);
    assert!(row.error_message.is_some() && row.expires_at.is_some());
    assert!(!env.has_snapshot(row.id));

    std::fs::remove_file(&folder).unwrap();
    env.uploads.add_permits(1);
    env.create("works again").await.unwrap();
}

#[tokio::test]
async fn deleting_the_project_during_a_backup_leaves_nothing() {
    let env = Env::new(Duration::from_millis(300), Duration::from_secs(30)).await;
    let backup = env.start("doomed").await;
    // Another object with the same prefix.
    let other = format!(
        "/b/kvist-backups/{}/archives/{}.kvistbk",
        env.project,
        Uuid::now_v7()
    );
    env.remote.objects.lock().unwrap().insert(other.clone());
    let _: Value = env
        .client
        .call("projects.delete", &json!({ "id": env.project }))
        .await
        .unwrap();
    env.uploads.add_permits(1);
    env.run_ended().await;
    assert!(!env.vault(backup.id).exists() && !env.staging(backup.id).exists());
    assert_eq!(env.remote.objects(), [other], "only this backup's object");
}

/// The upload works, but the backup can't be completed after it.
async fn fail_after_the_upload(env: &Env) -> Backup {
    let backup = env.start("fails late").await;
    fill(&env.vault(backup.id));
    env.uploads.add_permits(1);
    env.run_ended().await;
    let row = env.list().await.remove(0);
    assert_eq!(row.status, BackupStatus::Failed);
    assert!(!env.staging(row.id).exists());
    row
}

#[tokio::test]
async fn failure_after_the_upload_deletes_the_object() {
    let env = Env::new(Duration::from_millis(300), Duration::from_secs(30)).await;
    let row = fail_after_the_upload(&env).await;
    assert_eq!(env.remote.objects(), [""; 0]);
    assert_eq!(row.s3_key, None);
}

/// Also if the project, and with it the row of the backup, is gone.
#[tokio::test]
async fn an_object_that_could_not_be_deleted_is_deleted_later() {
    for delete_project in [false, true] {
        let env = Env::new(Duration::from_millis(300), Duration::from_secs(30)).await;
        env.remote.refuse_deletes.store(true, Ordering::SeqCst);
        if delete_project {
            env.start("doomed").await;
            let _: Value = env
                .client
                .call("projects.delete", &json!({ "id": env.project }))
                .await
                .unwrap();
            env.uploads.add_permits(1);
            env.run_ended().await;
        } else {
            let row = fail_after_the_upload(&env).await;
            assert_eq!(row.s3_key, None);
        }
        assert_eq!(env.remote.objects().len(), 1);

        env.remote.refuse_deletes.store(false, Ordering::SeqCst);
        sqlx::query("UPDATE northstack_jobs SET run_at = '2000-01-01T00:00:00.000+00:00' WHERE status = 'queued'")
            .execute(&env.state.db)
            .await
            .unwrap();
        server::build_with_options(env.state.realtime.clone(), false)
            .jobs_ref()
            .run_pending(&env.state.db, env.state.clone())
            .await
            .unwrap();
        assert_eq!(
            env.remote.objects(),
            [""; 0],
            "project gone: {delete_project}"
        );
    }
}

#[tokio::test]
async fn restart_settles_interrupted_backups_and_touches_nothing_else() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    env.uploads.add_permits(1);
    let ready = env.create("ready").await.unwrap();

    // Killed while writing.
    let partial = env.insert_row("running").await;
    fill(&env.staging(partial));
    let project = env.project.to_string();
    env.state
        .kvistdb
        .create_snapshot(&project, &format!("_bk_{partial}"), "main")
        .unwrap();
    // Killed between the rename that completes the vault and the update of the row.
    let complete = env.insert_row("running").await;
    fill(&env.vault(complete));
    // A power cut kept the row but lost the rename.
    let renamed = env.insert_row("ready").await;
    fill(&env.staging(renamed));
    // Unfinished, and the row is gone.
    let orphan = Uuid::now_v7();
    fill(&env.staging(orphan));
    // Folders that may be complete backups, or that this app did not create.
    let folder = env.vault(ready.id).parent().unwrap().to_path_buf();
    let unknown = Uuid::now_v7();
    let foreign = [
        folder.join(unknown.to_string()),
        folder.join(".partial-notes"),
        folder.join("my files"),
        folder.parent().unwrap().join("other").join(".partial-0194"),
    ];
    for dir in &foreign {
        fill(dir);
    }

    reconcile_interrupted_backups(&env.state).await.unwrap();
    for _ in 0..500 {
        if !env.staging(partial).exists() && !env.staging(orphan).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(!env.staging(partial).exists() && !env.staging(orphan).exists());
    assert!(!env.has_snapshot(partial));
    assert!(env.vault(ready.id).exists() && env.has_snapshot(ready.id));
    for dir in &foreign {
        assert!(dir.join("pages/a.pg").exists(), "{} is gone", dir.display());
    }
    let status = |id| {
        let backups = env.list();
        async move {
            backups
                .await
                .into_iter()
                .find(|b| b.id == id)
                .unwrap()
                .status
        }
    };
    assert_eq!(status(partial).await, BackupStatus::Failed);
    assert_eq!(status(complete).await, BackupStatus::Ready);
    assert!(env.vault(complete).exists());
    assert_eq!(status(renamed).await, BackupStatus::Ready);
    assert!(env.vault(renamed).join("pages/a.pg").exists());
    assert!(!env.staging(renamed).exists());
    assert_eq!(status(ready.id).await, BackupStatus::Ready);
}

#[tokio::test]
async fn maintenance_takes_the_scheduled_backup() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    env.uploads.add_permits(1);
    for _ in 0..2 {
        env.maintain().await.unwrap();
        env.run_ended().await;
    }
    let backups = env.list().await;
    assert_eq!(backups.len(), 1, "the second run finds nothing due");
    assert_eq!(backups[0].status, BackupStatus::Ready);
    assert!(backups[0].name.starts_with("daily-"));
}

#[tokio::test]
async fn a_slow_upload_does_not_hold_up_other_projects() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    let second = env.second_project().await;
    env.maintain().await.unwrap();
    let input = json!({ "projectId": second.project.id });
    let out: ListBackupsOutput = env.client.call("backups.list", &input).await.unwrap();
    assert_eq!(out.backups.len(), 1);
    assert_eq!(out.backups[0].status, BackupStatus::Ready);

    // The next run does not start a second one next to the upload.
    env.upload_started().await;
    env.maintain().await.unwrap();
    let backups = env.list().await;
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0].status, BackupStatus::Running);
    env.uploads.add_permits(1);
    env.run_ended().await;
    assert_eq!(env.list().await[0].status, BackupStatus::Ready);
}

/// The first project's backup fails, and its alert hangs while the second project waits.
#[tokio::test]
async fn a_scheduled_backup_that_is_no_longer_due_is_not_taken() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    let second = env.second_project().await;
    sqlx::query("UPDATE backup_policies SET s3_enabled = false")
        .execute(&env.state.db)
        .await
        .unwrap();
    let vaults = env.vault(Uuid::nil()).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(vaults.parent().unwrap()).unwrap();
    std::fs::write(&vaults, "not a folder").unwrap();
    env.remote.hold_alerts.store(true, Ordering::SeqCst);
    let job = env.maintain();
    for _ in 0..500 {
        if !env.remote.alerts.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let alerts = env.remote.alerts.lock().unwrap().clone();
    assert!(alerts[0].contains("backup.scheduled_failed"), "{alerts:?}");
    sqlx::query(
        "INSERT INTO backups (id, project_id, branch_id, branch_slug, name, kind, status,
                              storage_backend, archive_path, created_at)
         VALUES ($1, $2, $3, 'main', 'x', 'scheduled', 'ready', 'local', 'x', $4)",
    )
    .bind(Uuid::now_v7())
    .bind(second.project.id)
    .bind(second.root_branch.id)
    .bind(chrono::Utc::now())
    .execute(&env.state.db)
    .await
    .unwrap();
    env.uploads.add_permits(1);
    job.await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM backups WHERE project_id = $1")
        .bind(second.project.id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn shutdown_raises_no_alert_about_scheduled_backups() {
    let env = Env::new(Duration::from_secs(20), Duration::from_secs(30)).await;
    env.second_project().await;
    let job = env.maintain();
    env.upload_started().await;
    env.state.kvistdb.shutdown_all().await;
    env.uploads.add_permits(1);
    job.await.unwrap();
    env.run_ended().await;
    let alerts = env.remote.alerts.lock().unwrap().clone();
    assert!(alerts.is_empty(), "{alerts:?}");
}
