//! Broken input, broken servers and secrets: what `kvistdb branch` and `kvistdb mcp` do when things
//! go wrong.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvist_db::cli::mcp::McpServer;
use kvist_db::cli::{Backend, Branch, Diff, Merged};
use kvist_db::{SchemaDiffResult, WireQueryResult, admin::OnConflict};
use serde_json::{Value, json};

mod common;
use common::{BIN, Server};

const SECRET: &str = "hunter2";

fn text(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command.args(args);
    for name in ["KVIST_URL", "KVIST_API_KEY", "KVIST_PROJECT"] {
        command.env_remove(name);
    }
    command
}

/// The message of a command that failed as it should with `--json`: nothing on standard output, and
/// one JSON object on standard error.
fn json_error(out: &Output) -> String {
    assert!(!out.status.success());
    assert_eq!(text(&out.stdout), "");
    let error: Value = serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", text(&out.stderr)));
    error["error"].as_str().unwrap().to_string()
}

#[test]
fn errors_never_show_secrets() {
    let urls = [
        "http://user:hunter2@host",
        "https://hunter2@host:3000/api/v1",
        "postgres://postgres:hunter2@host:5432/db",
        "postgresql://postgres%40dev:hunter2@host/postgres?sslmode=disable",
        "http://user:p@ss/hunter2@host/x",
        "http://user:pa#s?hunter2@host/x",
        "http://host/?token=hunter2",
        "http://host/#hunter2",
        "user:hunter2@host",
        "?hunter2",
        "hunter2",
        "host=db password=hunter2",
        "postgres://postgres:hunter2",
        "http://user:hunter2%40host",
        "http://hunter2:x@[::1]:y",
    ];
    for url in urls {
        for json in [false, true] {
            let mut list = command(&["branch", "list", "--url", url]);
            let mut mcp = command(&["mcp"]);
            mcp.env("KVIST_URL", url);
            if json {
                list.arg("--json");
            }
            for cmd in [&mut list, &mut mcp] {
                let out = cmd.stdin(Stdio::null()).output().unwrap();
                assert_eq!(out.status.code(), Some(1), "{url}");
                assert!(!text(&out.stderr).contains(SECRET), "{}", text(&out.stderr));
                assert!(!text(&out.stdout).contains(SECRET));
                assert!(text(&out.stderr).contains("invalid server URL"));
            }
            if json {
                json_error(&list.output().unwrap());
            }
        }
    }
    // The host is still there to find the mistake.
    let out = command(&[
        "branch",
        "list",
        "--url",
        "http://u:hunter2@db.example.com/x",
    ])
    .output();
    assert!(text(&out.unwrap().stderr).contains("db.example.com/x"));

    for args in [
        &["branch", "list", "--url", "http://h", "--api-key=hunter2"][..],
        &["mcp", "--api-key=hunter2"],
        &["branch", "list", "--url=http://u:hunter2@h"],
        &["branch", "list", "--api-key", "hunter2"],
        // Without the `--`.
        &["branch", "exec", "dev", "psql", "postgres://u:hunter2@h/db"],
        &["postgres://u:hunter2@h/db"],
        &["branch", "postgres://u:hunter2@h/db"],
        &[
            "branch",
            "list",
            "--url",
            "http://h",
            "--api-key",
            "hunter2 ",
        ],
        &[
            "branch",
            "list",
            "--url",
            "http://h",
            "--api-key",
            "hunter2\r\nX: y",
        ],
    ] {
        let out = command(args).stdin(Stdio::null()).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let shown = text(&out.stderr) + &text(&out.stdout);
        assert!(!shown.contains(SECRET), "{args:?}: {shown}");
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        for args in [&["branch", "list", "--api-key"][..], &["branch", "list"]] {
            let key = std::ffi::OsStr::from_bytes(b"--api-key=hunter2\xff");
            let out = command(args).arg(key).output().unwrap();
            assert_eq!(out.status.code(), Some(2));
            assert!(!text(&out.stderr).contains(SECRET));
        }
    }
}

