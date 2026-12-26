//! Backups while the disk, S3 or the database under them misbehave.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;

mod common;
use common::{Server, Target, within};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    Status(u16),
    /// Do what was asked, but answer that it failed.
    DoneButFails,
    /// Send half of what was announced, and hang up.
    HalfABody,
    Empty,
    FlippedBit,
    /// Text where the archive should be.
    NoArchive,
    /// A valid archive, but of another backup.
    OtherBackup,
}

#[derive(Default)]
struct Bucket {
    objects: BTreeMap<String, Vec<u8>>,
    on_put: Option<Fault>,
    on_get: Option<Fault>,
    on_delete: Option<Fault>,
    downloads: usize,
    /// The next upload or download says so on the first one, and then waits for the second one.
    pause: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[derive(Clone, Default)]
struct S3(Arc<Mutex<Bucket>>);

impl S3 {
    async fn start() -> (String, Self) {
        async fn read(State(s3): State<S3>, Path((_, key)): Path<(String, String)>) -> Response {
            s3.pause().await;
            s3.with(|b| b.get(&key))
        }
        async fn write(
            State(s3): State<S3>,
            Path((_, key)): Path<(String, String)>,
            body: Bytes,
        ) -> Response {
            s3.pause().await;
            s3.with(|b| {
                let fault = b.on_put;
                if matches!(fault, None | Some(Fault::DoneButFails)) {
                    b.objects.insert(key, body.to_vec());
                }
                answer(fault, StatusCode::OK)
            })
        }
        async fn remove(State(s3): State<S3>, Path((_, key)): Path<(String, String)>) -> Response {
            s3.with(|b| {
                let fault = b.on_delete;
                if matches!(fault, None | Some(Fault::DoneButFails)) {
                    b.objects.remove(&key);
                }
                answer(fault, StatusCode::NO_CONTENT)
            })
        }
        let s3 = Self::default();
        let routes = get(read).put(write).delete(remove);
        let app = Router::new()
            .route("/{bucket}/{*key}", routes)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(s3.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, s3)
    }

