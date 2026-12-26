//! End-to-end tests of the parts of `kvistdb` made for scripts and AI agents: `--ttl`, `--json`,
//! `branch exec` and `kvistdb mcp`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::{BIN, Server, connect, count};

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json(out: &Output) -> Value {
    assert!(out.status.success(), "{}", stderr(out));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// `kvistdb branch ...` with the options before a possible `--`.
fn cli(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(["branch", "--data-dir"]).arg(dir).args(args);
    cmd
}

fn run(dir: &Path, args: &[&str]) -> Output {
    cli(dir, args).output().unwrap()
}

fn names(srv: &Server) -> String {
    srv.branch(&["list"]).replace('\n', " ")
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

async fn seed(srv: &Server) {
    let main = connect(&srv.branch(&["url", "main"])).await.unwrap();
    main.batch_execute(
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a')",
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branches_expire_also_while_the_server_is_down() {
    let mut srv = Server::start("ttl", &[]);
    srv.branch(&["create", "long", "--ttl", "1h"]);
    srv.branch(&["create", "forever"]);
    let url = srv.branch(&["create", "short", "--ttl", "2s"]);
    // Right away: nothing slow may come between this and the two seconds.
    let open = connect(&url).await.unwrap();
    open.batch_execute("SELECT 1").await.unwrap();
    srv.branch(&["create", "down", "--ttl", "3s"]);

    wait_until("short expires", || !names(&srv).contains("short"));
    // No command has to come in for the branch to go, and its connections go with it.
    assert!(connect(&url).await.is_err());
    // A new branch with the same name does not inherit the old expiry.
    srv.branch(&["create", "short"]);

    srv.child.kill().unwrap();
    srv.child.wait().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    srv.child = common::spawn(&srv.dir, &[]);
    assert_eq!(names(&srv), "forever long main short");
    let long = json(&run(&srv.dir, &["info", "long", "--json"]));
    assert!(long["expiresAt"].is_string());

    for bad in ["0s", "-1h", "5", "1w", "99999999999999d"] {
        let out = srv.try_branch(&["create", "bad", "--ttl", bad]);
        assert!(!out.status.success(), "{bad}");
    }
    assert_eq!(names(&srv), "forever long main short");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_output_covers_every_command() {
    let srv = Server::start("json", &[]);
    seed(&srv).await;
    let call = |args: &[&str]| json(&run(&srv.dir, &[args, &["--json"]].concat()));

    let created = call(&["create", "Dev", "--ttl", "1h"]);
    assert_eq!(created["name"], "dev");
    assert_eq!(created["protected"], false);
    let expires = created["expiresAt"].as_str().unwrap();
    let left = chrono::DateTime::parse_from_rfc3339(expires)
        .unwrap()
        .to_utc()
        - chrono::Utc::now();
    assert!((3500..=3600).contains(&left.num_seconds()), "{expires}");
    let url = created["url"].as_str().unwrap();
    assert_eq!(call(&["url", "dev"]), json!({ "name": "dev", "url": url }));
    assert_eq!(call(&["info", "DEV"]), created);

    let list = call(&["list"]);
    let list = list["branches"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|b| b.get("url").is_none()), "{list:?}");
    assert_eq!(list[1]["protected"], true);

    let dev = connect(url).await.unwrap();
    dev.batch_execute("INSERT INTO t VALUES (2, 'b'); UPDATE t SET v = 'dev' WHERE id = 1")
        .await
        .unwrap();
    let diff = call(&["diff", "dev"]);
    assert_eq!(
        (&diff["name"], &diff["base"]),
        (&json!("dev"), &json!("main"))
    );
    assert_eq!(diff["rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        (&diff["truncated"], &diff["conflicts"]),
        (&json!(false), &json!([]))
    );

    // A conflict changes nothing until a side is chosen.
    let main = connect(&srv.branch(&["url", "main"])).await.unwrap();
    main.batch_execute("UPDATE t SET v = 'main' WHERE id = 1")
        .await
        .unwrap();
    assert_eq!(
        call(&["diff", "dev"])["conflicts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let out = run(&srv.dir, &["merge", "dev", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(serde_json::from_str::<Value>(&stderr(&out)).unwrap()["error"].is_string());
    assert!(out.stdout.is_empty());
    assert_eq!(count(&main).await, 1);
    let merged = call(&["merge", "dev", "--strategy", "source"]);
    assert_eq!(
        (&merged["name"], &merged["into"]),
        (&json!("dev"), &json!("main"))
    );
    assert_eq!(count(&main).await, 2);

    main.batch_execute("DELETE FROM t").await.unwrap();
    // A reset keeps the branch, and so its id, connection string and expiry.
    assert_eq!(call(&["reset", "dev"]), created);
    assert_eq!(count(&connect(url).await.unwrap()).await, 0);
    let deleted = call(&["delete", "dev"]);
    assert_eq!(deleted, json!({ "name": "dev", "deleted": true }));

    let out = run(&srv.dir, &["info", "dev", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let out = run(&srv.dir, &["info", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(serde_json::from_str::<Value>(&stderr(&out)).unwrap()["error"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_runs_a_command_on_its_own_branch() {
    let srv = Server::start("exec", &[]);
    seed(&srv).await;
    let sh = |args: &[&str], script: &str| {
        run(
            &srv.dir,
            &[&["exec"], args, &["--", "sh", "-c", script]].concat(),
        )
    };

    // The command gets a working connection string, its arguments untouched, and our streams.
    let out = run(
        &srv.dir,
        &[
            "exec",
            "job",
            "--",
            "sh",
            "-c",
            "echo $DATABASE_URL $KVIST_BRANCH $1; cat",
            "x",
            "--json",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let printed = String::from_utf8(out.stdout).unwrap();
    let printed: Vec<&str> = printed.split_whitespace().collect();
    assert_eq!(printed[1..], ["job", "--json"]);
    let job = connect(printed[0]).await.unwrap();
    job.batch_execute("DELETE FROM t").await.unwrap();
    assert_eq!(names(&srv), "job main");

    // Without --ephemeral the branch stays, and the next run continues on it.
    let expiry = || json(&run(&srv.dir, &["info", "job", "--json"]))["expiresAt"].clone();
    assert_eq!(expiry(), Value::Null);
    let out = sh(&["job", "--from", "main", "--ttl", "1h"], "exit 7");
    assert_eq!(out.status.code(), Some(7));
    assert!(stderr(&out).contains("--from has no effect"));
    // A branch that was made to stay does not get a time limit.
    assert!(stderr(&out).contains("--ttl has no effect"));
    assert_eq!(expiry(), Value::Null);
    assert_eq!(count(&job).await, 0);
    assert!(sh(&["short", "--ttl", "1h"], "true").status.success());
    let short = || {
        let info = json(&run(&srv.dir, &["info", "short", "--json"]));
        info["expiresAt"].as_str().unwrap().to_string()
    };
    let first = short();
    assert!(sh(&["short", "--ttl", "30m"], "true").status.success());
    assert_eq!(short(), first);
    assert!(sh(&["short", "--ttl", "2h"], "true").status.success());
    assert!(short() > first);
    assert!(run(&srv.dir, &["delete", "short"]).status.success());

    // --ephemeral deletes only what it created, however the command ends.
    let out = sh(&["job", "--ephemeral"], "echo ran");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(count(&job).await, 0);
    for (script, code) in [("exit 0", 0), ("exit 3", 3), ("kill -9 $$", 128 + 9)] {
        let out = sh(&["tmp", "--ephemeral", "--from", "job"], script);
        assert_eq!(out.status.code(), Some(code), "{script}: {}", stderr(&out));
        assert_eq!(names(&srv), "job main", "{script}");
    }
    for (program, code) in [("/nonexistent/program", 127), ("/", 126)] {
        let out = run(&srv.dir, &["exec", "tmp", "--ephemeral", "--", program]);
        assert_eq!(out.status.code(), Some(code));
        assert_eq!(names(&srv), "job main");
    }
    let out = run(
        &srv.dir,
        &["exec", "tmp", "--ephemeral", "--json", "--", "/nonexistent"],
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["exitCode"], 127);
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(error["error"].as_str().unwrap().contains("/nonexistent"));
    // The command may delete the branch itself, and even put another one in its place.
    let own = format!("'{BIN}' branch --data-dir '{}'", srv.dir.display());
    let out = sh(&["tmp", "--ephemeral"], &format!("{own} delete tmp"));
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = sh(
        &["tmp", "--ephemeral"],
        &format!("{own} delete tmp && {own} create tmp"),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(names(&srv), "job main tmp");

    // With --json, only the report is on standard output, and it has no password.
    let out = sh(
        &["rep", "--ephemeral", "--json"],
        "echo from the command; exit 5",
    );
    assert_eq!(out.status.code(), Some(5));
    assert!(stderr(&out).contains("from the command"));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["branch"]["name"], "rep");
    assert!(report["branch"].get("url").is_none());
    assert_eq!(
        (&report["exitCode"], &report["created"], &report["deleted"]),
        (&json!(5), &json!(true), &json!(true))
    );
}

#[test]
fn exec_cleans_up_when_it_is_stopped() {
    let srv = Server::start("sig", &[]);
    let ready = srv.dir.join("ready");
    for (signal, name) in [
        (libc::SIGTERM, "TERM"),
        (libc::SIGINT, "INT"),
        (libc::SIGHUP, "HUP"),
    ] {
        // The command sees the signal and can finish its own work first.
        let script = format!(
            "trap 'kill $!; exit 42' {name}; touch '{}'; sleep 30 & wait",
            ready.display()
        );
        let mut command = cli(
            &srv.dir,
            &["exec", "tmp", "--ephemeral", "--", "sh", "-c", &script],
        );
        // SAFETY: `signal` may be called between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // A shell starts background jobs with some signals ignored.
                libc::signal(signal, libc::SIG_DFL);
                Ok(())
            })
        };
        let mut child = command
            .stdin(Stdio::null())
            // Not in the group that gets Ctrl-C, if the tests run in a terminal.
            .process_group(0)
            .spawn()
            .unwrap();
        wait_until("the command runs", || ready.exists());
        assert_eq!(names(&srv), "main tmp");
        // SAFETY: the child is still running or at least not waited for.
        unsafe { libc::kill(child.id() as libc::pid_t, signal) };
        assert_eq!(child.wait().unwrap().code(), Some(42), "{name}");
        assert_eq!(names(&srv), "main", "{name}");
        std::fs::remove_file(&ready).unwrap();
    }

    // A signal that is ignored from the start, as with `nohup`, stays ignored.
    let script = format!(
        "trap '' HUP; exec '{BIN}' branch --data-dir '{}' exec tmp --ephemeral -- \
         sh -c \"touch '{}'; sleep 1; exit 7\"",
        srv.dir.display(),
        ready.display()
    );
    let mut child = Command::new("sh")
        .args(["-c", &script])
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    wait_until("the command runs", || ready.exists());
    // SAFETY: as above. The minus sends it to the command as well.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGHUP) };
    assert_eq!(child.wait().unwrap().code(), Some(7));
    assert_eq!(names(&srv), "main");
}

struct Mcp {
    child: std::process::Child,
    stdout: BufReader<std::process::ChildStdout>,
    id: u64,
}

impl Mcp {
    fn start(srv: &Server) -> Self {
        let mut child = Command::new(BIN)
            .args(["mcp", "--data-dir"])
            .arg(&srv.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdout,
            id: 0,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params }));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], self.id);
        answer["result"].clone()
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, String> {
        let result = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        if result["isError"] == true {
            return Err(text.to_string());
        }
        let value = result["structuredContent"].clone();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), value);
        Ok(value)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_tools_work_on_branches_and_protect_main() {
    let srv = Server::start("mcp", &[]);
    seed(&srv).await;
    let mut mcp = Mcp::start(&srv);
    let hello = mcp.request("initialize", json!({ "protocolVersion": "2025-06-18" }));
    assert_eq!(hello["protocolVersion"], "2025-06-18");
    mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    assert_eq!(
        mcp.request("tools/list", json!({}))["tools"]
            .as_array()
            .unwrap()
            .len(),
        7
    );

    let agent = mcp
        .call("create_branch", json!({ "name": "agent", "ttl": "1h" }))
        .unwrap();
    assert!(agent["expiresAt"].is_string());
    let conn = connect(agent["url"].as_str().unwrap()).await.unwrap();
    assert_eq!(count(&conn).await, 1);

    let query = |mcp: &mut Mcp, branch: &str, sql: &str| {
        mcp.call("query_sql", json!({ "branch": branch, "sql": sql }))
    };
    query(&mut mcp, "agent", "ALTER TABLE t ADD COLUMN w INT").unwrap();
    query(
        &mut mcp,
        "agent",
        "INSERT INTO t SELECT g, 'x', g FROM generate_series(2, 150) g",
    )
    .unwrap();
    let got = query(&mut mcp, "agent", "SELECT id, w FROM t ORDER BY id").unwrap();
    assert_eq!(got["columns"], json!(["id", "w"]));
    assert_eq!(got["rows"][0], json!(["1", null]));
    assert_eq!(got["rows"].as_array().unwrap().len(), 100);
    assert_eq!(
        (&got["rowCount"], &got["truncated"]),
        (&json!(150), &json!(true))
    );
    let few = json!({ "branch": "agent", "sql": "SELECT 1", "max_rows": 1, "read_only": true });
    assert_eq!(mcp.call("query_sql", few).unwrap()["truncated"], false);
    let refused = json!({ "branch": "agent", "sql": "DROP TABLE t", "read_only": true });
    assert!(mcp.call("query_sql", refused).is_err());
    assert!(query(&mut mcp, "agent", "SELEC").is_err());

    let diff = mcp
        .call("schema_diff", json!({ "branch": "agent" }))
        .unwrap();
    assert_eq!(
        (&diff["base"], &diff["identical"]),
        (&json!("main"), &json!(false))
    );

    // `main` can be read but not changed, whatever its name looks like.
    for name in ["main", "MAIN", " main "] {
        let info = mcp.call("branch_info", json!({ "name": name })).unwrap();
        assert_eq!(info["protected"], true);
        assert!(info.get("url").is_none());
        assert!(mcp.call("delete_branch", json!({ "name": name })).is_err());
        let reset = json!({ "name": name, "from": "agent" });
        assert!(mcp.call("reset_branch", reset).is_err());
        for sql in [
            "DELETE FROM t",
            "SELECT E'\\''; DELETE FROM t --'",
            "BEGIN; DELETE FROM t",
        ] {
            let err = query(&mut mcp, name, sql).unwrap_err();
            assert!(err.contains("protected"), "{err}");
        }
        let got = query(&mut mcp, name, "SELECT count(*) FROM t").unwrap();
        assert_eq!(got["rows"], json!([["1"]]));
    }

    mcp.call("reset_branch", json!({ "name": "agent" }))
        .unwrap();
    assert_eq!(count(&conn).await, 1);
    mcp.call("delete_branch", json!({ "name": "agent" }))
        .unwrap();
    let list = mcp.call("list_branches", json!({})).unwrap();
    assert_eq!(list["branches"].as_array().unwrap().len(), 1);
    assert!(mcp.call("branch_info", json!({ "name": "agent" })).is_err());

    // The server stops when the client goes away.
    drop(mcp.child.stdin.take());
    assert!(mcp.child.wait().unwrap().success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_answers_nonsense_and_goes_on() {
    let srv = Server::start("mcp-bad", &[]);
    seed(&srv).await;
    let mut mcp = Mcp::start(&srv);
    let mut raw = |line: &[u8]| -> Value {
        let stdin = mcp.child.stdin.as_mut().unwrap();
        stdin.write_all(line).unwrap();
        stdin.write_all(b"\n").unwrap();
        let mut answer = String::new();
        mcp.stdout.read_line(&mut answer).unwrap();
        serde_json::from_str(&answer).unwrap()
    };
    let deep = [b"[".repeat(100_000), b"]".repeat(100_000)].concat();
    for (line, code) in [
        (&b"{\"jsonrpc\": \"2.0\", "[..], -32700),
        (b"\xff\xfe", -32700),
        (&deep, -32700),
        (b"\"hello\"", -32600),
        (br#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#, -32600),
        (br#"{"jsonrpc":"2.0","id":1,"method":7}"#, -32600),
        (br#"{"jsonrpc":"2.0","id":1,"method":"tools/drop"}"#, -32601),
        (br#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#, -32602),
        (
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":[1]}"#,
            -32602,
        ),
        (
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":7}}"#,
            -32602,
        ),
    ] {
        let answer = raw(line);
        let line = String::from_utf8_lossy(&line[..line.len().min(80)]).into_owned();
        assert_eq!(answer["error"]["code"], code, "{line}: {answer}");
    }
    // `params` of another type do not matter where none are needed.
    let pong = raw(br#"{"jsonrpc":"2.0","id":"x","method":"ping","params":[]}"#);
    assert_eq!(pong, json!({ "jsonrpc": "2.0", "id": "x", "result": {} }));
    let hello = raw(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":"x"}"#);
    assert!(hello["result"]["protocolVersion"].is_string(), "{hello}");

    for (tool, arguments) in [
        ("list_branches", json!([])),
        ("list_branches", json!({ "all": true })),
        ("create_branch", json!({})),
        ("create_branch", json!({ "name": null })),
        ("create_branch", json!({ "name": ["a"] })),
        ("create_branch", json!({ "name": "" })),
        (
            "create_branch",
            json!({ "name": "../../etc" , "from": "nope" }),
        ),
        ("create_branch", json!({ "name": "a\u{0}b" })),
        ("create_branch", json!({ "name": "x".repeat(20_000) })),
        ("create_branch", json!({ "name": "a", "ttl": "-1h" })),
        ("create_branch", json!({ "name": "a", "ttl": 60 })),
        (
            "create_branch",
            json!({ "name": "a", "at": "yesterday-ish" }),
        ),
        ("delete_branch", json!({ "name": "nope" })),
        ("delete_branch", json!({ "name": "main", "force": true })),
        ("reset_branch", json!({ "name": "nope" })),
        ("query_sql", json!({ "branch": "main" })),
        (
            "query_sql",
            json!({ "branch": "main", "sql": "SELECT 1", "max_rows": 0 }),
        ),
        (
            "query_sql",
            json!({ "branch": "main", "sql": "SELECT 1", "max_rows": -1 }),
        ),
        (
            "query_sql",
            json!({ "branch": "main", "sql": "SELECT 1", "max_rows": 1001 }),
        ),
        (
            "query_sql",
            json!({ "branch": "main", "sql": "SELECT 1", "read_only": "no" }),
        ),
        ("schema_diff", json!({ "branch": "main", "base": "nope" })),
    ] {
        let err = mcp.call(tool, arguments.clone());
        assert!(err.is_err(), "{tool} {arguments}: {err:?}");
    }
    // Every way to change data that starts out like a read.
    for sql in [
        "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
        "EXPLAIN ANALYZE DELETE FROM t",
        "SELECT 1; DELETE FROM t",
        "SELECT * FROM t FOR UPDATE",
        "SELECT * INTO copy FROM t",
        "COPY t FROM stdin",
        "SET default_transaction_read_only = off",
        "/* SELECT */ TRUNCATE t",
        "PREPARE p AS DELETE FROM t",
        "SELECT pg_advisory_lock(1)",
        "",
    ] {
        let query = json!({ "branch": "main", "sql": sql });
        assert!(mcp.call("query_sql", query).is_err(), "{sql}");
    }
    let rows = json!({ "branch": "main", "sql": "SELECT count(*) FROM t" });
    assert_eq!(mcp.call("query_sql", rows).unwrap()["rows"], json!([["1"]]));
    assert_eq!(names(&srv), "main");

    // Many requests at once are answered in order, and also after the input ended.
    for id in 0..30 {
        let arguments = json!({ "name": format!("many-{}", id / 2) });
        let tool = ["create_branch", "delete_branch"][id % 2];
        let params = json!({ "name": tool, "arguments": arguments });
        mcp.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params }));
    }
    drop(mcp.child.stdin.take());
    for id in 0..30 {
        let mut line = String::new();
        mcp.stdout.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], id);
        assert_eq!(answer["result"]["isError"], false, "{answer}");
    }
    assert!(mcp.child.wait().unwrap().success());
    assert_eq!(names(&srv), "main");
}

/// Two agents with their own server process, working on the same data directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_servers_can_run_side_by_side() {
    let srv = Server::start("mcp-two", &[]);
    seed(&srv).await;
    std::thread::scope(|scope| {
        for agent in ["a", "b"] {
            let mut mcp = Mcp::start(&srv);
            scope.spawn(move || {
                for i in 0..8 {
                    let name = format!("{agent}-{i}");
                    mcp.call("create_branch", json!({ "name": name })).unwrap();
                    // Both want this one: one gets it, and nobody waits forever.
                    let _ = mcp.call("create_branch", json!({ "name": "shared" }));
                    let sql =
                        format!("INSERT INTO t SELECT g, '{agent}' FROM generate_series(2, 9) g");
                    mcp.call("query_sql", json!({ "branch": name, "sql": sql }))
                        .unwrap();
                    let sql = "SELECT count(*) FROM t";
                    let got = mcp.call("query_sql", json!({ "branch": name, "sql": sql }));
                    assert_eq!(got.unwrap()["rows"], json!([["9"]]));
                    let _ = mcp.call("delete_branch", json!({ "name": "shared" }));
                    mcp.call("reset_branch", json!({ "name": name })).unwrap();
                    mcp.call("delete_branch", json!({ "name": name })).unwrap();
                }
                drop(mcp.child.stdin.take());
                assert!(mcp.child.wait().unwrap().success());
            });
        }
    });
    let left = names(&srv);
    assert!(["main", "main shared"].contains(&left.as_str()), "{left}");
}

/// Answers one request with `response` and returns what was asked.
fn answer_once(response: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).unwrap();
            request.extend_from_slice(&buf[..n]);
        }
        stream.write_all(response.as_bytes()).unwrap();
        String::from_utf8(request).unwrap()
    });
    (url, server)
}

#[test]
fn remote_mode_sends_the_key_only_where_it_should() {
    let list = |url: &str| {
        Command::new(BIN)
            .args(["branch", "list"])
            .env("KVIST_URL", url)
            .env("KVIST_API_KEY", "kvist_secret")
            .env("KVIST_PROJECT", "my app")
            .output()
            .unwrap()
    };
    let (url, server) = answer_once(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
         5\r\n{\"bra\r\nc\r\nnches\": [] }\r\n0\r\n\r\n",
    );
    let out = list(&url);
    assert!(out.status.success(), "{}", stderr(&out));
    let request = server.join().unwrap();
    assert!(request.starts_with("GET /api/v1/projects/my%20app/branches HTTP/1.1\r\n"));
    assert!(request.contains("Authorization: Bearer kvist_secret\r\n"));

    for (response, message) in [
        // Not followed, as that could give the key to another server.
        (
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n",
            "redirect",
        ),
        (
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 29\r\n\r\n{\"error\": \"This key expired\"}",
            "This key expired",
        ),
        ("HTTP/1.1 502 Bad Gateway\r\n\r\n<html>", "HTTP 502"),
        ("HTTP/1.1 200 OK\r\n\r\n<html>", "is it a Kvist server?"),
        ("nonsense\r\n\r\n", "cannot reach"),
    ] {
        let (url, server) = answer_once(response);
        let out = list(&url);
        server.join().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(
            stderr(&out).contains(message),
            "{message}: {}",
            stderr(&out)
        );
        assert!(!stderr(&out).contains("kvist_secret"));
    }
}