#[test]
fn empty_remote_options_are_refused() {
    // From a script with an unset variable: `--project "$PROJECT"`.
    for option in ["--url", "--api-key", "--project"] {
        let mut args = vec!["branch", "list", "--json", option, ""];
        if option != "--url" {
            args.extend(["--url", "http://127.0.0.1:1"]);
        }
        let out = command(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{option}");
        assert_eq!(json_error(&out), format!("{option} is empty"));
    }
}

/// An HTTP request as (method, path, body).
type Asked = (String, String, String);

fn read_request(stream: &TcpStream) -> Option<Asked> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace().map(str::to_string);
    let (method, path) = (words.next()?, words.next()?);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if let Some(n) = line.strip_prefix("Content-Length: ") {
            length = n.trim().parse().ok()?;
        }
        if line.trim().is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((method, path, text(&body)))
}

/// A server that answers every request with what `answer` returns. Also returns what was asked.
fn fake_server(
    answer: impl Fn(&str, &str) -> Vec<u8> + Send + 'static,
) -> (String, Arc<Mutex<Vec<Asked>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::clone(&log);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some(request) = read_request(&stream) else {
                continue;
            };
            let answer = answer(&request.0, &request.1);
            // First, as the client may be done as soon as it has the answer.
            log.lock().unwrap().push(request);
            let _ = stream.write_all(&answer);
        }
    });
    (url, asked)
}

fn reply(status: u16, body: &str) -> Vec<u8> {
    let length = body.len();
    format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n\r\n{body}").into_bytes()
}

#[test]
fn broken_answers_give_one_clear_error() {
    let html = "<html><h1>502 Bad Gateway</h1></html>";
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (reply(502, html), "answered HTTP 502"),
        (reply(503, ""), "answered HTTP 503"),
        (reply(500, "{\"error\": 5}"), "answered HTTP 500"),
        (reply(500, "[\"error\"]"), "answered HTTP 500"),
        (reply(429, "null"), "answered HTTP 429"),
        // The status says more than the missing end of the page.
        (
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 500\r\n\r\n<html>".to_vec(),
            "answered HTTP 502",
        ),
        (
            b"HTTP/1.1 503 X\r\nTransfer-Encoding: chunked\r\n\r\nff\r\n<html>".to_vec(),
            "answered HTTP 503",
        ),
        // A cut off answer to a request that worked is never taken for the whole.
        (
            b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"branches\":[]}".to_vec(),
            "body cut off",
        ),
        (b"HTTP/1.1 200 OK\r\nContent-Le".to_vec(), "unfinished line"),
        (b"".to_vec(), "closed the connection"),
        (reply(200, "null"), "is it a Kvist server?"),
        (reply(200, "{\"branches\": [{}]}"), "is it a Kvist server?"),
        (reply(204, ""), "is it a Kvist server?"),
        (reply(404, html), "answered HTTP 404"),
        (reply(400, "{\"error\": \"line\\nbreak\"}"), "line\nbreak"),
    ];
    for (answer, want) in cases {
        let shown = text(&answer);
        let (url, _) = fake_server(move |_, _| answer.clone());
        let mut list = command(&["branch", "list", "--json", "--project", "p", "--url", &url]);
        let out = list.env("KVIST_API_KEY", SECRET).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{shown}");
        let error = json_error(&out);
        assert!(error.contains(want), "{shown}: {error}");
        assert!(!error.contains(SECRET));
    }
    // Headers are not always UTF-8, which is no reason to give up.
    let (url, _) = fake_server(|_, _| {
        b"HTTP/1.1 200 OK\r\nServer: caf\xe9\r\nContent-Length: 15\r\n\r\n{\"branches\":[]}"
            .to_vec()
    });
    let mut list = command(&["branch", "list", "--json", "--project", "p", "--url", &url]);
    let out = list.output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "{\"branches\":[]}\n");
}

#[test]
fn names_and_addresses_reach_the_server_unharmed() {
    let ask = |suffix: &str, project: &str, name: &str| {
        let (url, asked) = fake_server(|_, _| reply(404, "{\"error\": \"nope\"}"));
        let url = url + suffix;
        let args = ["branch", "info", name, "--url", &url, "--project", project];
        assert_eq!(command(&args).output().unwrap().status.code(), Some(1));
        let asked = asked.lock().unwrap();
        asked[0].1.clone()
    };
    for (suffix, base) in [
        ("", ""),
        ("///", ""),
        ("/api/v1", ""),
        ("/api/v1/", ""),
        ("/kvist", "/kvist"),
        ("/kvist/api/v1//", "/kvist"),
        // Only a whole `api/v1` is the address of the API.
        ("/kvist-api/v1", "/kvist-api/v1"),
        ("/myapi/v1/", "/myapi/v1"),
    ] {
        let want = format!("{base}/api/v1/projects/p/branches/dev");
        assert_eq!(ask(suffix, "p", "dev"), want, "{suffix}");
    }
    for (project, name, want) in [
        ("a/b", "..", "a%2Fb/branches/%2E%2E"),
        ("a?b#c", "x?y", "a%3Fb%23c/branches/x-y"),
        ("å %2F", "b", "%C3%A5%20%252F/branches/b"),
        ("p", "a\r\nX: y", "p/branches/a%0D%0AX%3A%20y"),
    ] {
        assert_eq!(ask("", project, name), format!("/api/v1/projects/{want}"));
    }
}