    fn with<T>(&self, f: impl FnOnce(&mut Bucket) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    async fn pause(&self) {
        if let Some((arrived, go_on)) = self.with(|b| b.pause.take()) {
            arrived.notify_one();
            go_on.notified().await;
        }
    }

    /// Run `f` while `request` waits for S3.
    async fn meanwhile<T>(&self, request: impl Future<Output = T>, f: impl Future) -> T {
        let (arrived, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        self.with(|b| b.pause = Some((arrived.clone(), go_on.clone())));
        let then = async {
            within(20, "request to S3", arrived.notified()).await;
            f.await;
            go_on.notify_one();
        };
        tokio::join!(request, then).0
    }

    fn keys(&self) -> usize {
        self.with(|b| b.objects.len())
    }
}

impl Bucket {
    fn get(&mut self, key: &str) -> Response {
        self.downloads += 1;
        let Some(object) = self.objects.get(key) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut object = object.clone();
        match self.on_get {
            None => {}
            Some(Fault::HalfABody) => {
                let half = Bytes::copy_from_slice(&object[..object.len() / 2]);
                let cut = std::io::Error::other("connection lost");
                let body = futures_util::stream::iter([Ok(half), Err(cut)]);
                return Response::builder()
                    .header("content-length", object.len())
                    .body(Body::from_stream(body))
                    .unwrap();
            }
            Some(Fault::Empty) => object.clear(),
            Some(Fault::FlippedBit) => {
                let middle = object.len() / 2;
                object[middle] ^= 1;
            }
            Some(Fault::NoArchive) => object = b"<html>Service unavailable</html>".to_vec(),
            Some(Fault::OtherBackup) => {
                let mut others = self.objects.iter().filter(|(k, _)| *k != key);
                object = others.next().unwrap().1.clone();
            }
            fault => return answer(fault, StatusCode::OK),
        }
        object.into_response()
    }
}

fn answer(fault: Option<Fault>, ok: StatusCode) -> Response {
    match fault {
        None => ok.into_response(),
        Some(Fault::Status(code)) => StatusCode::from_u16(code).unwrap().into_response(),
        Some(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The same job as the cron one of the server.
#[derive(Serialize, Deserialize)]
struct Maintenance;

impl northstack::Job for Maintenance {
    const KIND: &'static str = "backups.maintenance";
}

/// Run all jobs that wait, also those that wait to be tried again.
async fn run_jobs(srv: &Server) {
    sqlx::query("UPDATE northstack_jobs SET run_at = '2000-01-01T00:00:00.000+00:00' WHERE status = 'queued'")
        .execute(&*srv.db)
        .await
        .unwrap();
    server::build()
        .jobs_ref()
        .run_pending(&srv.db, srv.state.clone())
        .await
        .unwrap();
}

async fn maintain(srv: &Server) {
    northstack::jobs::enqueue(&*srv.db, &Maintenance)
        .await
        .unwrap();
    run_jobs(srv).await;
}

/// A server and a project whose backups go to S3.
async fn setup() -> (Server, Target, S3) {
    setup_with(Duration::from_secs(20)).await
}

async fn setup_with(backup_wait: Duration) -> (Server, Target, S3) {
    let (url, s3) = S3::start().await;
    let srv = Server::start_with(|c| {
        c.backup_wait = backup_wait;
        c.s3_access_key_id = Some("key".into());
        c.s3_secret_access_key = Some("secret".into());
    })
    .await;
    let main = srv.project("Alpha").await;
    srv.call(
        "branches.setProtected",
        json!({ "id": main.id, "protected": false }),
    )
    .await;
    set_policy(
        &srv,
        &main,
        json!({ "s3Enabled": true, "s3Endpoint": url, "s3Bucket": "kvist", "s3Region": "auto" }),
    )
    .await;
    (srv, main, s3)
}

/// No scheduled backups, unless `more` says otherwise.
async fn set_policy(srv: &Server, of: &Target, more: Value) {
    let mut input = json!({
        "projectId": of.project_id, "pitrRetentionHours": 168, "backupRetentionDays": 30,
        "scheduleIntervalHours": 0,
    });
    let fields = input.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    srv.call("backups.updatePolicy", input).await;
}

async fn backup(srv: &Server, of: &Target) -> String {
    let input = json!({ "projectId": of.project_id, "branchId": of.id });
    let out = srv.call("backups.create", input).await;
    out["backup"]["id"].as_str().unwrap().to_string()
}

async fn expire_backups(srv: &Server) {
    sqlx::query("UPDATE backups SET expires_at = '2000-01-01T00:00:00+00:00' WHERE pinned = false")
        .execute(&*srv.db)
        .await
        .unwrap();
}

async fn text(srv: &Server, branch: &Target, sql: &str) -> String {
    let input = json!({ "branchId": branch.id, "sql": sql, "confirmProtectedWrite": true });
    let out = srv.call("explorer.runSql", input).await;
    let rows = out["result"]["rows"].as_array().unwrap();
    let rows = rows.iter().map(|row| {
        let cells = row.as_array().unwrap().iter();
        let cells = cells.map(|c| c.as_str().unwrap_or("null"));
        cells.collect::<Vec<_>>().join(" ")
    });
    rows.collect::<Vec<_>>().join(", ")
}

fn vault(srv: &Server, of: &Target, backup: &str) -> PathBuf {
    let kvistdb = &srv.state.kvistdb;
    kvistdb.backup_vault_dir(&of.project_id.to_string(), backup)
}

/// As if the disk was lost and only S3 still has the backup.
fn lose_local_copy(srv: &Server, of: &Target, backup: &str) {
    std::fs::remove_dir_all(vault(srv, of, backup)).unwrap();
    let store = srv
        .state
        .kvistdb
        .get_or_open_store(&of.project_id.to_string());
    let _ = store.unwrap().delete_snapshot(&format!("_bk_{backup}"));
}

/// Flip a bit in one of the files of a backup.
fn damage_local_copy(srv: &Server, of: &Target, backup: &str) {
    let mut dirs = vec![vault(srv, of, backup)];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_none_or(|e| e != "json") {
                let mut bytes = std::fs::read(&path).unwrap();
                bytes[0] ^= 1;
                return std::fs::write(path, bytes).unwrap();
            }
        }
    }
    panic!("no file to damage");
}

#[tokio::test]
async fn an_object_that_s3_does_not_delete_is_deleted_later() {
    let (srv, main, s3) = setup().await;
    for way in ["by hand", "retention", "failed upload", "project"] {
        if way == "failed upload" {
            // The object arrives, but the answer does not.
            s3.with(|b| b.on_put = Some(Fault::DoneButFails));
        }
        s3.with(|b| b.on_delete = Some(Fault::Status(503)));
        let project = json!({ "projectId": main.project_id });
        match way {
            "failed upload" => {
                srv.error("backups.create", project).await;
                s3.with(|b| b.on_put = None);
            }
            "by hand" => {
                let id = backup(&srv, &main).await;
                srv.call("backups.delete", json!({ "id": id })).await;
            }
            "retention" => {
                backup(&srv, &main).await;
                expire_backups(&srv).await;
                maintain(&srv).await;
                let left = srv.call("backups.list", project).await;
                assert_eq!(left["backups"], json!([]), "{way}");
            }
            _ => {
                backup(&srv, &main).await;
                let input = json!({ "id": main.project_id });
                srv.call("projects.delete", input).await;
                // The files are deleted after the answer.
                srv.settle(way).await;
            }
        }
        assert_eq!(s3.keys(), 1, "{way}: S3 is down");
        run_jobs(&srv).await;
        assert_eq!(s3.keys(), 1, "{way}: S3 is still down");
        s3.with(|b| b.on_delete = None);
        within(20, way, async {
            while s3.keys() > 0 {
                run_jobs(&srv).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
}

/// Either both the row and the object go, or none of them.
#[tokio::test]
async fn a_backup_stays_if_its_object_cannot_be_queued_for_deletion() {
    let (srv, main, s3) = setup().await;
    let id = backup(&srv, &main).await;
    let run = async |sql: &'static str| sqlx::query(sql).execute(&*srv.db).await.unwrap();
    run("CREATE TRIGGER no_deletes BEFORE INSERT ON northstack_jobs
         WHEN NEW.kind = 'backups.delete_s3_object' BEGIN SELECT RAISE(ABORT, 'disk full'); END")
    .await;
    srv.error("backups.delete", json!({ "id": id })).await;
    srv.error("projects.delete", json!({ "id": main.project_id }))
        .await;
    expire_backups(&srv).await;
    maintain(&srv).await;
    let project = json!({ "projectId": main.project_id });
    let left = srv.call("backups.list", project.clone()).await;
    assert_eq!(left["backups"][0]["id"], json!(id));
    assert_eq!(s3.keys(), 1);

    run("DROP TRIGGER no_deletes").await;
    run_jobs(&srv).await;
    maintain(&srv).await;
    let left = srv.call("backups.list", project).await;
    assert_eq!(left["backups"], json!([]));
    assert_eq!(s3.keys(), 0);
}

#[tokio::test]
async fn changes_during_an_upload_or_download_count() {
    let (srv, main, s3) = setup().await;
    let id = s3
        .meanwhile(
            backup(&srv, &main),
            set_policy(&srv, &main, json!({ "backupRetentionDays": 0 })),
        )
        .await;
    let project = json!({ "projectId": main.project_id });
    let made = srv.call("backups.list", project).await;
    assert_eq!(made["backups"][0]["expiresAt"], Value::Null);

    lose_local_copy(&srv, &main, &id);
    let input = json!({ "backupId": id, "mode": "new_branch", "newBranchName": "late" });
    let err = s3
        .meanwhile(srv.error("backups.recoverFromBackup", input), async {
            let err = srv.error("backups.delete", json!({ "id": id })).await;
            assert!(err.contains("being checked or restored"), "{err}");
            // But the whole project can go.
            let input = json!({ "id": main.project_id });
            srv.call("projects.delete", input).await;
        })
        .await;
    assert!(err.contains("not found"), "{err}");
    assert!(!vault(&srv, &main, &id).exists());
    srv.settle("a project deleted during a download").await;
}

const SCHEMA: &str = "
    CREATE TYPE mood AS ENUM ('ok', 'bad');
    CREATE SEQUENCE tickets START 100;
    CREATE TABLE t (
        id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
        m mood NOT NULL DEFAULT 'ok',
        ticket INT NOT NULL DEFAULT nextval('tickets') UNIQUE,
        twice INT GENERATED ALWAYS AS (ticket * 2) STORED,
        words tsvector,
        CHECK (ticket >= 100)
    );
    CREATE INDEX t_words ON t USING gin (words);
    INSERT INTO t (m, words) VALUES ('ok', to_tsvector('simple', 'one')), ('bad', to_tsvector('simple', 'two'));
";
const ROWS: &str = "SELECT id, m, ticket, twice FROM t ORDER BY id";

/// The data is there, and so is all that makes new data right.
async fn check_restored(srv: &Server, branch: &Target, what: &str) {
    let rows = text(srv, branch, ROWS).await;
    assert_eq!(rows, "1 ok 100 200, 2 bad 101 202", "{what}");
    let found = "SELECT id FROM t WHERE words @@ to_tsquery('simple', 'two')";
    assert_eq!(text(srv, branch, found).await, "2", "{what}");
    let added = "INSERT INTO t (m) VALUES ('bad') RETURNING id, ticket, twice";
    assert_eq!(text(srv, branch, added).await, "3 102 204", "{what}");
    for wrong in [
        "INSERT INTO t (m) VALUES ('great')",
        "INSERT INTO t (ticket) VALUES (100)",
        "INSERT INTO t (ticket) VALUES (1)",
    ] {
        let input = json!({ "branchId": branch.id, "sql": wrong, "confirmProtectedWrite": true });
        let out = srv.try_call("explorer.runSql", input).await;
        assert!(out.is_err(), "{what}: {wrong}");
    }
}

#[tokio::test]
async fn bad_downloads_change_nothing() {
    let (srv, main, s3) = setup().await;
    let empty = backup(&srv, &main).await;
    text(&srv, &main, SCHEMA).await;
    let saved = backup(&srv, &main).await;
    text(&srv, &main, "DELETE FROM t; CREATE TABLE later (id INT)").await;
    lose_local_copy(&srv, &main, &saved);
    let before = srv.disagreements().await;
    let files = || std::fs::read_dir(vault(&srv, &main, &empty).parent().unwrap()).unwrap();

    let new = json!({ "backupId": saved, "mode": "new_branch", "newBranchName": "back" });
    let in_place = json!({ "backupId": saved, "mode": "restore_in_place" });
    let statuses = [400, 403, 404, 429, 500, 503].map(Fault::Status);
    let bodies = [
        Fault::HalfABody,
        Fault::Empty,
        Fault::FlippedBit,
        Fault::NoArchive,
        Fault::OtherBackup,
    ];
    for fault in statuses.into_iter().chain(bodies) {
        s3.with(|b| b.on_get = Some(fault));
        for input in [&new, &in_place] {
            let recover = srv.error("backups.recoverFromBackup", input.clone());
            within(10, "a recovery", recover).await;
        }
        let checked = srv.try_call("backups.verify", json!({ "id": saved })).await;
        assert!(
            checked.is_err() || checked.unwrap()["valid"] == false,
            "{fault:?}"
        );
        assert_eq!(srv.disagreements().await, before, "{fault:?}");
        assert_eq!(files().count(), 1, "{fault:?} left files");
        assert_eq!(text(&srv, &main, "SELECT count(*) FROM later").await, "0");
    }

    s3.with(|b| b.on_get = None);
    let out = srv.call("backups.recoverFromBackup", new).await;
    let mut back = main.clone();
    back.id = out["branch"]["branch"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    check_restored(&srv, &back, "a new branch").await;
    srv.call("backups.recoverFromBackup", in_place).await;
    check_restored(&srv, &main, "in place").await;
}

#[tokio::test]
async fn a_large_backup_comes_back_from_s3_as_it_was() {
    let (srv, main, s3) = setup().await;
    let db = main.connect().await;
    let table =
        "CREATE TABLE big (id INT PRIMARY KEY, n INT, v TEXT); CREATE INDEX big_n ON big (n)";
    db.batch_execute(table).await.unwrap();
    for part in 0..20 {
        let text = format!("{part}-").repeat(400);
        let (from, to) = (part * 1000 + 1, (part + 1) * 1000);
        let fill = format!(
            "INSERT INTO big SELECT i, 50000 - i, i || '{text}' || i
             FROM generate_series({from}, {to}) AS i"
        );
        db.batch_execute(&fill).await.unwrap();
    }
    let all = async || {
        let sql = "SELECT id, n, v FROM big ORDER BY id";
        let rows = main.connect().await.query(sql, &[]).await.unwrap();
        let rows = rows.into_iter().map(|r| (r.get(0), r.get(1), r.get(2)));
        rows.collect::<Vec<(i32, i32, String)>>()
    };
    let before = all().await;
    assert_eq!(before.len(), 20_000);
    let id = backup(&srv, &main).await;
    let pack = vault(&srv, &main, &id).join("data.pack");
    assert!(std::fs::metadata(pack).unwrap().len() > 20_000_000);

    let change = "DELETE FROM big WHERE id % 3 = 0; UPDATE big SET v = 'x' WHERE id % 3 = 1";
    db.batch_execute(change).await.unwrap();
    lose_local_copy(&srv, &main, &id);
    let input = json!({ "backupId": id, "mode": "restore_in_place" });
    srv.call("backups.recoverFromBackup", input).await;
    assert_eq!(s3.with(|b| b.downloads), 1);
    assert!(all().await == before, "the restored rows differ");
    let found = text(&srv, &main, "SELECT id FROM big WHERE n = 47000").await;
    assert_eq!(found, "3000");
}

/// Verify again for as long as the answer is that it still goes on.
async fn at_the_end(srv: &Server, rpc: &str, input: &Value) -> Result<Value, String> {
    within(60, "a long call", async {
        loop {
            match srv.try_call(rpc, input.clone()).await {
                Err(err) if err.message.contains("still being checked") => {}
                res => return res.map_err(|err| err.message),
            }
        }
    })
    .await
}

/// The answer comes in time, and the next request gets what the first one started.
#[tokio::test]
async fn a_long_download_goes_on_in_the_background() {
    let (srv, main, s3) = setup_with(Duration::from_secs(2)).await;
    text(&srv, &main, SCHEMA).await;
    // A slow machine needs longer than the 2 s, also for the row. So only the list counts.
    let project = json!({ "projectId": main.project_id });
    let _ = srv.try_call("backups.create", project.clone()).await;
    let id = within(60, "the backup", async {
        loop {
            let list = srv.call("backups.list", project.clone()).await;
            let made = &list["backups"][0];
            if made["status"] == "ready" && !srv.state.backups.is_running(main.project_id) {
                return made["id"].as_str().unwrap().to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    text(&srv, &main, "DELETE FROM t").await;
    lose_local_copy(&srv, &main, &id);
    let hold = || {
        let go_on = Arc::new(Notify::new());
        s3.with(|b| b.pause = Some((Arc::default(), go_on.clone())));
        go_on
    };

    let input = json!({ "backupId": id, "mode": "restore_in_place" });
    let go_on = hold();
    let mut started = Value::Null;
    for _ in 0..2 {
        let restore = srv.call("backups.recoverFromBackup", input.clone());
        let out = within(10, "an answer", restore).await;
        assert_eq!(out["status"], "running", "{out}");
        started = out["restore"]["id"].clone();
        assert_eq!(text(&srv, &main, "SELECT count(*) FROM t").await, "0");
    }
    go_on.notify_one();
    within(60, "a restore", async {
        loop {
            let input = json!({ "id": started });
            let now = srv.call("backups.getRestore", input).await;
            match now["status"].as_str() {
                Some("running") => tokio::time::sleep(Duration::from_millis(20)).await,
                status => return assert_eq!(status, Some("done"), "{now}"),
            }
        }
    })
    .await;
    check_restored(&srv, &main, "after a long download").await;
    assert_eq!(s3.with(|b| b.downloads), 1);

    lose_local_copy(&srv, &main, &id);
    let input = json!({ "id": id });
    let go_on = hold();
    s3.with(|b| b.on_get = Some(Fault::FlippedBit));
    let err = srv.error("backups.verify", input.clone()).await;
    assert!(err.contains("still being checked"), "{err}");
    go_on.notify_one();
    let res = at_the_end(&srv, "backups.verify", &input).await;
    assert!(res.is_err(), "{res:?}");
    s3.with(|b| b.on_get = None);
    let checked = at_the_end(&srv, "backups.verify", &input).await;
    assert_eq!(checked.unwrap()["valid"], true);
}

#[tokio::test]
async fn a_damaged_copy_on_disk_is_replaced_by_the_one_in_s3() {
    let (srv, main, s3) = setup().await;
    text(&srv, &main, SCHEMA).await;
    let id = backup(&srv, &main).await;
    damage_local_copy(&srv, &main, &id);
    let path = vault(&srv, &main, &id);
    let damaged = || kvist_db::sha256_path(&path);
    let before = damaged().await.unwrap();

    let recover =
        |name: &str| json!({ "backupId": id, "mode": "new_branch", "newBranchName": name });
    for fault in [Fault::Status(503), Fault::Status(404), Fault::FlippedBit] {
        s3.with(|b| b.on_get = Some(fault));
        srv.error("backups.recoverFromBackup", recover("back"))
            .await;
        // It may still be of use to somebody.
        assert_eq!(damaged().await.unwrap(), before, "{fault:?}");
        srv.settle("a failed recovery").await;
    }
    s3.with(|b| b.on_get = None);
    let verified = srv.call("backups.verify", json!({ "id": id })).await;
    assert_eq!(verified["valid"], true, "there is a good copy");
    let tries = ["one", "two", "three"].map(|n| srv.call("backups.recoverFromBackup", recover(n)));
    for out in futures_util::future::join_all(tries).await {
        let mut back = main.clone();
        back.id = out["branch"]["branch"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        check_restored(&srv, &back, "a new branch").await;
    }
    assert_ne!(damaged().await.unwrap(), before, "it is repaired");
    srv.settle("a repair").await;
}

#[tokio::test]
async fn a_longer_retention_also_keeps_the_backups_that_exist() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let project = json!({ "projectId": main.project_id });
    set_policy(&srv, &main, json!({ "backupRetentionDays": 1 })).await;
    let id = backup(&srv, &main).await;
    let days_ago = |days: i64| {
        let created = chrono::Utc::now() - chrono::Duration::days(days);
        let expires = created + chrono::Duration::days(1);
        sqlx::query("UPDATE backups SET created_at = $1, expires_at = $2")
            .bind(created)
            .bind(expires)
            .execute(&*srv.db)
    };
    let count = || async {
        maintain(&srv).await;
        let list = srv.call("backups.list", project.clone()).await;
        list["backups"].as_array().unwrap().len()
    };
    days_ago(5).await.unwrap();
    set_policy(&srv, &main, json!({ "backupRetentionDays": 10 })).await;
    assert_eq!(count().await, 1, "10 days");
    days_ago(50).await.unwrap();
    set_policy(&srv, &main, json!({ "backupRetentionDays": 0 })).await;
    assert_eq!(count().await, 1, "forever");

    // Less time is only for new backups: nobody loses one by accident.
    set_policy(&srv, &main, json!({ "backupRetentionDays": 1 })).await;
    assert_eq!(count().await, 1, "still forever");

    // The pin decides again with the policy of now.
    for (pinned, left) in [(true, 1), (false, 0)] {
        let input = json!({ "id": id, "pinned": pinned });
        let out = srv.call("backups.pin", input).await;
        assert_eq!(out["pinned"], pinned);
        assert_eq!(out["expiresAt"].is_null(), pinned);
        assert_eq!(count().await, left, "pinned: {pinned}");
    }
    srv.settle("retention").await;
}

#[tokio::test]
async fn settings_can_be_cleared_again() {
    let (srv, main, _s3) = setup().await;
    let empty = json!({ "s3Enabled": false, "s3Endpoint": "", "s3Bucket": "" });
    set_policy(&srv, &main, empty).await;
    let project = json!({ "projectId": main.project_id });
    let policy = srv.call("backups.getPolicy", project).await;
    assert!(policy["s3Bucket"].is_null() && policy["s3Endpoint"].is_null());

    let dev = srv.branch(&main, "dev").await;
    for at in [json!("2099-01-01T00:00:00Z"), Value::Null] {
        let input = json!({ "id": dev.id, "expiresAt": at });
        srv.call("branches.updateExpiry", input).await;
        let got = srv.call("branches.get", json!({ "id": dev.id })).await;
        let expires = &got["branch"]["expiresAt"];
        assert_eq!(expires.is_null(), at.is_null(), "{expires}");
    }
}
