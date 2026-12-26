//! Runs the scripts in `pg_parity/*.sql` and compares every answer, with all fields of its errors,
//! to the one PostgreSQL 18 gave, which is in the `.out` file next to it.
//!
//! Each line of a script is one simple query. Lines after it that start with `<` are what the
//! client sends for a `COPY ... FROM STDIN`, one message each. Lines with `--` are comments.
//!
//! With PostgreSQL 18 or later installed, this also checks that the expected answers are right.
//! To record them again: `KVIST_RECORD_PG=1 cargo test -p kvist-db --test pg_parity`.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use kvist_db::KvistDb;
use tokio::sync::watch;
use tokio_postgres::NoTls;

#[path = "common/temp_postgres.rs"]
mod temp_postgres;
use temp_postgres::TempPostgres;

/// Speaks the protocol itself, to see all that a server sends.
struct Client(TcpStream);

impl Client {
    fn connect(port: u16, database: &str) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut c = Self(stream);
        let params = format!("user\0postgres\0database\0{database}\0client_encoding\0UTF8\0\0");
        let mut msg = (params.len() as i32 + 8).to_be_bytes().to_vec();
        msg.extend(196_608_i32.to_be_bytes());
        msg.extend(params.as_bytes());
        c.0.write_all(&msg).unwrap();
        while c.read().0 != b'Z' {}
        c
    }

    fn send(&mut self, kind: u8, body: &[u8]) {
        let mut msg = vec![kind];
        msg.extend((body.len() as i32 + 4).to_be_bytes());
        msg.extend(body);
        self.0.write_all(&msg).unwrap();
    }

    fn read(&mut self) -> (u8, Vec<u8>) {
        let mut head = [0; 5];
        self.0.read_exact(&mut head).unwrap();
        let len = i32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
        let mut body = vec![0; len - 4];
        self.0.read_exact(&mut body).unwrap();
        (head[0], body)
    }

    /// Run one query and write down the answer.
    fn run(&mut self, sql: &str, input: &[Vec<u8>], out: &mut String) {
        self.send(b'Q', &[sql.as_bytes(), b"\0"].concat());
        let mut names = None;
        loop {
            let (kind, body) = self.read();
            // Kvist finds more errors before it sends the names of the columns.
            if let (b'D' | b'C', Some(names)) = (kind, names.take()) {
                writeln!(out, "{names}").unwrap();
            }
            match kind {
                b'Z' if body == b"I" => return,
                b'Z' => return writeln!(out, "in transaction: {}", body[0] as char).unwrap(),
                b'T' => names = Some(column_names(&body).join("|")),
                b'D' => writeln!(out, " {}", values(&body).join("|")).unwrap(),
                b'C' => writeln!(out, "{}", text(&body[..body.len() - 1])).unwrap(),
                b'E' => error(&body, out),
                b'G' => {
                    for part in input {
                        self.send(b'd', part);
                    }
                    self.send(b'c', b"");
                }
                b'H' => writeln!(out, "copy out, {} columns", body[2]).unwrap(),
                b'd' => writeln!(out, " > {}", text(&body)).unwrap(),
                // Notices are not sent for everything.
                b'N' | b'c' | b'I' | b'S' => {}
                other => panic!("unexpected message {}", other as char),
            }
        }
    }
}

fn text(raw: &[u8]) -> String {
    let text = String::from_utf8(raw.to_vec()).unwrap();
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    out
}

fn column_names(mut body: &[u8]) -> Vec<String> {
    let count = usize::from(body[1]);
    body = &body[2..];
    (0..count)
        .map(|_| {
            let end = body.iter().position(|b| *b == 0).unwrap();
            let name = text(&body[..end]);
            body = &body[end + 19..];
            name
        })
        .collect()
}

