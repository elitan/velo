//! Runs what README.md and docs/ tell people to run, and compares the options, variables, tools
//! and links they mention with the code. If a test fails, either the docs or the code is wrong.

mod common;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{BIN, Server, connect};
use futures_util::{SinkExt, TryStreamExt};
use kvist_db::cli::{USAGE, parse_args};
use serde_json::Value;
use tokio_postgres::SimpleQueryMessage;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    let path = root().join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// README.md and the pages in docs/, except the one about the web framework.
fn pages() -> Vec<(String, String)> {
    let mut names = vec!["README.md".to_string()];
    for entry in std::fs::read_dir(root().join("docs")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if name.ends_with(".md") && name != "northstack.md" {
            names.push(format!("docs/{name}"));
        }
    }
    names.sort();
    assert!(names.len() > 5, "{names:?}");
    names
        .into_iter()
        .map(|name| (name.clone(), read(&name)))
        .collect()
}

/// The code blocks in `text` that are marked as `language`.
fn blocks(text: &str, language: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut block: Option<(bool, String)> = None;
    for line in text.lines() {
        match (&mut block, line.trim_start().strip_prefix("```")) {
            (None, Some(mark)) => block = Some((mark.trim() == language, String::new())),
            (Some(_), Some(_)) => {
                let (wanted, code) = block.take().unwrap();
                found.extend(wanted.then_some(code));
            }
            (Some((_, code)), None) => {
                code.push_str(line);
                code.push('\n');
            }
            (None, None) => {}
        }
    }
    assert!(block.is_none(), "a code block is not closed");
    found
}

/// The part of `text` below `heading`, up to the next heading of any level.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text
        .find(&format!("\n{heading}\n"))
        .unwrap_or_else(|| panic!("no section {heading}"));
    let body = &text[start + heading.len() + 2..];
    &body[..body.find("\n#").unwrap_or(body.len())]
}

/// Every `prefix` in `text` with the `more` characters after it.
fn words(text: &str, prefix: &str, more: impl Fn(char) -> bool) -> BTreeSet<String> {
    text.match_indices(prefix)
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| more(c) || c.is_alphanumeric()))
        .map(|(at, _)| {
            let rest = &text[at + prefix.len()..];
            let end = rest.find(|c| !more(c)).unwrap_or(rest.len());
            format!("{prefix}{}", &rest[..end])
        })
        .filter(|word| word != prefix)
        .collect()
}

fn options(text: &str) -> BTreeSet<String> {
    words(text, "--", |c| c.is_ascii_lowercase() || c == '-')
}

fn variables(text: &str) -> BTreeSet<String> {
    words(text, "KVIST_", |c| {
        c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'
    })
}

/// The arguments of every complete `kvistdb` command in `text`.
fn kvistdb_commands(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        for (at, name) in line.match_indices("kvistdb ") {
            let rest = &line[at + name.len()..];
            let is_command = ["--", "branch ", "import ", "mcp"]
                .iter()
                .any(|s| rest.starts_with(s));
            if !is_command || line[..at].ends_with(|c: char| c.is_alphanumeric() || c == '-') {
                continue;
            }
            let rest = rest.split(['"', '`', ')']).next().unwrap();
            let args = rest.split(" #").next().unwrap().trim();
            // The name of a command in a sentence, such as `kvistdb branch exec`.
            let only_named = args.split(' ').count() == 2 && args != "branch list";
            if !only_named || args.starts_with("--") {
                found.push(args.to_string());
            }
        }
    }
    found
}

#[test]
fn documented_commands_and_options_exist() {
    let pages = pages();
    let mut commands = 0;
    for (page, text) in &pages {
        for command in kvistdb_commands(text) {
            commands += 1;
            let args = command.split_whitespace().map(OsString::from);
            if let Err(e) = parse_args(args, |_| None) {
                panic!("{page}: `kvistdb {command}`: {e}");
            }
        }
    }
    assert!(commands >= 25, "only found {commands} commands");

    let source = read("crates/kvist-db/src/cli/args.rs");
    let (code, _) = source.split_once("#[cfg(test)]").unwrap();
    let (_, parser) = code.split_once("pub fn parse_args").unwrap();
    let accepted = options(parser);
    assert!(accepted.contains("--retention-hours"), "{accepted:?}");
    let mut in_help = options(USAGE);
    assert!(in_help.remove("--help"));
    let mut accepted_without_help = accepted.clone();
    accepted_without_help.remove("--help");
    assert_eq!(in_help, accepted_without_help, "help and parser differ");

    let all: String = pages.iter().map(|(_, text)| text.as_str()).collect();
    let missing: Vec<_> = in_help.difference(&options(&all)).cloned().collect();
    assert!(missing.is_empty(), "not in README.md or docs/: {missing:?}");
}

