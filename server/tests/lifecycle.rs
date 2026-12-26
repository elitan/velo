//! Branch lifecycle under races, cancelled requests and live traffic: SQLite, the stores, the route
//! table, the running branches and the disk must always end up agreeing with each other.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use northstack::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod common;
use common::{Server, Target, within};

/// The same job as the cron one of the server.
#[derive(Serialize, Deserialize)]
struct CleanupExpired;

impl northstack::Job for CleanupExpired {
    const KIND: &'static str = "branches.cleanup_expired";
}

async fn sweep(srv: &Server) {
    northstack::jobs::enqueue(&*srv.db, &CleanupExpired)
        .await
        .unwrap();
    server::build()
        .jobs_ref()
        .run_pending(&srv.db, srv.state.clone())
        .await
        .unwrap();
}

async fn slugs(srv: &Server, of: &Target) -> Vec<String> {
    let input = json!({ "projectId": of.project_id });
    let list = srv.call("branches.list", input).await;
    let mut slugs: Vec<String> = (list["branches"].as_array().unwrap().iter())
        .map(|b| b["branch"]["slug"].as_str().unwrap().to_string())
        .collect();
    slugs.sort();
    slugs
}

async fn count(client: &tokio_postgres::Client, table: &str) -> i64 {
    let sql = format!("SELECT count(*) FROM {table}");
    client.query_one(&sql, &[]).await.unwrap().get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_that_are_hung_up_on_leave_nothing_half_done() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let dev = srv.branch(&main, "dev").await;

    // Every step of a request is a chance for the client to go away.
    let mut done = 0;
    for polls in 1..200 {
        let create = json!({ "projectId": main.project_id, "name": format!("b{polls}") });
        done += srv
            .call_then_hang_up("branches.create", create, polls)
            .await as usize;
        if done == 2 {
            break;
        }
    }
    assert_eq!(done, 2, "the loop saw all steps");
    srv.settle("creates").await;

    // Names stay usable.
    for name in slugs(&srv, &main).await {
        if name.starts_with('b') {
            let sql = "SELECT id FROM branches WHERE slug = $1";
            let id: uuid::Uuid = sqlx::query_scalar(sql)
                .bind(&name)
                .fetch_one(&*srv.db)
                .await
                .unwrap();
            srv.call("branches.delete", json!({ "id": id })).await;
        }
    }
    for polls in 1..12 {
        let b = srv.branch(&main, &format!("b{polls}")).await;
        srv.call("snapshots.create", json!({ "branchId": b.id }))
            .await;
        srv.call_then_hang_up("branches.delete", json!({ "id": b.id }), polls)
            .await;
    }
    srv.settle("deletes").await;

    for polls in 1..12 {
        let input = json!({ "branchId": dev.id, "name": format!("s{polls}") });
        srv.call_then_hang_up("snapshots.create", input, polls)
            .await;
    }
    srv.settle("snapshots").await;
    let snapshots = srv
        .call("snapshots.list", json!({ "branchId": dev.id }))
        .await;
    for (i, snap) in snapshots["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        srv.call_then_hang_up("snapshots.delete", json!({ "id": snap["id"] }), i + 1)
            .await;
    }
    srv.settle("snapshot deletes").await;

    for polls in 1..16 {
        let input = json!({ "name": format!("p{polls}") });
        srv.call_then_hang_up("projects.create", input, polls).await;
    }
    srv.settle("project creates").await;
    let projects = srv.call("projects.list", Value::Null).await;
    for (i, p) in projects["projects"].as_array().unwrap().iter().enumerate() {
        let input = json!({ "id": p["project"]["id"] });
        srv.call_then_hang_up("projects.delete", input, i + 1).await;
    }
    srv.settle("project deletes").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backups_that_are_hung_up_on_leave_nothing_half_done() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let project = json!({ "projectId": main.project_id });
    for polls in 1..12 {
        srv.call_then_hang_up("backups.create", project.clone(), polls)
            .await;
    }
    srv.settle("backups").await;
    let kept = srv.call("backups.create", project.clone()).await;
    for polls in 1..12 {
        let input = json!({
            "backupId": kept["backup"]["id"], "mode": "new_branch",
            "newBranchName": format!("r{polls}"),
        });
        srv.call_then_hang_up("backups.recoverFromBackup", input, polls)
            .await;
    }
    srv.settle("recoveries").await;
    let list = srv.call("backups.list", project).await;
    for (i, b) in list["backups"].as_array().unwrap().iter().enumerate() {
        srv.call_then_hang_up("backups.delete", json!({ "id": b["id"] }), i + 1)
            .await;
    }
    srv.settle("backup deletes").await;
}