fn values(mut body: &[u8]) -> Vec<String> {
    let count = usize::from(body[1]);
    body = &body[2..];
    (0..count)
        .map(|_| {
            let len = i32::from_be_bytes(body[..4].try_into().unwrap());
            body = &body[4..];
            let Ok(len) = usize::try_from(len) else {
                return "NULL".into();
            };
            let value = text(&body[..len]);
            body = &body[len..];
            value
        })
        .collect()
}

fn error(body: &[u8], out: &mut String) {
    let fields: Vec<(u8, String)> = (body.split(|b| *b == 0))
        .filter(|f| !f.is_empty())
        .map(|f| (f[0], text(&f[1..])))
        .collect();
    let field = |kind| (fields.iter().find(|f| f.0 == kind)).map(|f| f.1.as_str());
    let code = field(b'C').unwrap();
    // The wording of syntax errors differs.
    let message = if code == "42601" {
        ""
    } else {
        field(b'M').unwrap()
    };
    writeln!(out, "ERROR {code} {message}").unwrap();
    for (kind, name) in [
        (b'D', "detail"),
        (b'H', "hint"),
        (b's', "schema"),
        (b't', "table"),
        (b'c', "column"),
        (b'n', "constraint"),
        (b'W', "context"),
    ] {
        // PostgreSQL also shows the queries that it runs internally.
        let value = field(kind).filter(|v| kind != b'W' || v.starts_with("COPY"));
        if let Some(value) = value.filter(|_| code != "42601") {
            writeln!(out, "  {name}: {value}").unwrap();
        }
    }
}

fn unescape(line: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = line.as_bytes();
    while let [c, tail @ ..] = rest {
        rest = tail;
        if *c != b'\\' {
            out.push(*c);
            continue;
        }
        rest = &tail[1..];
        out.push(match tail[0] {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'\\' => b'\\',
            b'x' => {
                rest = &tail[3..];
                u8::from_str_radix(std::str::from_utf8(&tail[1..3]).unwrap(), 16).unwrap()
            }
            other => panic!("unknown escape \\{}", other as char),
        });
    }
    out
}

/// The script, with the answers of a server after each query.
fn run_script(script: &str, port: u16, database: &str) -> String {
    let mut c = Client::connect(port, database);
    let mut out = String::new();
    let mut lines = script.lines().peekable();
    while let Some(sql) = lines.next() {
        if sql.is_empty() || sql.starts_with("--") {
            writeln!(out, "{sql}").unwrap();
            continue;
        }
        writeln!(out, "# {sql}").unwrap();
        let mut input = Vec::new();
        while let Some(line) = lines.next_if(|l| l.starts_with('<')) {
            input.push(unescape(line.strip_prefix("< ").unwrap_or_default()));
        }
        c.run(sql, &input, &mut out);
    }
    out
}

/// Describes all queries with another answer than expected.
fn differences(what: &str, got: &str, expected: &str) -> String {
    let mut out = String::new();
    let (got, expected) = (got.split("\n# "), expected.split("\n# "));
    assert_eq!(
        got.clone().count(),
        expected.clone().count(),
        "{what}: record it again"
    );
    for (got, expected) in got.zip(expected).filter(|(g, e)| g != e) {
        let expected = expected.split_once('\n').map_or("", |(_, answer)| answer);
        writeln!(out, "{what}: {got}\n--- expected\n{expected}\n").unwrap();
    }
    out
}

struct Kvist {
    port: u16,
    _db: KvistDb,
    _stop: watch::Sender<bool>,
}

async fn start_kvist() -> Kvist {
    let db = KvistDb::open_in_memory().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, mut stopped) = watch::channel(false);
    let server = kvist_wire::PgWireServer::new(db.store().clone());
    tokio::spawn(async move { server.serve_listener(listener, &mut stopped).await });
    Kvist {
        port,
        _db: db,
        _stop: stop,
    }
}