#[test]
fn help_works_for_every_command() {
    let help = |args: &[&str]| {
        let out = Command::new(BIN).args(args).arg("--help").output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = help(&[]);
    assert_eq!(text.trim(), USAGE.trim());
    let actions = [
        "create", "list", "url", "info", "diff", "reset", "delete", "sync", "exec",
    ];
    let branching = read("docs/branching.md");
    for action in actions {
        assert_eq!(help(&["branch", action]), text);
        let command = format!("kvistdb branch {action}");
        assert!(text.contains(&command), "{command} is not in the help");
        assert!(branching.contains(&command), "{command} is not documented");
    }
    assert_eq!(help(&["mcp"]), text);
    assert_eq!(help(&["import"]), text);
}

fn source_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            source_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn documented_environment_variables_exist() {
    let mut files = Vec::new();
    source_files(&root().join("server/src"), &mut files);
    for entry in std::fs::read_dir(root().join("crates")).unwrap() {
        source_files(&entry.unwrap().path().join("src"), &mut files);
    }
    let mut in_code = BTreeSet::new();
    for file in files {
        let text = std::fs::read_to_string(file).unwrap();
        // Only names in quotes: the code reads those.
        for name in variables(&text) {
            if text.contains(&format!("\"{name}\"")) {
                in_code.insert(name);
            }
        }
    }
    let installer = read("scripts/install.sh");
    for name in ["KVIST_VERSION", "KVIST_INSTALL_DIR"] {
        assert!(installer.contains(&format!("${{{name}")), "{name}");
        in_code.insert(name.into());
    }
    let docs: String = pages().iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(variables(&docs), in_code, "docs (left) and code differ");
    let example = variables(&read(".env.example"));
    let unknown: Vec<_> = example.difference(&in_code).collect();
    assert!(unknown.is_empty(), ".env.example has {unknown:?}");
}

/// The `#anchor` GitHub gives a heading.
fn anchor(heading: &str) -> String {
    let keep = |c: &char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_');
    let text = heading.trim().to_lowercase();
    let text: String = text.chars().filter(keep).collect();
    text.replace(' ', "-")
}

/// `text` without code blocks and inline code.
fn prose(text: &str) -> String {
    let mut out = String::new();
    let mut in_block = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_block = !in_block;
        } else if !in_block {
            let parts = line.split('`').enumerate();
            out.extend(parts.filter(|(i, _)| i % 2 == 0).map(|(_, part)| part));
            out.push('\n');
        }
    }
    out
}

fn anchors(text: &str) -> BTreeSet<String> {
    let mut in_block = false;
    let mut found = BTreeSet::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_block = !in_block;
        } else if !in_block && line.starts_with('#') {
            found.insert(anchor(line.trim_start_matches('#')));
        }
    }
    found
}

#[test]
fn links_point_to_files_and_headings_that_exist() {
    let mut names: Vec<String> = pages().into_iter().map(|(name, _)| name).collect();
    names.extend(["docs/northstack.md", "packages/README.md"].map(String::from));
    names.push("packages/orm-compat/README.md".into());
    let mut links = 0;
    let mut broken = Vec::new();
    for name in names {
        let text = prose(&read(&name));
        let targets = ["](", "href=\"", "src=\"", "srcset=\""]
            .iter()
            .flat_map(|start| text.split(start).skip(1))
            .map(|rest| rest.split([')', '"', ' ']).next().unwrap());
        for link in targets.filter(|link| !link.contains(':')) {
            links += 1;
            let (path, heading) = link.split_once('#').unwrap_or((link, ""));
            let file = if path.is_empty() {
                root().join(&name)
            } else {
                root().join(&name).parent().unwrap().join(path)
            };
            let has_heading = || {
                let text = std::fs::read_to_string(&file).unwrap();
                heading.is_empty() || anchors(&text).contains(heading)
            };
            let is_page = file.extension().is_some_and(|e| e == "md");
            if !file.exists() || (is_page && !has_heading()) {
                broken.push(format!("{name}: {link}"));
            }
        }
    }
    assert!(links > 30, "only found {links} links");
    assert!(broken.is_empty(), "{broken:#?}");
}