/// A branch as a Kvist server sends it.
fn view(slug: &str) -> String {
    json!({ "branch": {
        "branch": {
            "id": "id-1", "slug": slug, "createdAt": "2026-01-01T00:00:00Z",
            "expiresAt": null, "protected": false,
        },
        "parentSlug": "main",
        "connection": { "uri": format!("postgresql://postgres:{SECRET}@h/db") },
    }})
    .to_string()
}

fn exec_ephemeral(url: &str, script: &str) -> Output {
    let args = [
        "branch",
        "exec",
        "tmp",
        "--ephemeral",
        "--json",
        "--url",
        url,
        "--project",
        "p",
        "--",
        "sh",
        "-c",
        script,
    ];
    command(&args).stdin(Stdio::null()).output().unwrap()
}

#[test]
fn exec_tells_when_the_branch_is_left_behind() {
    // The branch is made, but the server fails after that.
    let made = Arc::new(Mutex::new(false));
    let answer = move |method: &str, path: &str| {
        let mut made = made.lock().unwrap();
        match (method, path) {
            ("POST", _) => {
                *made = true;
                reply(201, &view("tmp"))
            }
            ("GET", p) if !*made && !p.ends_with("/connection") => reply(404, "{\"error\": \"x\"}"),
            _ => reply(502, "<html>"),
        }
    };
    let (url, asked) = fake_server(answer);
    let out = exec_ephemeral(&url, "exit 0");
    let error = json_error(&out);
    assert!(error.contains("answered HTTP 502"), "{error}");
    assert!(error.contains("cannot delete branch tmp"), "{error}");
    let asked = asked.lock().unwrap();
    let delete = asked.iter().find(|a| a.0 == "DELETE").unwrap();
    assert!(delete.1.ends_with("/tmp?expectedId=id-1"), "{delete:?}");
}

#[test]
fn exec_keeps_the_exit_code_when_the_cleanup_races() {
    // `delete` answers this, and after it `GET` answers that.
    let gone = || reply(404, "{\"error\": \"branch 'tmp' not found\"}");
    let other = view("tmp").replace("id-1", "id-2");
    for (delete, then, deleted, code) in [
        (reply(200, "{\"deleted\": true}"), gone(), true, 7),
        // Someone else deleted it, or also made a new one.
        (gone(), gone(), true, 7),
        (
            reply(409, "{\"error\": \"x\"}"),
            reply(200, &other),
            true,
            7,
        ),
        // It is still there. The command's own exit code wins.
        (
            reply(409, "{\"error\": \"x\"}"),
            reply(200, &view("tmp")),
            false,
            7,
        ),
        (reply(502, "<html>"), reply(502, "<html>"), false, 0),
    ] {
        let phase = Mutex::new(0);
        let (url, _) = fake_server(move |method, path| {
            let mut phase = phase.lock().unwrap();
            match method {
                "POST" => {
                    *phase = 1;
                    reply(201, &view("tmp"))
                }
                "DELETE" => {
                    *phase = 2;
                    delete.clone()
                }
                _ if path.ends_with("/connection") => reply(200, "{\"uri\": \"postgres://x\"}"),
                _ if *phase == 2 => then.clone(),
                _ => reply(404, "{\"error\": \"x\"}"),
            }
        });
        let out = exec_ephemeral(&url, &format!("echo noise; exit {code}"));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["deleted"], deleted, "{report}");
        assert_eq!(report["exitCode"], out.status.code().unwrap());
        let want = if deleted || code != 0 { code } else { 1 };
        assert_eq!(out.status.code(), Some(want));
        assert_eq!(text(&out.stderr).contains("cannot delete"), !deleted);
        assert!(!text(&out.stdout).contains(SECRET));
    }
}