/// The changes that wait for a branch, as (procedure, input).
async fn changes(srv: &Server, main: &Target, dev: &Target) -> Vec<(&'static str, Value)> {
    let input = json!({ "branchId": dev.id });
    let snapshot = srv.call("snapshots.create", input).await["snapshot"]["id"].clone();
    let project = json!({ "projectId": main.project_id });
    let backup = srv.call("backups.create", project).await["backup"]["id"].clone();
    let now = chrono::Utc::now();
    vec![
        ("branches.reset", json!({ "id": dev.id })),
        ("branches.delete", json!({ "id": dev.id })),
        (
            "branches.merge",
            json!({ "sourceBranchId": main.id, "targetBranchId": dev.id, "strategy": "source" }),
        ),
        (
            "snapshots.rollback",
            json!({ "branchId": dev.id, "snapshotId": snapshot }),
        ),
        (
            "backups.recoverFromBackup",
            json!({ "backupId": backup, "mode": "restore_in_place", "targetBranchId": dev.id }),
        ),
        (
            "backups.recoverPitr",
            json!({
                "projectId": main.project_id, "mode": "restore_in_place",
                "targetBranchId": dev.id, "targetTime": now,
            }),
        ),
    ]
}

/// Someone who was told that a reset timed out goes on writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_gave_up_waiting_changes_nothing() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let dev = srv.branch(&main, "dev").await;
    let mut waiting = changes(&srv, &main, &dev).await;
    waiting.push(("branches.rotatePassword", json!({ "id": dev.id })));
    waiting.push(("projects.delete", json!({ "id": main.project_id })));

    let client = dev.connect().await;
    let busy = srv.state.project_locks.lock(main.project_id).await;
    for (name, input) in waiting {
        let call = srv.try_call(name, input);
        let answer = tokio::time::timeout(Duration::from_millis(50), call).await;
        assert!(answer.is_err(), "{name} did not wait: {answer:?}");
    }
    client
        .batch_execute("CREATE TABLE later (id INT)")
        .await
        .unwrap();
    drop(busy);
    // Whoever still waited would be served before this.
    drop(srv.state.project_locks.lock(main.project_id).await);
    assert_eq!(count(&client, "later").await, 0);
    assert_eq!(count(&dev.connect().await, "later").await, 0);
    srv.settle("giving up").await;
}

