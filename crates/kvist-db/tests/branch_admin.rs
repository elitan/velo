//! End-to-end tests of the `kvistdb` binary: branch commands and per-branch passwords.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use kvist_db::admin::{BranchCommand, BranchEntry, CommitEntry, send_command};
use tokio_postgres::{AsyncMessage, Client, NoTls};

const BIN: &str = env!("CARGO_BIN_EXE_kvistdb");

struct Server {
    child: Child,
    dir: PathBuf,
}

impl Server {
    fn start(name: &str, extra: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("kv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self {
            child: spawn(&dir, extra),
            dir,
        }
    }

    fn restart_after_kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.child = spawn(&self.dir, &[]);
    }

    fn try_branch(&self, args: &[&str]) -> Output {
        branch(&self.dir, args)
    }

    fn branch(&self, args: &[&str]) -> String {
        let out = self.try_branch(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn branch(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("branch")
        .args(args)
        .arg("--data-dir")
        .arg(dir)
        .output()
        .unwrap()
}

fn spawn(dir: &Path, extra: &[&str]) -> Child {
    let mut child = Command::new(BIN)
        .args(["--listen", "127.0.0.1:0", "--data-dir"])
        .arg(dir)
        .args(extra)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !branch(dir, &["list"]).status.success() {
        assert!(child.try_wait().unwrap().is_none(), "kvistdb exited");
        assert!(Instant::now() < deadline, "kvistdb did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

async fn connect(url: &str) -> Result<Client, tokio_postgres::Error> {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(conn);
    Ok(client)
}

async fn count(client: &Client) -> i64 {
    let row = client.query_one("SELECT COUNT(*) FROM t", &[]).await;
    row.unwrap().get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_branch_has_its_own_password() {
    let mut srv = Server::start("pw", &[]);
    let main_url = srv.branch(&["url", "main"]);
    let main = connect(&main_url).await.unwrap();
    main.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2);")
        .await
        .unwrap();

    let a_url = srv.branch(&["create", "agent_a"]);
    let b_url = srv.branch(&["create", "agent_b"]);
    assert_eq!(srv.branch(&["list"]), "agent_a\nagent_b\nmain");
    let a = connect(&a_url).await.unwrap();
    a.batch_execute("DELETE FROM t").await.unwrap();
    assert_eq!(count(&a).await, 0);
    assert_eq!(count(&main).await, 2);
    assert_eq!(count(&connect(&b_url).await.unwrap()).await, 2);

    // Agent A's password opens nothing else, whichever way it asks for another branch.
    let no_user = a_url.replace("postgres%40agent_a:", "postgres:");
    for url in [
        no_user.clone(),
        a_url.replace("%40agent_a:", "%40main:"),
        a_url.replace("%40agent_a:", "%40agent_b:"),
        a_url.replace("%40agent_a:", "%40missing:"),
        format!("{no_user}?options=endpoint%3Dmain"),
        format!("{no_user}?options=kvist.branch%3Dagent_b"),
    ] {
        let Err(err) = connect(&url).await else {
            panic!("{url} must be rejected");
        };
        assert_eq!(err.code().map(|c| c.code()), Some("28P01"), "{url}");
    }
    assert!(a.batch_execute("SET kvist.branch = main").await.is_err());

    // Passwords and data survive a crash.
    srv.restart_after_kill();
    let port = |url: &str| url.rsplit_once(':').unwrap().1.to_string();
    let new_main = srv.branch(&["url", "main"]);
    assert_eq!(
        new_main,
        main_url.replace(&port(&main_url), &port(&new_main))
    );
    let new_a = srv.branch(&["url", "agent_a"]);
    assert_eq!(new_a, a_url.replace(&port(&a_url), &port(&new_a)));
    assert_eq!(count(&connect(&new_a).await.unwrap()).await, 0);

    // Reset gives a fresh copy under the same connection string.
    srv.branch(&["reset", "agent_a"]);
    assert_eq!(count(&connect(&new_a).await.unwrap()).await, 2);

    // A new branch with an old name gets a new password, and open connections don't carry over.
    let still_open = connect(&new_a).await.unwrap();
    assert_eq!(count(&still_open).await, 2);
    srv.branch(&["delete", "agent_a"]);
    assert!(connect(&new_a).await.is_err());
    assert_ne!(srv.branch(&["create", "agent_a"]), new_a);
    assert!(still_open.query("SELECT * FROM t", &[]).await.is_err());
    assert!(connect(&new_a).await.is_err());

    for bad in [
        &["create", "agent_a"][..],
        &["create", "../x"],
        &["create", "x", "--from", "missing"],
        &["url", "missing"],
        &["reset", "main"],
        &["delete", "main"],
        &["delete", "missing"],
    ] {
        assert!(!srv.try_branch(bad).status.success(), "{bad:?}");
    }

    // Other users must not get around the passwords by reading the files.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&srv.dir), 0o700);
    for entry in std::fs::read_dir(&srv.dir).unwrap() {
        let path = entry.unwrap().path();
        assert_eq!(mode(&path), 0o600, "{}", path.display());
    }

    // A second server must not open the same files.
    let second = Command::new(BIN)
        .args(["--listen", "127.0.0.1:0", "--data-dir"])
        .arg(&srv.dir)
        .output()
        .unwrap();
    assert!(!second.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_from_the_past_and_no_password_mode() {
    let srv = Server::start("np", &["--no-password"]);
    let main_url = srv.branch(&["url", "main"]);
    assert!(main_url.starts_with("postgresql://postgres@127.0.0.1:"));
    let main = connect(&main_url).await.unwrap();
    main.batch_execute("CREATE TABLE t (id INT PRIMARY KEY);")
        .await
        .unwrap();
    main.batch_execute("INSERT INTO t VALUES (1);")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    main.batch_execute("DELETE FROM t").await.unwrap();

    let too_early = srv.try_branch(&["create", "x", "--at", "-30d"]);
    assert!(!too_early.status.success());
    assert!(String::from_utf8_lossy(&too_early.stderr).contains("no history that far back"));
    let before = srv.branch(&["create", "before", "--at", "-1s"]);
    assert_eq!(count(&connect(&before).await.unwrap()).await, 1);
    srv.branch(&["reset", "main", "--from", "before"]);
    assert_eq!(count(&main).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications_stay_on_their_branch() {
    let srv = Server::start("nt", &[]);
    let agent = connect(&srv.branch(&["create", "agent"])).await.unwrap();
    let main_url = srv.branch(&["url", "main"]);
    let (listener, mut conn) = tokio_postgres::connect(&main_url, NoTls).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = std::future::poll_fn(|cx| conn.poll_message(cx)).await {
            if let AsyncMessage::Notification(n) = msg {
                let _ = tx.send(n.payload().to_string());
            }
        }
    });
    listener.batch_execute("LISTEN jobs").await.unwrap();

    agent.batch_execute("NOTIFY jobs, 'agent'").await.unwrap();
    let main = connect(&main_url).await.unwrap();
    main.batch_execute("NOTIFY jobs, 'main'").await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    assert_eq!(got.unwrap().unwrap(), "main");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_from_a_commit_and_list_history() {
    let srv = Server::start("cm", &[]);
    let main = connect(&srv.branch(&["url", "main"])).await.unwrap();
    main.batch_execute("CREATE TABLE t (id INT PRIMARY KEY);")
        .await
        .unwrap();
    main.batch_execute("INSERT INTO t VALUES (1);")
        .await
        .unwrap();
    let commits = |name: &str| -> Vec<CommitEntry> {
        let cmd = BranchCommand::Commits {
            name: name.into(),
            limit: 50,
        };
        serde_json::from_value(send_command(&srv.dir, &cmd).unwrap()).unwrap()
    };
    let create = |name: &str, from: &str, commit: u64| {
        let cmd = BranchCommand::Create {
            name: name.into(),
            from: from.into(),
            at: None,
            at_commit: Some(commit),
        };
        send_command(&srv.dir, &cmd)
    };

    let one_row = commits("main")[0].clone();
    assert!(!one_row.is_ddl);
    assert!(commits("main")[1].is_ddl);
    main.batch_execute("DELETE FROM t").await.unwrap();
    let empty = commits("main")[0].clone();
    assert_eq!(empty.parent_id, Some(one_row.commit_id));

    let url = create("before", "main", one_row.commit_id).unwrap();
    let before = connect(url.as_str().unwrap()).await.unwrap();
    assert_eq!(count(&before).await, 1);
    assert_eq!(commits("before")[0], one_row);

    // A commit is only reachable through a branch that has it in its history.
    assert!(create("x", "before", empty.commit_id).is_err());
    assert!(create("x", "main", 999_999).is_err());
    let pin = format!("SET kvist.as_of_commit = {}", empty.commit_id);
    assert!(before.batch_execute(&pin).await.is_err());
    main.batch_execute(&pin).await.unwrap();

    let list = send_command(&srv.dir, &BranchCommand::List).unwrap();
    let list: Vec<BranchEntry> = serde_json::from_value(list).unwrap();
    let heads: Vec<_> = list
        .iter()
        .map(|b| (b.name.as_str(), b.head_commit))
        .collect();
    assert_eq!(
        heads,
        [("before", one_row.commit_id), ("main", empty.commit_id)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_query_events_stay_on_their_branch() {
    let srv = Server::start("lq", &[]);
    let main_url = srv.branch(&["url", "main"]);
    let main = connect(&main_url).await.unwrap();
    main.batch_execute("CREATE TABLE t (id INT PRIMARY KEY);")
        .await
        .unwrap();
    main.batch_execute("INSERT INTO t VALUES (1);")
        .await
        .unwrap();
    let agent = connect(&srv.branch(&["create", "agent"])).await.unwrap();

    // Both branches use the same subscription id.
    for client in [&main, &agent] {
        client
            .batch_execute(
                "BEGIN; SET LOCAL kvist.track_reads = on; SELECT * FROM t;
                 SELECT kvist_register_read_set('same_id'); COMMIT;",
            )
            .await
            .unwrap();
    }

    let (listener, mut conn) = tokio_postgres::connect(&main_url, NoTls).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = std::future::poll_fn(|cx| conn.poll_message(cx)).await {
            if let AsyncMessage::Notification(n) = msg {
                let _ = tx.send(n.payload().to_string());
            }
        }
    });
    listener
        .batch_execute("LISTEN kvist_reactive; LISTEN kvist_branch_agent;")
        .await
        .unwrap();

    // An idle listener is disconnected as soon as its branch is deleted.
    let doomed = srv.branch(&["create", "Doomed"]);
    let (doomed, conn) = tokio_postgres::connect(&doomed, NoTls).await.unwrap();
    let conn = tokio::spawn(conn);
    doomed.batch_execute("LISTEN kvist_reactive").await.unwrap();
    srv.branch(&["delete", "Doomed"]);
    let ended = tokio::time::timeout(Duration::from_secs(5), conn).await;
    assert!(ended.unwrap().unwrap().is_err());

    agent
        .batch_execute("INSERT INTO t VALUES (2)")
        .await
        .unwrap();
    // The agent dropping its subscriptions leaves main's in place.
    agent
        .batch_execute("SELECT kvist_unregister_read_sets_by_prefix('same_id')")
        .await
        .unwrap();
    main.batch_execute("INSERT INTO t VALUES (3)")
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    let event: serde_json::Value = serde_json::from_str(&got.unwrap().unwrap()).unwrap();
    assert_eq!(event["branch"], "main");
    assert_eq!(event["invalidated"], serde_json::json!(["same_id"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_data_dir_paths_work_and_stay_isolated() {
    let root = std::env::temp_dir().join(format!("kv-long-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let make_long = |tag: &str| {
        root.join(format!("worktree-{tag}-{}", "a".repeat(45)))
            .join(format!("nested-project-path-{}", "b".repeat(45)))
            .join("data")
    };
    let dir_a = make_long("alpha");
    let dir_b = make_long("beta");
    assert!(
        dir_a.as_os_str().len() > 120,
        "dir_a len = {}",
        dir_a.as_os_str().len()
    );
    assert!(
        dir_b.as_os_str().len() > 120,
        "dir_b len = {}",
        dir_b.as_os_str().len()
    );

    let mut srv_a = Server {
        child: spawn(&dir_a, &[]),
        dir: dir_a.clone(),
    };
    let srv_b = Server {
        child: spawn(&dir_b, &[]),
        dir: dir_b.clone(),
    };

    // Both instances operate independently despite sharing the same leaf dir name ("data").
    let main_a = connect(&srv_a.branch(&["url", "main"])).await.unwrap();
    let main_b = connect(&srv_b.branch(&["url", "main"])).await.unwrap();
    main_a
        .batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2);")
        .await
        .unwrap();
    main_b
        .batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (99);")
        .await
        .unwrap();

    let agent_a_url = srv_a.branch(&["create", "only_in_a"]);
    let agent_b_url = srv_b.branch(&["create", "only_in_b"]);
    assert_eq!(srv_a.branch(&["list"]), "main\nonly_in_a");
    assert_eq!(srv_b.branch(&["list"]), "main\nonly_in_b");

    let agent_a = connect(&agent_a_url).await.unwrap();
    let agent_b = connect(&agent_b_url).await.unwrap();
    assert_eq!(count(&agent_a).await, 2);
    assert_eq!(count(&agent_b).await, 1);

    // Direct Rust admin client works on >120-char paths.
    let list_a: Vec<BranchEntry> =
        serde_json::from_value(send_command(&dir_a, &BranchCommand::List).unwrap()).unwrap();
    assert_eq!(list_a.len(), 2);

    // Short relative `--data-dir .` connects to a server started with a >120-char absolute path.
    let rel_out = Command::new(BIN)
        .current_dir(&dir_a)
        .args(["branch", "list", "--data-dir", "."])
        .output()
        .unwrap();
    assert!(
        rel_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rel_out.stderr)
    );
    assert_eq!(
        String::from_utf8(rel_out.stdout).unwrap().trim(),
        "main\nonly_in_a"
    );

    // Permissions remain owner-only on the data dir and every file inside it.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir_a), 0o700);
    for entry in std::fs::read_dir(&dir_a).unwrap() {
        let path = entry.unwrap().path();
        assert_eq!(mode(&path), 0o600, "{}", path.display());
    }

    // Crash recovery, reset, and delete work on >120-char paths.
    agent_a.batch_execute("DELETE FROM t").await.unwrap();
    srv_a.restart_after_kill();
    let agent_a_restarted = connect(&srv_a.branch(&["url", "only_in_a"])).await.unwrap();
    assert_eq!(count(&agent_a_restarted).await, 0);
    srv_a.branch(&["reset", "only_in_a"]);
    assert_eq!(count(&agent_a_restarted).await, 2);
    srv_a.branch(&["delete", "only_in_a"]);
    assert_eq!(srv_a.branch(&["list"]), "main");

    // Concurrent commands on a >120-char path all succeed without temp-dir collisions.
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let d = dir_a.clone();
            std::thread::spawn(move || send_command(&d, &BranchCommand::List).unwrap())
        })
        .collect();
    for h in handles {
        let entries: Vec<BranchEntry> = serde_json::from_value(h.join().unwrap()).unwrap();
        assert_eq!(entries.len(), 1);
    }

    // Isolated private TMPDIR has zero leaked `kv-*` dirs after both success and error.
    let priv_tmp = PathBuf::from(format!("/tmp/kv-p-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&priv_tmp);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&priv_tmp)
        .unwrap();
    let ok_out = Command::new(BIN)
        .env("TMPDIR", &priv_tmp)
        .env_remove("XDG_RUNTIME_DIR")
        .args(["branch", "list", "--data-dir"])
        .arg(&dir_a)
        .output()
        .unwrap();
    assert!(ok_out.status.success());
    let missing_long = dir_a.join("missing");
    let err_out = Command::new(BIN)
        .env("TMPDIR", &priv_tmp)
        .env_remove("XDG_RUNTIME_DIR")
        .args(["branch", "list", "--data-dir"])
        .arg(&missing_long)
        .output()
        .unwrap();
    assert!(!err_out.status.success());
    assert_eq!(std::fs::read_dir(&priv_tmp).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&priv_tmp);

    // An unsafe non-sticky 0777 TMPDIR is refused; the client falls back safely to /tmp.
    let unsafe_tmp = PathBuf::from(format!("/tmp/kv-u-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unsafe_tmp);
    std::fs::create_dir(&unsafe_tmp).unwrap();
    std::fs::set_permissions(&unsafe_tmp, std::fs::Permissions::from_mode(0o777)).unwrap();
    let fallback_out = Command::new(BIN)
        .env("TMPDIR", &unsafe_tmp)
        .env_remove("XDG_RUNTIME_DIR")
        .args(["branch", "list", "--data-dir"])
        .arg(&dir_a)
        .output()
        .unwrap();
    assert!(
        fallback_out.status.success(),
        "{}",
        String::from_utf8_lossy(&fallback_out.stderr)
    );
    assert_eq!(std::fs::read_dir(&unsafe_tmp).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&unsafe_tmp);

    // Multibyte UTF-8 path (fewer than 100 chars, more than 107 UTF-8 bytes) works too.
    let utf8_dir = PathBuf::from(format!(
        "/tmp/kv-utf8-{}-{}",
        std::process::id(),
        "åäö".repeat(18)
    ));
    let _ = std::fs::remove_dir_all(&utf8_dir);
    assert!(
        utf8_dir.to_str().unwrap().chars().count() < 100,
        "chars = {}",
        utf8_dir.to_str().unwrap().chars().count()
    );
    assert!(
        utf8_dir.as_os_str().len() > 107,
        "bytes = {}",
        utf8_dir.as_os_str().len()
    );
    let srv_utf8 = Server {
        child: spawn(&utf8_dir, &[]),
        dir: utf8_dir,
    };
    assert_eq!(srv_utf8.branch(&["list"]), "main");

    drop(srv_utf8);
    drop(srv_a);
    drop(srv_b);
    let _ = std::fs::remove_dir_all(&root);
}