fn start_mcp(args: &[&str]) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut child = command(&["mcp"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (child, stdout)
}

fn next(stdout: &mut impl BufRead) -> Value {
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
}

#[test]
fn mcp_survives_messages_that_are_too_long() {
    let (mut child, mut stdout) = start_mcp(&["--data-dir", "/nonexistent"]);
    let mut stdin = child.stdin.take().unwrap();
    let ping = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let writer = std::thread::spawn(move || {
        // Without a line break this used to be kept in memory to the end.
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..40 {
            stdin.write_all(&chunk).unwrap();
        }
        stdin.write_all(b"\n").unwrap();
        stdin.write_all(ping).unwrap();
        stdin.write_all(b"\r\n").unwrap();
        // A small message can ask for a lot of answers.
        let batch = format!("[{}1]\n", "1,".repeat(100_000));
        stdin.write_all(batch.as_bytes()).unwrap();
        // The input ends in the middle of a message, or without a line break.
        stdin.write_all(ping).unwrap();
    });
    let long = next(&mut stdout);
    assert_eq!(long["error"]["code"], -32600, "{long}");
    assert_eq!(long["id"], Value::Null);
    assert_eq!(next(&mut stdout)["result"], json!({}));
    let batch = next(&mut stdout);
    assert_eq!(batch["error"]["code"], -32600, "{batch}");
    assert_eq!(next(&mut stdout)["result"], json!({}));
    writer.join().unwrap();
    assert!(child.wait().unwrap().success());
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "");
}