/// The branch is protected while the request waits for its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protection_counts_when_the_change_starts() {
    let srv = Arc::new(Server::start().await);
    let main = srv.project("Alpha").await;
    let dev = srv.branch(&main, "dev").await;
    let client = dev.connect().await;
    let waiting = changes(&srv, &main, &dev).await;
    client
        .batch_execute("CREATE TABLE later (id INT)")
        .await
        .unwrap();
    for (name, input) in waiting {
        let protect = "UPDATE branches SET protected = $1 WHERE id = $2";
        let busy = srv.state.project_locks.lock(main.project_id).await;
        let call = {
            let srv = Arc::clone(&srv);
            tokio::spawn(async move { srv.error(name, input).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        let set = async |on: bool| {
            let query = sqlx::query(protect).bind(on).bind(dev.id);
            query.execute(&*srv.db).await.unwrap();
        };
        set(true).await;
        drop(busy);
        let error = within(20, name, call).await.unwrap();
        assert!(error.contains("protected"), "{name}: {error}");
        set(false).await;
    }
    assert_eq!(count(&client, "later").await, 0);
    srv.settle("refused changes").await;
}

/// SQLite can refuse what the store did already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_insert_takes_everything_back() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let project = json!({ "projectId": main.project_id });
    let backup = srv.call("backups.create", project).await["backup"]["id"].clone();
    for (table, column) in [
        ("branches", "slug"),
        ("snapshots", "name"),
        ("backups", "name"),
        ("projects", "slug"),
    ] {
        let sql = format!(
            "CREATE TRIGGER doomed_{table} BEFORE INSERT ON {table} WHEN NEW.{column} = 'doomed'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&*srv.db)
            .await
            .unwrap();
    }
    let now = chrono::Utc::now();
    let calls = [
        (
            "branches.create",
            json!({ "projectId": main.project_id, "name": "doomed" }),
        ),
        (
            "snapshots.create",
            json!({ "branchId": main.id, "name": "doomed" }),
        ),
        (
            "backups.create",
            json!({ "projectId": main.project_id, "name": "doomed" }),
        ),
        (
            "backups.recoverFromBackup",
            json!({ "backupId": backup, "mode": "new_branch", "newBranchName": "doomed" }),
        ),
        (
            "backups.recoverPitr",
            json!({
                "projectId": main.project_id, "mode": "new_branch",
                "newBranchName": "doomed", "targetTime": now,
            }),
        ),
        ("projects.create", json!({ "name": "doomed" })),
    ];
    for (name, input) in &calls {
        srv.error(name, input.clone()).await;
        let wrong = srv.disagreements().await;
        assert!(wrong.is_empty(), "after {name}: {wrong:#?}");
    }
    for table in ["branches", "snapshots", "backups", "projects"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER doomed_{table}")))
            .execute(&*srv.db)
            .await
            .unwrap();
    }
    for (name, input) in calls {
        let out = srv.call(name, input).await;
        // The next one uses the same name.
        if name.starts_with("backups.recover") || name == "branches.create" {
            let id = &out["branch"]["branch"]["id"];
            srv.call("branches.delete", json!({ "id": id })).await;
        }
    }
    srv.settle("trying again").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn racing_creates_and_deletes_of_one_name() {
    let srv = Arc::new(Server::start().await);
    let main = srv.project("Alpha").await;
    for round in 0..8 {
        let created: Vec<_> = within(30, "creating", async {
            let tasks: Vec<_> = (0..6)
                .map(|_| {
                    let (srv, main) = (Arc::clone(&srv), main.clone());
                    tokio::spawn(async move { srv.try_branch(&main, "same").await })
                })
                .collect();
            let mut out = Vec::new();
            for t in tasks {
                out.push(t.await.unwrap());
            }
            out
        })
        .await;
        let mut won = Vec::new();
        for result in created {
            match result {
                Ok(b) => won.push(b),
                Err(e) => assert_eq!(e.code, ErrorCode::Conflict, "round {round}: {e:?}"),
            }
        }
        let [branch] = &won[..] else {
            panic!("round {round}: {} branches with one name", won.len());
        };

        // A child can not appear below a branch that is deleted at the same time.
        let (child, deleted) = tokio::join!(
            srv.try_branch(branch, "child"),
            srv.try_call("branches.delete", json!({ "id": branch.id })),
        );
        match (child, deleted) {
            (Ok(child), Err(e)) => {
                assert_eq!(e.code, ErrorCode::Conflict, "{e:?}");
                srv.call("branches.delete", json!({ "id": child.id })).await;
                srv.call("branches.delete", json!({ "id": branch.id }))
                    .await;
            }
            (Err(e), Ok(_)) => assert_eq!(e.code, ErrorCode::NotFound, "{e:?}"),
            other => panic!("round {round}: {other:?}"),
        }
        srv.settle(&format!("round {round}")).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_project_does_not_come_back() {
    let srv = Arc::new(Server::start().await);
    srv.project("Default").await;
    for round in 0..10 {
        let main = srv.project(&format!("p{round}")).await;
        let dev = srv.branch(&main, "dev").await;
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..3)
            .map(|n| {
                let (srv, stop, main) = (Arc::clone(&srv), Arc::clone(&stop), main.clone());
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        // Lists do not fail because something in them is gone by now.
                        srv.call("branches.list", json!({})).await;
                        srv.call("projects.list", Value::Null).await;
                        let input =
                            json!({ "projectId": main.project_id, "name": format!("n{n}") });
                        for (name, input) in [
                            ("branches.wake", json!({ "id": main.id })),
                            ("branches.create", input),
                            (
                                "branches.commitDag",
                                json!({ "projectId": main.project_id }),
                            ),
                        ] {
                            if let Err(e) = srv.try_call(name, input).await {
                                assert!(
                                    matches!(e.code, ErrorCode::NotFound | ErrorCode::Conflict),
                                    "{name}: {e:?}"
                                );
                            }
                        }
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(5 * round)).await;
        srv.call("projects.delete", json!({ "id": main.project_id }))
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            within(20, "reader", r).await.unwrap();
        }
        assert!(dev.try_connect().await.is_err());
        srv.settle(&format!("round {round}")).await;
    }
    // Nor does one that never was.
    let e = srv
        .error(
            "branches.commitDag",
            json!({ "projectId": uuid::Uuid::now_v7() }),
        )
        .await;
    assert!(e.starts_with("NotFound"), "{e}");
    srv.settle("an unknown project").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_the_default_project_promotes_the_next() {
    let srv = Server::start().await;
    let mut projects = Vec::new();
    for name in ["one", "two", "three", "four"] {
        projects.push(srv.project(name).await);
    }
    let last = projects.pop().unwrap();
    let delete = |p: &Target| srv.call("projects.delete", json!({ "id": p.project_id }));
    tokio::join!(
        delete(&projects[0]),
        delete(&projects[1]),
        delete(&projects[2])
    );
    srv.settle("the deletes").await;
    let routes = &srv.state.routes;
    assert_eq!(routes.default_branch(), Some(last.id.to_string()));
    let route = routes.resolve(Some("main")).unwrap();
    assert_eq!(route.branch_id, last.id.to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_branches_wake_up_everywhere() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let dev = srv.branch(&main, "dev").await;
    let id = json!({ "id": dev.id });
    let sql = json!({ "branchId": dev.id, "sql": "SELECT 1" });
    for pause in ["branches.freeze", "branches.stop"] {
        // Through the proxy, through the dashboard, by name, and by a reset.
        for wake in [
            "connect",
            "explorer.runSql",
            "branches.wake",
            "branches.reset",
        ] {
            srv.call(pause, id.clone()).await;
            assert_ne!(srv.status(&dev).await, "running", "{pause}");
            match wake {
                "connect" => assert!(dev.connect().await.simple_query("SELECT 1").await.is_ok()),
                "explorer.runSql" => drop(srv.call(wake, sql.clone()).await),
                _ => drop(srv.call(wake, id.clone()).await),
            }
            assert_eq!(srv.status(&dev).await, "running", "{pause}, then {wake}");
            srv.settle(&format!("{pause}, then {wake}")).await;
        }
    }

    // Whoever comes last wins, and nothing is left in between.
    for round in 0..15 {
        let (a, b, c) = tokio::join!(
            srv.try_call("branches.stop", id.clone()),
            srv.try_call("branches.wake", id.clone()),
            async {
                if let Ok(client) = dev.try_connect().await {
                    let _ = client.simple_query("SELECT 1").await;
                }
                srv.try_call("branches.freeze", id.clone()).await
            },
        );
        assert!(a.is_ok() && b.is_ok() && c.is_ok(), "{a:?} {b:?} {c:?}");
        srv.settle(&format!("round {round}")).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_branches_are_only_overwritten_on_purpose() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    main.connect()
        .await
        .batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let dev = srv.branch(&main, "dev").await;
    let kept = srv.branch(&main, "kept").await;
    let id = json!({ "id": kept.id });
    let snap = srv
        .call("snapshots.create", json!({ "branchId": dev.id }))
        .await;
    let snap = snap["snapshot"]["id"].clone();
    dev.connect()
        .await
        .batch_execute("INSERT INTO t VALUES (2)")
        .await
        .unwrap();
    let protect = |on: bool| {
        let input = json!({ "id": kept.id, "protected": on });
        srv.call("branches.setProtected", input)
    };
    protect(true).await;

    for target in [&main, &kept] {
        let merge = json!({ "sourceBranchId": dev.id, "targetBranchId": target.id });
        let e = srv.error("branches.merge", merge.clone()).await;
        assert!(e.starts_with("Forbidden") && e.contains("protected"), "{e}");
        assert_eq!(count(&target.connect().await, "t").await, 1);
        let rollback = json!({ "snapshotId": snap, "branchId": target.id });
        assert!(srv.try_call("snapshots.rollback", rollback).await.is_err());
        let gone = srv.try_call("branches.delete", json!({ "id": target.id }));
        assert!(gone.await.is_err());
        let sql = json!({ "branchId": target.id, "sql": "DELETE FROM t" });
        let e = srv.error("explorer.runSql", sql).await;
        assert!(e.starts_with("Forbidden"), "{e}");
    }
    assert!(srv.try_call("branches.reset", id.clone()).await.is_err());

    // A strategy with a typo must not silently mean another one.
    let mut merge = json!({
        "sourceBranchId": dev.id, "targetBranchId": kept.id,
        "confirmProtectedWrite": true, "strategy": "sourc",
    });
    let e = srv.error("branches.merge", merge.clone()).await;
    assert!(e.starts_with("BadRequest"), "{e}");
    merge["strategy"] = json!("abort");
    srv.call("branches.merge", merge).await;
    assert_eq!(count(&kept.connect().await, "t").await, 2);

    // Expired, but protected.
    let past = chrono::Utc::now() - chrono::Duration::hours(1);
    sqlx::query("UPDATE branches SET expires_at = $1 WHERE id = $2")
        .bind(past)
        .bind(kept.id)
        .execute(&*srv.db)
        .await
        .unwrap();
    sweep(&srv).await;
    assert_eq!(slugs(&srv, &main).await, ["dev", "kept", "main"]);
    protect(false).await;
    sweep(&srv).await;
    assert_eq!(slugs(&srv, &main).await, ["dev", "main"]);
    srv.settle("the sweep").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_expiry_sweep_under_traffic() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    main.connect()
        .await
        .batch_execute("CREATE TABLE t (id SERIAL PRIMARY KEY)")
        .await
        .unwrap();
    // A chain that expired as a whole, one that a living child keeps, and two that stay.
    let a = srv.branch(&main, "a").await;
    let b = srv.branch(&a, "b").await;
    let c = srv.branch(&b, "c").await;
    let parent = srv.branch(&main, "parent").await;
    let child = srv.branch(&parent, "child").await;
    let later = srv.branch(&main, "later").await;
    let now = chrono::Utc::now();
    for (branch, minutes) in [(&a, -3), (&b, -2), (&c, -1), (&parent, -1), (&later, 60)] {
        sqlx::query("UPDATE branches SET expires_at = $1 WHERE id = $2")
            .bind(now + chrono::Duration::minutes(minutes))
            .bind(branch.id)
            .execute(&*srv.db)
            .await
            .unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let traffic: Vec<_> = [&main, &a, &c, &child, &later]
        .into_iter()
        .map(|t| {
            let (t, stop) = (t.clone(), Arc::clone(&stop));
            tokio::spawn(async move {
                let mut done = 0;
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(client) = t.try_connect().await {
                        while !stop.load(Ordering::Relaxed)
                            && (client.batch_execute("INSERT INTO t DEFAULT VALUES").await).is_ok()
                        {
                            done += 1;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                done
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    within(20, "sweeps", async {
        tokio::join!(sweep(&srv), sweep(&srv));
    })
    .await;
    assert_eq!(
        slugs(&srv, &main).await,
        ["child", "later", "main", "parent"]
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    stop.store(true, Ordering::Relaxed);
    let mut rows = Vec::new();
    for t in traffic {
        rows.push(within(20, "a client", t).await.unwrap());
    }
    for (t, n) in [(&main, rows[0]), (&child, rows[3]), (&later, rows[4])] {
        assert_eq!(count(&t.connect().await, "t").await, n);
    }
    assert!(a.try_connect().await.is_err());
    srv.settle("the sweep").await;
}

/// A small generator, so that a failing run can be repeated.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_does_not_touch_the_parent_or_siblings() {
    let srv = Arc::new(Server::start().await);
    let main = srv.project("Alpha").await;
    main.connect()
        .await
        .batch_execute(
            "CREATE TABLE t (id INT PRIMARY KEY, who TEXT);
             INSERT INTO t SELECT g, 'main' FROM generate_series(1, 50) g",
        )
        .await
        .unwrap();
    let sibling = srv.branch(&main, "sibling").await;

    let workers: Vec<_> = (1..=4u64)
        .map(|seed| {
            let (srv, main) = (Arc::clone(&srv), main.clone());
            tokio::spawn(async move {
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let mut mine: Vec<Target> = Vec::new();
                for step in 0..30 {
                    // All workers use the same few names.
                    let name = format!("agent-{}", rng.below(4));
                    let at = rng.below(mine.len().max(1) as u64) as usize;
                    let Some(b) = mine.get(at).cloned() else {
                        mine.extend(srv.try_branch(&main, &name).await.ok());
                        continue;
                    };
                    let id = json!({ "id": b.id });
                    let result = match rng.below(11) {
                        0 => srv.try_branch(&main, &name).await.map(|b| mine.push(b)),
                        1 => srv.try_branch(&b, &name).await.map(|b| mine.push(b)),
                        2 => srv.try_call("branches.delete", id).await.map(|_| {
                            mine.remove(at);
                        }),
                        3 => srv.try_call("branches.reset", id).await.map(drop),
                        4 => srv.try_call("branches.stop", id).await.map(drop),
                        5 => srv.try_call("branches.wake", id).await.map(drop),
                        6 => srv.try_call("branches.freeze", id).await.map(drop),
                        7 => {
                            let got = srv.try_call("branches.rotatePassword", id).await;
                            got.map(|out| {
                                let uri = &out["branch"]["connection"]["uri"];
                                mine[at].uri = uri.as_str().unwrap().to_string();
                            })
                        }
                        8 => {
                            let to = &mine[rng.below(mine.len() as u64) as usize];
                            let input = json!({
                                "sourceBranchId": b.id, "targetBranchId": to.id,
                                "strategy": "source",
                            });
                            match srv.try_call("branches.merge", input).await {
                                // Merging into itself.
                                Err(e) if e.code == ErrorCode::BadRequest => Ok(()),
                                other => other.map(drop),
                            }
                        }
                        9 => {
                            let input = json!({ "branchId": b.id });
                            srv.try_call("snapshots.create", input).await.map(drop)
                        }
                        _ => {
                            if let Ok(client) = b.try_connect().await {
                                let sql = format!(
                                    "UPDATE t SET who = 'w{seed}' WHERE id <= {step};
                                     INSERT INTO t VALUES ({}, 'new') ON CONFLICT DO NOTHING",
                                    1_000 * seed + step
                                );
                                let _ = client.batch_execute(&sql).await;
                            }
                            Ok(())
                        }
                    };
                    // Someone else can be faster, but nothing breaks.
                    if let Err(e) = result {
                        assert!(
                            matches!(e.code, ErrorCode::NotFound | ErrorCode::Conflict),
                            "worker {seed}, step {step}: {e:?}"
                        );
                    }
                }
            })
        })
        .collect();
    let client = main.connect().await;
    let on_sibling = sibling.connect().await;
    let clean = "SELECT count(*) FROM t WHERE who = 'main'";
    for w in workers {
        while !w.is_finished() {
            for c in [&client, &on_sibling] {
                let n: i64 = c.query_one(clean, &[]).await.unwrap().get(0);
                assert_eq!((n, count(c, "t").await), (50, 50));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        within(30, "a worker", w).await.unwrap();
    }
    srv.settle("the chaos").await;

    // Everything can be cleaned up again.
    for round in 0.. {
        assert!(round < 50, "some branches can not be deleted");
        let list = srv
            .call("branches.list", json!({ "projectId": main.project_id }))
            .await;
        let mut left = 0;
        for b in list["branches"].as_array().unwrap() {
            let slug = b["branch"]["slug"].as_str().unwrap();
            if slug.starts_with("agent-") {
                left += 1;
                let input = json!({ "id": b["branch"]["id"] });
                let _ = srv.try_call("branches.delete", input).await;
            }
        }
        if left == 0 {
            break;
        }
    }
    assert_eq!(slugs(&srv, &main).await, ["main", "sibling"]);
    srv.settle("cleaning up").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_writes_never_find_the_database_busy() {
    let srv = Arc::new(Server::start().await);
    let main = srv.project("Alpha").await;
    let dev = srv.branch(&main, "dev").await;
    let tasks: Vec<_> = (0..40)
        .map(|n| {
            let (srv, dev, main) = (Arc::clone(&srv), dev.clone(), main.clone());
            tokio::spawn(async move {
                let project = json!({ "projectId": main.project_id });
                let (name, input) = match n % 5 {
                    0 => (
                        "apiKeys.create",
                        json!({ "name": format!("k{n}"), "projectId": main.project_id }),
                    ),
                    1 => ("branches.rotatePassword", json!({ "id": dev.id })),
                    2 => ("projects.create", json!({ "name": format!("p{n}") })),
                    3 => ("backups.getPolicy", project),
                    _ => (
                        "branches.setProtected",
                        json!({ "id": dev.id, "protected": n % 2 == 0 }),
                    ),
                };
                srv.call(name, input).await
            })
        })
        .collect();
    for t in tasks {
        within(30, "a write", t).await.unwrap();
    }
    let version: i64 = sqlx::query_scalar("SELECT password_version FROM branches WHERE id = $1")
        .bind(dev.id)
        .fetch_one(&*srv.db)
        .await
        .unwrap();
    assert_eq!(version, 9, "no rotation is lost");
    let keys = srv.call("apiKeys.list", Value::Null).await;
    assert_eq!(keys["keys"].as_array().unwrap().len(), 8);
    srv.settle("the writes").await;
}

/// Two first requests at once both want to create the default policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_backup_policy_is_created_once() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let input = json!({ "projectId": main.project_id });
    for _ in 0..10 {
        sqlx::query("DELETE FROM backup_policies")
            .execute(&*srv.db)
            .await
            .unwrap();
        let get = || srv.call("backups.getPolicy", input.clone());
        let (a, b, c) = tokio::join!(get(), get(), get());
        assert!(a == b && b == c);
    }
    let unknown = json!({ "projectId": uuid::Uuid::now_v7() });
    let e = srv.error("backups.getPolicy", unknown).await;
    assert!(e.starts_with("NotFound"), "{e}");
}

async fn v(client: &tokio_postgres::Client) -> String {
    let row = client.query_one("SELECT v FROM t", &[]).await.unwrap();
    row.get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merges_resets_and_rollbacks_at_the_edges() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let on_main = main.connect().await;
    on_main
        .batch_execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a')")
        .await
        .unwrap();
    let dev = srv.branch(&main, "dev").await;
    let child = srv.branch(&dev, "child").await;
    let merge = |from: &Target, to: &Target, strategy: &str| {
        let input = json!({
            "sourceBranchId": from.id, "targetBranchId": to.id,
            "strategy": strategy, "confirmProtectedWrite": true,
        });
        srv.try_call("branches.merge", input)
    };

    // Nothing to merge, twice.
    for _ in 0..2 {
        let out = merge(&dev, &main, "abort").await.unwrap();
        assert_eq!(out["applied"], 0);
    }
    assert!(merge(&dev, &dev, "abort").await.is_err());

    // The same column with two types, and the same row with two values.
    let on_dev = dev.connect().await;
    on_dev
        .batch_execute("ALTER TABLE t ADD COLUMN n INT; UPDATE t SET v = 'dev'")
        .await
        .unwrap();
    on_main
        .batch_execute("ALTER TABLE t ADD COLUMN n TEXT; UPDATE t SET v = 'main'")
        .await
        .unwrap();
    let e = merge(&dev, &main, "abort").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{e:?}");
    assert_eq!(v(&on_main).await, "main", "a failed merge changes nothing");

    // A reset with a child: the child keeps its data, also after its parent changed again.
    let snap = srv
        .call("snapshots.create", json!({ "branchId": dev.id }))
        .await;
    srv.call("branches.reset", json!({ "id": dev.id })).await;
    assert_eq!(v(&dev.connect().await).await, "main");
    let on_child = child.connect().await;
    assert_eq!(v(&on_child).await, "a");
    on_child
        .batch_execute("INSERT INTO t VALUES (2, 'child')")
        .await
        .unwrap();
    merge(&child, &dev, "abort").await.unwrap();
    assert_eq!(count(&dev.connect().await, "t").await, 2);

    // Back to a snapshot after the table was dropped.
    let on_dev = dev.connect().await;
    on_dev
        .batch_execute("DROP TABLE t; CREATE TABLE other (id INT)")
        .await
        .unwrap();
    let rollback = json!({ "snapshotId": snap["snapshot"]["id"], "branchId": dev.id });
    srv.call("snapshots.rollback", rollback).await;
    let on_dev = dev.connect().await;
    assert_eq!(v(&on_dev).await, "dev");
    assert!(on_dev.simple_query("SELECT * FROM other").await.is_err());
    assert_eq!(count(&on_child, "t").await, 2);
    assert_eq!(v(&on_main).await, "main");
    srv.settle("the merges").await;
}