fn postgres_18() -> Option<TempPostgres> {
    let out = Command::new("postgres").arg("--version").output().ok()?;
    let version = String::from_utf8(out.stdout).ok()?;
    let version = version.split_whitespace().nth(2)?;
    let major: u32 = version.split(['.', 'b', 'r', 'd']).next()?.parse().ok()?;
    (major >= 18).then(TempPostgres::start)?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripts_give_the_same_answers_as_postgresql_18() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pg_parity");
    let mut scripts: Vec<_> = (std::fs::read_dir(&dir).unwrap())
        .map(|f| f.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .collect();
    scripts.sort();
    assert!(!scripts.is_empty());
    let pg = postgres_18();
    let record = std::env::var_os("KVIST_RECORD_PG").is_some();
    assert!(pg.is_some() || !record, "needs PostgreSQL 18");
    let mut wrong = String::new();
    for path in scripts {
        let name = path.file_stem().unwrap().to_str().unwrap().to_string();
        let script = std::fs::read_to_string(&path).unwrap();
        let expected = path.with_extension("out");
        if let Some(pg) = &pg {
            let mut admin = Client::connect(pg.port, "postgres");
            admin.run(&format!("CREATE DATABASE {name}"), &[], &mut String::new());
            let answers = run_script(&script, pg.port, &name);
            if record {
                std::fs::write(&expected, answers).unwrap();
            } else {
                let expected = std::fs::read_to_string(&expected).unwrap();
                wrong += &differences(&format!("{name}.sql on PostgreSQL"), &answers, &expected);
            }
        }
        let kvist = start_kvist().await;
        let port = kvist.port;
        let answers = tokio::task::spawn_blocking(move || run_script(&script, port, "postgres"));
        let expected = std::fs::read_to_string(&expected).unwrap();
        wrong += &differences(&format!("{name}.sql"), &answers.await.unwrap(), &expected);
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drivers_see_what_an_error_is_about() {
    let kvist = start_kvist().await;
    let url = format!("host=127.0.0.1 port={} user=postgres", kvist.port);
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(conn);
    client
        .batch_execute(
            "CREATE SCHEMA app;
             CREATE TABLE app.teams (id INT PRIMARY KEY);
             CREATE TABLE app.users (
                id INT PRIMARY KEY,
                email TEXT NOT NULL CONSTRAINT users_email_key UNIQUE,
                age INT CONSTRAINT adult CHECK (age >= 18),
                team INT REFERENCES app.teams
             );
             INSERT INTO app.users VALUES (1, 'a@b.c', 20, NULL)",
        )
        .await
        .unwrap();
    // Code, constraint, column and detail.
    let cases = [
        (
            "INSERT INTO app.users VALUES (2, $1, 20, NULL)",
            Some("a@b.c"),
            ("23505", Some("users_email_key"), None),
            "Key (email)=(a@b.c) already exists.",
        ),
        (
            "INSERT INTO app.users VALUES (2, $1, 20, NULL)",
            None,
            ("23502", None, Some("email")),
            "Failing row contains (2, null, 20, null).",
        ),
        (
            "INSERT INTO app.users VALUES (2, $1, 7, NULL)",
            Some("x"),
            ("23514", Some("adult"), None),
            "Failing row contains (2, x, 7, null).",
        ),
        (
            "INSERT INTO app.users VALUES (2, $1, 20, 9)",
            Some("x"),
            ("23503", Some("users_team_fkey"), None),
            "Key (team)=(9) is not present in table \"teams\".",
        ),
    ];
    for (sql, email, (code, constraint, column), detail) in cases {
        let e = client.execute(sql, &[&email]).await.unwrap_err();
        let e = e.as_db_error().unwrap();
        assert_eq!(e.code().code(), code);
        assert_eq!(
            (e.schema(), e.table()),
            (Some("app"), Some("users")),
            "{code}"
        );
        assert_eq!((e.constraint(), e.column()), (constraint, column), "{code}");
        assert_eq!(e.detail(), Some(detail));
    }
}
