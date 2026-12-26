//! `kvistdb branch sync` in real git repositories, and `kvistdb import` with the output of a real
//! `pg_dump`, both against a running `kvistdb`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tokio_postgres::SimpleQueryMessage;

mod common;
use common::{BIN, Server, connect};

fn kvistdb(dir: &Path, data: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command.args(args).arg("--data-dir").arg(data);
    command.current_dir(dir).stdin(Stdio::null());
    for name in [
        "KVIST_URL",
        "KVIST_API_KEY",
        "KVIST_PROJECT",
        "KVIST_BRANCH",
    ] {
        command.env_remove(name);
    }
    command
}

fn text(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).trim().to_string()
}

fn succeeded(out: &Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

fn failed(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    text(&out.stderr)
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
}

struct Project {
    server: Server,
    files: tempfile::TempDir,
}

impl Project {
    /// A server, and a git repository on `main`.
    fn new(name: &str) -> Self {
        let files = tempfile::tempdir().unwrap();
        let this = Self {
            server: Server::start(name, &[]),
            files,
        };
        std::fs::create_dir(this.repo()).unwrap();
        git(&this.repo(), &["init", "-q", "-b", "main"]);
        this
    }

    fn repo(&self) -> PathBuf {
        self.files.path().join("repo")
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        kvistdb(dir, &self.server.dir, args).output().unwrap()
    }

    fn json(&self, dir: &Path, args: &[&str]) -> Value {
        let out = succeeded(&self.run(dir, &[args, &["--json"]].concat()));
        serde_json::from_str(&out).unwrap()
    }
}

/// The first column of the rows, each with a line break after it.
async fn rows(url: &str, sql: &str) -> Vec<String> {
    let messages = connect(url).await.unwrap().simple_query(sql).await;
    let messages = messages.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let row = |m| match m {
        SimpleQueryMessage::Row(row) => Some(row.get(0).unwrap_or("NULL").to_string()),
        _ => None,
    };
    messages.into_iter().filter_map(row).collect()
}

async fn run_sql(url: &str, sql: &str) {
    let client = connect(url).await.unwrap();
    client.batch_execute(sql).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_worktree_gets_its_own_branch() {
    let project = Project::new("sync");
    let repo = project.repo();
    let main = project.server.branch(&["url", "main"]);
    run_sql(
        &main,
        "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)",
    )
    .await;

    // Also before the first commit. `main` belongs to `main`, and sync never resets it.
    assert_eq!(succeeded(&project.run(&repo, &["branch", "sync"])), main);
    let e = failed(&project.run(&repo, &["branch", "sync", "--reset"]));
    assert!(e.contains("cannot reset main to itself"), "{e}");
    project.server.branch(&["create", "dev"]);
    let args = ["branch", "sync", "--reset", "--parent", "dev"];
    let e = failed(&project.run(&repo, &args));
    assert!(e.contains("protected"), "{e}");

    git(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
    let tree = project.files.path().join("tree");
    let path = tree.to_str().unwrap();
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "Feature/ABC-1", path],
    );

    let status = project.json(&tree, &["branch", "sync", "--status"]);
    let expected = json!({
        "name": "feature-abc-1", "gitBranch": "Feature/ABC-1", "exists": false,
        "matchesGitBranch": false, "branch": null,
    });
    assert_eq!(status, expected);
    assert_eq!(project.server.branch(&["list"]), "dev\nmain");

    // A new branch, with the connection string in the .env file of the worktree.
    let env = tree.join(".env");
    std::fs::write(&env, "# mine\nA='1'\nDATABASE_URL=\"old\" # db\n").unwrap();
    let sync = ["branch", "sync", "--ttl", "2h", "--env-file", ".env"];
    let made = project.json(&tree, &sync);
    let url = made["url"].as_str().unwrap().to_string();
    assert_eq!(made["name"], "feature-abc-1");
    assert_eq!(made["gitBranch"], "Feature/ABC-1");
    assert_eq!(
        (&made["created"], &made["reset"]),
        (&json!(true), &json!(false))
    );
    assert!(made["expiresAt"].is_string());
    let written = std::fs::read_to_string(&env).unwrap();
    let expected = format!("# mine\nA='1'\nDATABASE_URL={url} # db\nKVIST_BRANCH=feature-abc-1\n");
    assert_eq!(written, expected);

    // Again: the same branch with its data, and the same file.
    run_sql(&url, "INSERT INTO t VALUES (2)").await;
    let out = project.run(&tree, &sync);
    assert_eq!(succeeded(&out), url);
    let said = text(&out.stderr);
    assert!(said.contains("existing branch feature-abc-1"), "{said}");
    assert!(!said.contains("postgres"), "{said}");
    assert_eq!(std::fs::read_to_string(&env).unwrap(), expected);
    assert_eq!(rows(&url, "SELECT id FROM t ORDER BY id").await, ["1", "2"]);
    assert_eq!(rows(&main, "SELECT id FROM t").await, ["1"]);

    let look = ["branch", "sync", "--status", "--env-file", ".env"];
    let status = project.json(&tree, &look);
    assert_eq!(status["exists"], true);
    assert_eq!(status["matchesGitBranch"], true);
    assert_eq!(status["envFile"]["upToDate"], true);
    assert!(!status.to_string().contains("postgres"), "{status}");
    std::fs::write(
        &env,
        expected.replace("KVIST_BRANCH=feature-abc-1", "KVIST_BRANCH=x"),
    )
    .unwrap();
    let shown = succeeded(&project.run(&tree, &look));
    assert!(shown.contains("set to x"), "{shown}");

    // A fresh copy of the parent, with the same connection string.
    let again = project.json(&tree, &["branch", "sync", "--reset"]);
    assert_eq!(
        (&again["created"], &again["reset"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(again["url"], url);
    assert_eq!(rows(&url, "SELECT id FROM t").await, ["1"]);

    let named = [
        "branch",
        "sync",
        "--name",
        "Other/Thing",
        "--parent",
        "Feature/ABC-1",
    ];
    assert_eq!(project.json(&tree, &named)["name"], "other-thing");
    let status = project.json(&tree, &[&named[..], &["--status"]].concat());
    assert_eq!(
        (&status["exists"], &status["matchesGitBranch"]),
        (&json!(true), &json!(false))
    );
}

#[test]
fn sync_changes_nothing_when_it_cannot_finish() {
    let project = Project::new("sync-errors");
    let repo = project.repo();
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
    let sync = |more: &[&str]| project.run(&repo, &[&["branch", "sync"], more].concat());

    git(&repo, &["checkout", "-q", "--detach"]);
    assert!(failed(&sync(&[])).contains("detached HEAD"));
    let e = failed(&project.run(project.files.path(), &["branch", "sync"]));
    assert!(e.contains("not a git repository"), "{e}");

    git(&repo, &["checkout", "-q", "-b", "work"]);
    std::os::unix::fs::symlink("elsewhere", repo.join("link")).unwrap();
    for file in ["link", "no/.env", "."] {
        failed(&sync(&["--env-file", file]));
    }
    let e = failed(&sync(&["--parent", "nope"]));
    assert!(e.contains("nope"), "{e}");
    let e = failed(&sync(&["--parent", "nope", "--json"]));
    assert!(serde_json::from_str::<Value>(&e).unwrap()["error"].is_string());
    assert_eq!(project.server.branch(&["list"]), "main");
}

const DUMP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pg_dump.sql");

/// The end of a dump, where the triggers are.
const TRIGGER_DUMP: &str = "SELECT pg_catalog.set_config('search_path', '', false);

CREATE FUNCTION public.touch() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  NEW.touched := true;
  RETURN NEW;
END $$;

CREATE TABLE public.t (
    id integer NOT NULL,
    touched boolean
);

COPY public.t (id, touched) FROM stdin;
1\t\\N
\\.

ALTER TABLE ONLY public.t
    ADD CONSTRAINT t_pkey PRIMARY KEY (id);

CREATE TRIGGER touch BEFORE UPDATE ON public.t FOR EACH ROW WHEN ((old.id > 0)) EXECUTE FUNCTION public.touch();
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_triggers() {
    let project = Project::new("import-triggers");
    let repo = project.repo();
    let dump = repo.join("dump.sql");
    std::fs::write(&dump, TRIGGER_DUMP).unwrap();
    let dump = dump.to_str().unwrap();
    succeeded(&project.run(&repo, &["import", dump, "--branch", "main"]));
    let url = project.server.branch(&["url", "main"]);
    let sql = "SELECT touched::text FROM t";
    assert_eq!(rows(&url, sql).await, ["NULL"]);
    let sql = "UPDATE t SET id = 2 RETURNING touched::text";
    assert_eq!(rows(&url, sql).await, ["true"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_a_real_dump() {
    let project = Project::new("import");
    let repo = project.repo();
    let data = &project.server.dir;

    // Into the branch of the git branch, which must exist.
    git(&repo, &["checkout", "-q", "-b", "Move/It"]);
    let e = failed(&project.run(&repo, &["import", DUMP]));
    assert!(e.contains("move-it") && e.contains("branch sync"), "{e}");
    let url = succeeded(&project.run(&repo, &["branch", "sync"]));
    let done = project.json(&repo, &["import", DUMP]);
    assert_eq!(done["branch"], "move-it");
    assert_eq!(done["copy_rows"], 25);
    assert!(done["duration_ms"].is_u64());
    let skipped: Vec<&str> = (done["warnings"].as_array().unwrap().iter())
        .map(|w| w["skipped"].as_str().unwrap())
        .collect();
    let expected = [
        "ALTER ... OWNER TO",
        "COMMENT ON EXTENSION",
        "ALTER DEFAULT PRIVILEGES",
    ];
    assert_eq!(skipped, expected);

    for (sql, expected) in [
        ("SELECT count(*) FROM billing.orders", &["20"][..]),
        (
            "SELECT extname FROM pg_extension ORDER BY 1",
            &["pgcrypto", "plpgsql"],
        ),
        ("SELECT sum(dbl)::text FROM billing.orders", &["420.00"]),
        (
            "SELECT name FROM users ORDER BY id",
            &["tab\tnl\nback\\slash;", "\\.", "åäö'"],
        ),
        (
            "SELECT m::text FROM users ORDER BY id",
            &["it's bad; really", "NULL", "ok"],
        ),
        ("SELECT data->>'a' FROM users WHERE id = 1", &["$$;"]),
        ("SELECT tags[1] FROM users WHERE id = 1", &["x;y"]),
        (
            "SELECT s::text FROM v ORDER BY s",
            &["63.00", "70.00", "77.00"],
        ),
        ("INSERT INTO users (name) VALUES ('n') RETURNING id", &["4"]),
        (
            "INSERT INTO billing.orders (user_id) VALUES (4) RETURNING id",
            &["21"],
        ),
        (
            "SELECT body FROM notes ORDER BY id",
            &[
                "BEGIN; -- not a comment\n  PERFORM 'it''s $$ here';\nEND;",
                "a;b",
                "it's;\n",
                "two\nlines; \"quoted\"",
                "NULL",
            ],
        ),
    ] {
        assert_eq!(rows(&url, sql).await, expected, "{sql}");
    }
    // The keys came along.
    let client = connect(&url).await.unwrap();
    let orphan = "INSERT INTO billing.orders (user_id) VALUES (99)";
    assert!(client.batch_execute(orphan).await.is_err());

    // Without git it is not clear which branch is meant, so not `main`.
    let mut command = kvistdb(&repo, data, &["import", DUMP]);
    let e = failed(&command.env("PATH", "").output().unwrap());
    assert!(e.contains("pass --branch"), "{e}");

    // From standard input, with a connection string.
    let other = project.server.branch(&["create", "other"]);
    let mut command = Command::new(BIN);
    command
        .args(["import", "-", "--url", &other])
        .current_dir(&repo);
    command.stdin(std::fs::File::open(DUMP).unwrap());
    let out = command.output().unwrap();
    let said = succeeded(&out);
    assert!(said.contains("25 rows copied"), "{said}");
    let warned = text(&out.stderr);
    assert!(
        warned.contains("Skipped ALTER ... OWNER TO (6 times, first on line "),
        "{warned}"
    );
    assert_eq!(rows(&other, "SELECT count(*) FROM users").await, ["3"]);

    // KVIST_BRANCH is set in `branch exec`, and wins over the git branch.
    project.server.branch(&["create", "third"]);
    let mut command = kvistdb(&repo, data, &["import", DUMP, "--json"]);
    let out = command.env("KVIST_BRANCH", "third").output().unwrap();
    let done: Value = serde_json::from_str(&succeeded(&out)).unwrap();
    assert_eq!(done["branch"], "third");

    project.server.branch(&["create", "strict"]);
    let args = ["import", DUMP, "--strict", "--branch", "strict"];
    let e = failed(&project.run(&repo, &args));
    assert!(e.contains("pg_dump.sql:5: "), "{e}");
}

/// Such dumps have extensions that Kvist does not know, and can leave out the schema of the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_the_extensions_of_a_hosted_database() {
    let project = Project::new("import-extensions");
    let script = project.files.path().join("dump.sql");
    let sql = r#"BEGIN;
CREATE EXTENSION IF NOT EXISTS "pg_stat_statements" WITH SCHEMA "extensions";
CREATE EXTENSION IF NOT EXISTS "uuid-ossp" WITH SCHEMA "extensions";
CREATE EXTENSION IF NOT EXISTS vector;
COMMENT ON EXTENSION vector IS 'x';
CREATE TABLE docs (id INT PRIMARY KEY, v VECTOR(3), t TEXT);
CREATE UNIQUE INDEX docs_t ON docs USING btree (t) INCLUDE (id);
COMMIT;
"#;
    std::fs::write(&script, sql).unwrap();
    let script = script.to_str().unwrap();
    let done = project.json(
        project.files.path(),
        &["import", script, "--branch", "main"],
    );
    assert_eq!(done["warnings"].as_array().unwrap().len(), 2, "{done}");
    let url = project.server.branch(&["url", "main"]);
    for (sql, expected) in [
        (
            "SELECT extname || ' ' || nspname FROM pg_extension e
             JOIN pg_namespace n ON n.oid = e.extnamespace ORDER BY 1",
            &[
                "plpgsql pg_catalog",
                "uuid-ossp extensions",
                "vector public",
            ][..],
        ),
        (
            "SELECT pg_get_indexdef('docs_t'::regclass)",
            &["CREATE UNIQUE INDEX docs_t ON public.docs USING btree (t) INCLUDE (id)"],
        ),
    ] {
        assert_eq!(rows(&url, sql).await, expected, "{sql}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_have_the_line_and_say_what_was_kept() {
    let project = Project::new("import-errors");
    let import = |sql: &[u8], more: &[&str]| {
        let args = [&["import", "-", "--branch", "main"], more].concat();
        let mut command = kvistdb(project.files.path(), &project.server.dir, &args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        // It may stop reading at an error.
        let _ = child.stdin.take().unwrap().write_all(sql);
        child.wait_with_output().unwrap()
    };
    succeeded(&import(b"CREATE TABLE t (id INT PRIMARY KEY, v TEXT)", &[]));
    let begin = "BEGIN;\nINSERT INTO t VALUES (50, 'x');\n";
    for (script, line, message) in [
        (
            "SELECT 1;\n\n-- x\nSELECT\n nope;",
            4,
            "The statement before it ran on main",
        ),
        (
            "COPY t FROM stdin;\n1\ta\nx\tb\n\\.\n",
            3,
            "[22P02]. Nothing was imported",
        ),
        ("COPY nope FROM stdin;\n1\ta\n\\.\n", 1, "COPY: "),
        ("COPY t FROM stdin;\n1\ta\n", 2, "is the file complete?"),
        (
            "SELECT 1;\nINSERT INTO t VALUES (9, 'a",
            2,
            "is the file complete?",
        ),
        (
            "CREATE TRIGGER a BEFORE INSERT ON t EXECUTE FUNCTION f();",
            1,
            "CREATE TRIGGER: ",
        ),
        ("\n\\i other.sql\n", 2, "psql command"),
        (
            "",
            1,
            "there is no SQL in it; did pg_dump fail? Nothing was imported",
        ),
        (
            "-- PostgreSQL database dump\n\nSELECT 1;\n",
            3,
            "did pg_dump fail? The statement",
        ),
        (
            "\\connect a\n\\connect - b\nSELECT 1;\n\\connect c\n",
            4,
            "more than one database",
        ),
        (
            "COPY t FROM stdin;\n1\ta\\\nb\\\nc\nx\t2\n\\.\n",
            5,
            "[22P02]",
        ),
        (
            "COPY t FROM stdin CSV;\n1,a\n2,\"a\nb\"\nx,2\n\\.\n",
            5,
            "[22P02]",
        ),
        ("SET client_encoding = 'LATIN1';", 1, "UTF-8"),
        (
            begin,
            1,
            "no COMMIT. The transaction from line 1 was rolled back",
        ),
        (
            &format!("{begin}SELECT nope;"),
            3,
            "The transaction from line 1 was rolled back",
        ),
    ] {
        let e = failed(&import(script.as_bytes(), &[]));
        assert!(
            e.contains(&format!("standard input:{line}: ")),
            "{script}: {e}"
        );
        assert!(e.contains(message), "{script}: {e}");
    }
    let e = failed(&import(
        b"SELECT 1;\nSELECT 'hunter2' FROM nope;",
        &["--json"],
    ));
    let e: Value = serde_json::from_str(&e).unwrap();
    let e = e["error"].as_str().unwrap();
    assert!(e.starts_with("standard input:2: SELECT: "), "{e}");
    assert!(!e.contains("hunter2"), "{e}");
    // A table that is copied in parts, and stops after the first.
    let big = format!("COPY t FROM stdin;\n{}", part_of_a_table(65 << 20));
    let e = failed(&import(big.as_bytes(), &[]));
    let main = project.server.branch(&["url", "main"]);
    let copied = rows(&main, "SELECT count(*) FROM t").await;
    let copied: u64 = copied[0].parse().unwrap();
    let kept = format!("complete? Everything up to line {} is on main", copied + 1);
    assert!(copied > 1000 && e.contains(&kept), "{copied}: {e}");
    run_sql(&main, "DELETE FROM t").await;

    assert_eq!(rows(&main, "SELECT id FROM t").await, [""; 0]);

    let script =
        "BEGIN; INSERT INTO t VALUES (1, 'a'); COMMIT;\r\nCOPY t FROM stdin;\r\n2\tb\r\n\\.\r\n";
    let out = import(script.as_bytes(), &["--strict", "--json"]);
    let done: Value = serde_json::from_str(&succeeded(&out)).unwrap();
    assert_eq!(
        (&done["statements"], &done["copy_rows"]),
        (&json!(4), &json!(1))
    );
    assert_eq!(rows(&main, "SELECT v FROM t ORDER BY id").await, ["a", "b"]);
    assert_eq!(done["skipped"], 0);
}

/// Rows for `t` with about this many bytes.
fn part_of_a_table(bytes: usize) -> String {
    let filler = "x".repeat(10_000);
    let row = |id| format!("{id}\t{filler}\n");
    (100..100 + bytes / filler.len()).map(row).collect()
}

#[test]
fn import_errors_never_show_the_password() {
    for url in [
        "postgresql://postgres:hunter2@127.0.0.1:1/postgres",
        "postgresql://postgres:hunter2@127.0.0.1:port/postgres",
        "postgresql://postgres:hunter2@h/x?hunter2=1",
        "postgres://postgres:hun#ter2?hunter2@h",
        "http://user:hunter2@host",
        "hunter2",
    ] {
        for json in [&[][..], &["--json"]] {
            let mut command = Command::new(BIN);
            command.args(["import", "-", "--url", url]).args(json);
            let out = command.stdin(Stdio::null()).output().unwrap();
            let e = failed(&out);
            assert!(!e.contains("hunter2") && !e.contains("ter2"), "{e}");
        }
    }
}

#[test]
fn import_uses_tls_when_the_connection_string_asks_for_it() {
    let files = tempfile::tempdir().unwrap();
    let path = |name: &str| files.path().join(name).to_str().unwrap().to_string();
    let (key, cert) = (path("key.pem"), path("cert.pem"));
    let script = path("one.sql");
    std::fs::write(&script, "SELECT 1;").unwrap();
    let made = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        ])
        .args(["-subj", "/CN=kvist", "-keyout", &key, "-out", &cert])
        .output()
        .expect("openssl");
    assert!(made.status.success());
    let secure = Server::start("import-tls", &["--tls-cert", &cert, "--tls-key", &key]);
    let plain = Server::start("import-plain", &[]);
    let import = |server: &Server, mode: &str| {
        let url = format!("{}?sslmode={mode}", server.branch(&["url", "main"]));
        let mut command = Command::new(BIN);
        command.args(["import", &script, "--url", &url]);
        command.output().unwrap()
    };
    for mode in ["disable", "prefer", "require"] {
        succeeded(&import(&secure, mode));
    }
    // Nobody signed the certificate.
    failed(&import(&secure, "verify-full"));
    succeeded(&import(&plain, "prefer"));
    failed(&import(&plain, "require"));
}