#[test]
fn mcp_reads_have_no_side_effects() {
    let srv = Server::start("mcp-ro", &[]);
    let (mut child, mut stdout) = start_mcp(&["--data-dir", srv.dir.to_str().unwrap()]);
    let mut stdin = child.stdin.take().unwrap();
    let mut query = |branch: &str, sql: &str, read_only: bool| {
        let arguments = json!({ "branch": branch, "sql": sql, "read_only": read_only });
        let params = json!({ "name": "query_sql", "arguments": arguments });
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
        writeln!(stdin, "{call}").unwrap();
        let result = next(&mut stdout)["result"].take();
        match result["isError"] == true {
            true => Err(result["content"][0]["text"].as_str().unwrap().to_string()),
            false => Ok(result["structuredContent"]["rows"].clone()),
        }
    };
    srv.branch(&["create", "dev"]);
    let schema = "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2); \
                  CREATE SEQUENCE s; CREATE VIEW v AS SELECT nextval('s') AS n; \
                  CREATE VIEW w AS SELECT id FROM t WHERE id < (SELECT n + 5 FROM v)";
    query("dev", schema, false).unwrap();
    assert_eq!(query("dev", "SELECT n FROM v", false), Ok(json!([["1"]])));
    srv.branch(&["merge", "dev"]);

    for (branch, read_only) in [("main", false), ("main", true), ("dev", true)] {
        let last = |rows: Result<Value, String>| rows.unwrap()[0][0].clone();
        let before = last(query(branch, "SELECT last_value FROM s", read_only));
        for sql in [
            // The query looks like a read, but the view is not.
            "SELECT * FROM v",
            "SELECT * FROM w",
            "SELECT 1; SELECT * FROM v",
            "SELECT set_config('default_transaction_read_only', 'off', false); SELECT * FROM v",
            "SELECT pg_catalog.set_config('transaction_read_only', 'off', false); SELECT * FROM v",
            "COPY (SELECT * FROM v) TO STDOUT",
            "COPY (SELECT nextval('s')) TO STDOUT",
            "EXPLAIN ANALYZE SELECT * FROM v",
            "SELECT NextVal('s')",
            "SELECT /* */ pg_catalog.setval('s', 99)",
            "VALUES (nextval('s'))",
            "SELECT id FROM t ORDER BY nextval('s')",
            "SELECT count(*) FILTER (WHERE nextval('s') > 0) FROM t",
            "SELECT * FROM t LIMIT nextval('s')",
            "SELECT 1; DELETE FROM t",
            "SELECT 1;;DELETE FROM t",
            "WITH a AS (SELECT 1), b AS (DELETE FROM t RETURNING id) SELECT * FROM b",
            "SELECT * FROM (WITH b AS (DELETE FROM t RETURNING id) SELECT * FROM b) x",
            "EXPLAIN (ANALYZE) UPDATE t SET id = 3",
            "SET transaction_read_only = off; DELETE FROM t",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "BEGIN READ WRITE; DELETE FROM t; COMMIT",
            "COMMIT; DELETE FROM t",
            "DO $$ BEGIN DELETE FROM t; END $$",
            "CALL p()",
            "CREATE TABLE u AS SELECT * FROM t",
            "SELECT * INTO u FROM t",
            "EXECUTE p",
            "-- SELECT\nDROP TABLE t",
            "SELECT 1 /* ; */; DROP VIEW v /* SELECT 1",
            "SELECT $$;$$; DROP TABLE t; --$$",
            "NOTIFY a",
        ] {
            // Whether it is refused or does nothing does not matter.
            let _ = query(branch, sql, read_only);
            let after = last(query(branch, "SELECT last_value FROM s", read_only));
            assert_eq!(after, before, "{branch}: {sql}");
            let count = last(query(branch, "SELECT count(*) FROM t", read_only));
            assert_eq!(count, "2", "{branch}: {sql}");
        }
        let err = query(branch, "SELECT * FROM v", read_only).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }
    let dev = query("dev", "SELECT n FROM v", false);
    assert_eq!(dev, Ok(json!([["2"]])));

    for sql in [
        "COPY t TO STDOUT",
        "COPY t FROM STDIN",
        "SELECT 1; COPY t TO STDOUT",
    ] {
        let err = query("dev", sql, false).unwrap_err();
        assert!(err.contains("COPY"), "{sql}: {err}");
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// Accepts everything, and writes down what changed something.
#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Vec<String>>>);

impl Fake {
    fn branch(name: &str) -> Branch {
        Branch {
            name: name.into(),
            id: "1".into(),
            parent: None,
            created_at: String::new(),
            expires_at: None,
            protected: name == "main",
            url: Some(format!("postgres://postgres:{SECRET}@h/db")),
        }
    }

    fn change(&self, name: &str) -> Result<Branch, String> {
        self.0.lock().unwrap().push(name.into());
        Ok(Self::branch(name))
    }
}

impl Backend for Fake {
    fn find(&self, name: &str) -> Result<Option<Branch>, String> {
        Ok(Some(Self::branch(name)))
    }
    fn list(&self) -> Result<Vec<Branch>, String> {
        Ok(Vec::new())
    }
    fn create(
        &self,
        name: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<Duration>,
    ) -> Result<Branch, String> {
        Ok(Self::branch(name))
    }
    fn set_ttl(&self, name: &str, _: Duration) -> Result<Branch, String> {
        self.change(name)
    }
    fn url(&self, _: &str) -> Result<String, String> {
        Err("not needed".into())
    }
    fn reset(&self, name: &str, _: Option<&str>) -> Result<Branch, String> {
        self.change(name)
    }
    fn delete(&self, name: &str, _: Option<&str>) -> Result<(), String> {
        self.change(name).map(|_| ())
    }
    fn diff(&self, _: &str, _: Option<&str>) -> Result<Diff, String> {
        Err("not needed".into())
    }
    fn schema_diff(&self, _: &str, _: Option<&str>) -> Result<SchemaDiffResult, String> {
        Err("no\nschema \"here\"".into())
    }
    fn merge(&self, _: &str, _: Option<&str>, _: OnConflict, _: bool) -> Result<Merged, String> {
        Err("not needed".into())
    }
    fn query(&self, name: &str, sql: &str, read_only: bool) -> Result<WireQueryResult, String> {
        if name == "main" {
            assert!(read_only, "{sql}");
        }
        Ok(WireQueryResult {
            columns: vec!["a".into()],
            rows: vec![vec![Some("line\nbreak\u{2028}".into())], vec![None]],
            row_count: 2,
            truncated: false,
            command: "SELECT 2".into(),
            duration_ms: 0.0,
        })
    }
}

/// Always the same numbers (xorshift).
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn check_answer(answer: &Value) {
    let fields = answer.as_object().unwrap_or_else(|| panic!("{answer}"));
    assert_eq!(fields["jsonrpc"], "2.0");
    assert_eq!(fields.len(), 3, "{answer}");
    let id = &fields["id"];
    assert!(id.is_null() || id.is_string() || id.is_number(), "{answer}");
    match fields.get("error") {
        Some(error) => assert!(error["code"].is_i64() && error["message"].is_string()),
        None => assert!(fields["result"].is_object()),
    }
}

#[test]
fn mcp_answers_every_mangled_message() {
    let call = |tool: &str, arguments: Value| {
        let params = json!({ "name": tool, "arguments": arguments });
        json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": params })
    };
    let good = [
        json!({ "jsonrpc": "2.0", "id": "a", "method": "ping" }),
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" } }),
        json!({ "jsonrpc": "2.0", "id": 1.5, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        call("list_branches", json!({})),
        call(
            "create_branch",
            json!({ "name": "a", "ttl": "1h", "at": "-5m" }),
        ),
        call("delete_branch", json!({ "name": "main" })),
        call("reset_branch", json!({ "name": "main", "from": "a" })),
        call("branch_info", json!({ "name": "main" })),
        call(
            "query_sql",
            json!({ "branch": "main", "sql": "SELECT 1", "max_rows": 1 }),
        ),
        call(
            "query_sql",
            json!({ "branch": "main", "sql": "DELETE FROM t" }),
        ),
        call("schema_diff", json!({ "branch": "a" })),
        json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }, 5]),
    ]
    .map(|m| m.to_string().into_bytes());
    let pieces: [&[u8]; 14] = [
        b"null",
        b"{}",
        b"[]",
        b"-1",
        b"1e999",
        b"\"",
        b"\\u0000",
        b"\xff",
        b"{",
        b"}",
        b",",
        b"\"id\":3,",
        b"main",
        b"\r",
    ];
    let fake = Fake::default();
    let mcp = McpServer::new(Box::new(fake.clone()));
    let mut numbers = Numbers(0x9E37_79B9_7F4A_7C15);
    let mut input = Vec::new();
    for _ in 0..4000 {
        let mut line = good[numbers.below(good.len())].clone();
        for _ in 0..numbers.below(4) {
            let at = numbers.below(line.len() + 1);
            match numbers.below(4) {
                0 => line.truncate(at),
                1 => {
                    let end = (at + numbers.below(12)).min(line.len());
                    line.drain(at..end);
                }
                2 if at < line.len() => line[at] = numbers.below(256) as u8,
                _ => {
                    let piece = pieces[numbers.below(pieces.len())];
                    line.splice(at..at, piece.iter().copied());
                }
            }
        }
        line.retain(|b| *b != b'\n');
        let answer = mcp.handle(&line);
        match &answer {
            Some(Value::Array(batch)) => {
                assert!(!batch.is_empty());
                batch.iter().for_each(check_answer);
            }
            Some(one) => check_answer(one),
            // Only a notification, or an answer, goes without one.
            None if line.trim_ascii().is_empty() => {}
            None => {
                let message: Value = serde_json::from_slice(&line).unwrap();
                let all = message.as_array().cloned().unwrap_or(vec![message]);
                for m in all {
                    let has_answer = m.get("result").or(m.get("error")).is_some();
                    assert!(m.get("id").is_none() || has_answer, "{m}");
                }
            }
        }
        if line.is_empty() || !line.trim_ascii().is_empty() {
            input.extend_from_slice(&line);
            input.push(b'\n');
        }
    }
    // The same through the stream: every line that comes out is a whole message.
    let mut output = Vec::new();
    mcp.serve(&input[..], &mut output).unwrap();
    let mut answers = 0;
    for line in output.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        serde_json::from_slice::<Value>(line).unwrap();
        answers += 1;
    }
    assert!(answers > 1000, "{answers}");
    // Its password would get around the protection.
    let info = call("branch_info", json!({ "name": "main" })).to_string();
    let info = mcp.handle(info.as_bytes()).unwrap().to_string();
    assert!(!info.contains(SECRET));
    let changed = fake.0.lock().unwrap();
    assert!(!changed.iter().any(|name| name == "main"), "{changed:?}");
}

#[test]
fn debug_output_has_no_secrets() {
    let shown = format!("{:?}", Fake::branch("dev"));
    assert!(shown.contains("dev") && !shown.contains(SECRET), "{shown}");
    let target = kvist_db::cli::Target::Remote {
        url: format!("http://u:{SECRET}@h"),
        api_key: Some(SECRET.into()),
        project: Some("p".into()),
    };
    let shown = format!("{target:?}");
    assert!(shown.contains('p') && !shown.contains(SECRET), "{shown}");
}