#[test]
fn documented_mcp_tools_exist() {
    let srv = Server::start("doc-mcp", &[]);
    let mut mcp = Command::new(BIN)
        .args(["mcp", "--data-dir"])
        .arg(&srv.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    writeln!(mcp.stdin.take().unwrap(), "{request}").unwrap();
    let out = mcp.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let tools = answer["result"]["tools"].as_array().unwrap();
    let tools: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();

    let page = read("docs/branching.md");
    let rows = section(&page, "## Tools for AI agents").lines();
    let documented: BTreeSet<&str> = rows
        .filter_map(|row| row.strip_prefix("| `")?.split('`').next())
        .collect();
    assert_eq!(documented, tools, "docs (left) and code differ");
}

/// Split a code block into statements, without comments.
fn statements(sql: &str) -> Vec<String> {
    let lines = sql.lines().map(|l| l.split("--").next().unwrap().trim());
    let sql = lines.collect::<Vec<_>>().join(" ");
    // The body of a function between `$$` has its own semicolons.
    let mut parts = vec![String::new()];
    for (i, text) in sql.split("$$").enumerate() {
        if i % 2 == 1 {
            parts.last_mut().unwrap().push_str(&format!("$${text}$$"));
            continue;
        }
        let mut pieces = text.split(';');
        parts.last_mut().unwrap().push_str(pieces.next().unwrap());
        parts.extend(pieces.map(String::from));
    }
    let parts = parts.into_iter().map(|s| s.trim().to_string());
    parts.filter(|s| !s.is_empty()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn documented_sql_runs() {
    let srv = Server::start("doc-sql", &[]);
    let db = connect(&srv.branch(&["url", "main"])).await.unwrap();
    db.batch_execute(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
         INSERT INTO users VALUES (1, 'Ada');
         CREATE TABLE docs (id INT PRIMARY KEY, title TEXT, body TEXT, embedding VECTOR(3));
         INSERT INTO docs VALUES
           (1, 'Branches', 'Kvist has instant branching', '[0.1, 0.9, 0.1]'),
           (2, 'Cooking', 'How to boil an egg', '[0.9, 0.1, 0.1]');",
    )
    .await
    .unwrap();
    let commit = db.simple_query("SELECT kvist_current_commit()").await;
    let commit = first_value(&commit.unwrap()).unwrap();

    let mut ran = 0;
    for block in blocks(&read("docs/sql.md"), "sql") {
        for sql in statements(&block) {
            ran += 1;
            // This server has no history from five minutes ago, and other commit ids.
            let sql = sql
                .replace("AS OF '-5m'", "AS OF '-0s'")
                .replace("as_of_commit = 42", &format!("as_of_commit = {commit}"));
            if sql.contains("FROM STDIN") {
                let sink = db.copy_in::<_, &[u8]>(&sql).await;
                let mut sink = Box::pin(sink.unwrap_or_else(|e| panic!("{sql}: {e:?}")));
                let csv = "price,quantity\n2.50,2\n\"3.00\",3\n";
                sink.send(csv.as_bytes()).await.unwrap();
                assert_eq!(sink.as_mut().finish().await.unwrap(), 2);
            } else if sql.contains("TO STDOUT") {
                let rows = db.copy_out(&sql).await;
                let rows = rows.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                let rows: Vec<_> = rows.try_collect().await.unwrap();
                assert_eq!(rows.concat(), b"id,total\n1,5.00\n2,9.00\n");
            } else {
                let got = db.simple_query(&sql).await;
                let got = got.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                let is_query = sql.starts_with("SELECT");
                assert!(!is_query || first_value(&got).is_some(), "{sql}: no rows");
            }
        }
    }
    assert!(ran >= 20, "only found {ran} statements");

    // The sequence, the enum and the generated column gave what the page says.
    let sql =
        "SELECT string_agg(invoice || ' ' || state::text || ' ' || total::text, ', ' ORDER BY id)
               FROM orders";
    let got = db.simple_query(sql).await.unwrap();
    assert_eq!(
        first_value(&got).as_deref(),
        Some("5000 open 5.00, 5010 open 9.00")
    );
}

fn first_value(messages: &[SimpleQueryMessage]) -> Option<String> {
    messages.iter().find_map(|m| match m {
        SimpleQueryMessage::Row(row) => row.get(0).map(String::from),
        _ => None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn known_gaps_are_still_gaps() {
    let srv = Server::start("doc-gaps", &[]);
    let db = connect(&srv.branch(&["url", "main"])).await.unwrap();
    db.batch_execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)")
        .await
        .unwrap();
    for sql in [
        "CREATE EXTENSION hstore",
        "CREATE TRIGGER a BEFORE INSERT ON t EXECUTE FUNCTION f()",
        "CREATE DOMAIN d AS INT",
        "CREATE TABLE c AS SELECT * FROM t",
        "CREATE TEMP TABLE c (id INT)",
        "CREATE MATERIALIZED VIEW m AS SELECT * FROM t",
        "CREATE TABLE p (id INT) PARTITION BY RANGE (id)",
        "CREATE ROLE r",
        "DO 'BEGIN END'",
        "PREPARE p AS SELECT 1",
        "DECLARE c CURSOR FOR SELECT 1",
        "SELECT * FROM t NATURAL JOIN t u",
        "SELECT v, COUNT(*) FROM t GROUP BY ROLLUP (v)",
        "CREATE TABLE c (at TIME)",
        "CREATE TABLE c (ip INET)",
        "CREATE INDEX i ON t USING hash (v)",
        "CREATE INDEX i ON t USING gist (v)",
        "SELECT ST_MakePoint(1, 2, 3)",
        "SELECT ST_Buffer('POINT(1 2)'::geometry, 1)",
        "SELECT uuid_generate_v1()",
        "SELECT crypt('a', 'b')",
        "SELECT to_char(now(), 'YYYY')",
        "SELECT to_tsvector('german', 'Haus')",
    ] {
        let Err(e) = db.simple_query(sql).await else {
            panic!("`{sql}` works now: update docs/compatibility.md");
        };
        // Refused by the server, not a lost connection.
        assert!(e.as_db_error().is_some(), "{sql}: {e:?}");
    }
    let binary = db.copy_out("COPY t TO STDOUT WITH (FORMAT binary)").await;
    assert!(binary.err().unwrap().as_db_error().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn documented_branch_commands_run() {
    let srv = Server::start("doc-branch", &[]);
    let db = connect(&srv.branch(&["url", "main"])).await.unwrap();
    db.batch_execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)")
        .await
        .unwrap();
    // `--at` has millisecond precision.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let before = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    db.batch_execute("DELETE FROM t").await.unwrap();
    let past = format!("SELECT COUNT(*) FROM t AS OF '{before}'");
    let past = db.simple_query(&past).await.unwrap();
    assert_eq!(first_value(&past).as_deref(), Some("3"));

    let page = read("docs/branching.md");
    let blocks = blocks(section(&page, "## Commands"), "sh");
    assert_eq!(blocks.len(), 2);
    for block in &blocks {
        for command in kvistdb_commands(block) {
            // This server did not run five minutes ago yet.
            let command = command.replace("--at -5m", &format!("--at {before}"));
            let args: Vec<&str> = command.split_whitespace().skip(1).collect();
            let out = srv.branch(&args);
            if command == "branch create agent_1" {
                let agent = connect(&out).await.unwrap();
                agent
                    .batch_execute("INSERT INTO t VALUES (4)")
                    .await
                    .unwrap();
                assert_eq!(common::count(&db).await, 0);
            }
        }
        if block == &blocks[0] {
            // What `agent_1` changed stayed on its branch.
            assert_eq!(common::count(&db).await, 0);
            srv.branch(&["delete", "before"]);
        }
    }
    // The second block undid the mistake on `main`.
    let db = connect(&srv.branch(&["url", "main"])).await.unwrap();
    assert_eq!(common::count(&db).await, 3);

    // The README's way to test on a throwaway branch.
    let check = r#"test "$KVIST_BRANCH" = task_1 && test -n "$DATABASE_URL" && exit 3"#;
    let options = ["exec", "task_1", "--ephemeral", "--ttl", "1h", "--json"];
    let out = Command::new(BIN)
        .arg("branch")
        .args(options)
        .arg("--data-dir")
        .arg(&srv.dir)
        .args(["--", "sh", "-c", check])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "the exit code is passed on");
    serde_json::from_slice::<Value>(&out.stdout).expect("--json prints a report");

    srv.branch(&["create", "short", "--ttl", "1s"]);
    let deadline = Instant::now() + Duration::from_secs(8);
    while srv.branch(&["list"]).contains("short") {
        assert!(Instant::now() < deadline, "the branch did not expire");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!srv.branch(&["list"]).contains("task_1"));
}
