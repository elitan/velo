//! Clients that do not behave.
//!
//! `conversations_like_postgres` replays conversations whose answers were recorded from a real
//! PostgreSQL 18. `random_conversations` finds new ones: it says the same to both servers and
//! compares what they answer and what the table looks like afterwards. It needs PostgreSQL:
//! `KVIST_FUZZ_SEEDS=1000 cargo test -p kvist-wire --test wire_auth_fuzz -- --nocapture`
//!
//! In `tests/golden/wire.txt`, a line is a message from the client, `=> ` is what PostgreSQL
//! answered to all lines before it, and an empty line starts a new connection. To add one, write
//! the messages and record: `KVIST_GOLDEN_RECORD=1 cargo test -p kvist-wire --test wire_auth_fuzz`
//!
//! The other tests send what no driver would send. `KVIST_CHAOS_SEEDS` is how often.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, KeyInit, Mac};
use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};
use kvist_wire::{AuthMode, PgWireServer};
use rand::prelude::*;
use rand::rngs::StdRng;
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;
use tokio::sync::watch;

#[path = "../../kvist-sql/tests/common/pg.rs"]
mod pg;

/// A server for one test. Everything stops when it is dropped.
struct Server {
    port: u16,
    store: KvistStore,
    _stop: watch::Sender<bool>,
    _rt: Runtime,
}

fn start(configure: impl FnOnce(PgWireServer) -> PgWireServer) -> Server {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, mut stopped) = watch::channel(false);
    let server = configure(PgWireServer::new(store.clone()));
    rt.spawn(async move { server.serve_listener(listener, &mut stopped).await });
    count_panics();
    Server {
        port,
        store,
        _stop: stop,
        _rt: rt,
    }
}

static PANICS: AtomicUsize = AtomicUsize::new(0);

/// A panic in a connection only ends that connection, so nobody else would notice.
fn count_panics() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() == Some("tokio-runtime-worker") {
                PANICS.fetch_add(1, Relaxed);
            }
            report(info);
        }));
    });
}

impl Server {
    /// Nobody left a lock, a panic or a broken server behind.
    fn check(&self) {
        assert_eq!(PANICS.load(Relaxed), 0, "a connection panicked");
        let mut c = Conn::open(self.port);
        c.ask("Q SET lock_timeout = 3000");
        let update = c.ask("Q BEGIN; UPDATE t SET v = v; ROLLBACK");
        assert!(update[1].starts_with("done UPDATE"), "{update:?}");
        // Waits, like the update: a client can see the end of its connection just before the server
        // releases the locks of the session.
        let lock = c.ask("Q SELECT pg_advisory_lock(1)");
        assert!(lock[1].starts_with("row"), "{lock:?}");
    }
}

fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend((body.len() as i32 + 4).to_be_bytes());
    out.extend(body);
    out
}

fn startup(params: &[(&str, &str)]) -> Vec<u8> {
    let mut body = 196_608_i32.to_be_bytes().to_vec();
    for (name, value) in params {
        body.extend([name.as_bytes(), b"\0", value.as_bytes(), b"\0"].concat());
    }
    body.push(0);
    frame(0, &body)[1..].to_vec()
}

fn unhex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    let digit = |b: u8| (b as char).to_digit(16).unwrap() as u8;
    digits
        .chunks(2)
        .map(|c| digit(c[0]) << 4 | digit(c[1]))
        .collect()
}

/// A line of a conversation as bytes:
/// `Q sql`, `P name|sql|oids`, `B portal|statement|formats|values|result formats`, `D S name`,
/// `C P name`, `E portal|max rows`, `S`, `H`, `d data`, `c`, `f reason`, `X`, or `raw hex`.
fn encode(line: &str) -> Vec<u8> {
    let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
    let parts: Vec<&str> = rest.split('|').collect();
    let part = |i: usize| parts.get(i).copied().unwrap_or_default();
    let list = |i: usize| -> Vec<&str> { part(i).split(',').filter(|s| !s.is_empty()).collect() };
    let zero = |s: &str| [s.as_bytes(), b"\0"].concat();
    let shorts = |items: Vec<&str>| -> Vec<u8> {
        let mut out = (items.len() as i16).to_be_bytes().to_vec();
        out.extend(
            items
                .iter()
                .flat_map(|n| n.parse::<i16>().unwrap().to_be_bytes()),
        );
        out
    };
    let body = match kind {
        "raw" => return unhex(rest),
        "Q" | "f" => zero(rest),
        "P" => {
            let mut body = [zero(part(0)), zero(part(1))].concat();
            body.extend((list(2).len() as i16).to_be_bytes());
            body.extend(
                list(2)
                    .iter()
                    .flat_map(|n| n.parse::<i32>().unwrap().to_be_bytes()),
            );
            body
        }
        "B" => {
            let mut body = [zero(part(0)), zero(part(1)), shorts(list(2))].concat();
            body.extend((list(3).len() as i16).to_be_bytes());
            for value in list(3) {
                let bytes = match value.strip_prefix("\\x") {
                    Some(hex) => unhex(hex),
                    None => value.as_bytes().to_vec(),
                };
                if value == "NULL" {
                    body.extend((-1_i32).to_be_bytes());
                } else {
                    body.extend((bytes.len() as i32).to_be_bytes());
                    body.extend(bytes);
                }
            }
            body.extend(shorts(list(4)));
            body
        }
        "D" | "C" => zero(&rest.replacen(' ', "", 1)),
        "E" => [
            zero(part(0)),
            part(1).parse::<i32>().unwrap_or(0).to_be_bytes().to_vec(),
        ]
        .concat(),
        "d" => rest.replace("\\n", "\n").replace("\\t", "\t").into_bytes(),
        "S" | "H" | "c" | "X" => Vec::new(),
        _ => panic!("{line}"),
    };
    frame(kind.as_bytes()[0], &body)
}

fn printable(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.chars().any(char::is_control) => text.into(),
        _ => bytes.iter().fold("\\x".into(), |mut out, b| {
            write!(out, "{b:02x}").unwrap();
            out
        }),
    }
}

/// What matters in a message of the server.
fn describe(kind: u8, body: &[u8]) -> Option<String> {
    let int = |at: usize| i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
    let short = |at: usize| i16::from_be_bytes(body[at..at + 2].try_into().unwrap());
    let text = |from: usize| {
        let len = body[from..].iter().position(|&b| b == 0).unwrap();
        String::from_utf8_lossy(&body[from..from + len]).into_owned()
    };
    Some(match kind {
        // Parameters, the cancellation key, and notices.
        b'S' | b'K' | b'N' => return None,
        b'R' if int(0) == 0 => return None,
        b'R' => format!("auth {}", int(0)),
        b'E' => {
            let fields: Vec<&[u8]> = body.split(|&b| b == 0).collect();
            let field = |code: u8| {
                let field = fields.iter().find(|f| f.first() == Some(&code));
                field.map_or(String::new(), |f| {
                    String::from_utf8_lossy(&f[1..]).into_owned()
                })
            };
            format!("{} {}", field(b'S'), field(b'C'))
        }
        b'Z' => format!("ready {}", body[0] as char),
        b'C' => format!("done {}", text(0)),
        b'A' => format!("notify {} {}", text(4), text(5 + text(4).len())),
        b'T' => {
            let mut at = 2;
            let mut out = "columns".to_string();
            for _ in 0..short(0) {
                let name = text(at);
                at += name.len() + 1;
                write!(out, " {name}:{}:{}", int(at + 6), short(at + 16)).unwrap();
                at += 18;
            }
            out
        }
        b't' => (0..short(0) as usize).fold("parameters".into(), |out, i| {
            format!("{out} {}", int(2 + i * 4))
        }),
        b'D' => {
            let mut at = 2;
            let mut out = "row".to_string();
            for _ in 0..short(0) {
                let len = int(at);
                at += 4;
                let value = match len {
                    -1 => "NULL".into(),
                    _ => printable(&body[at..at + len as usize]),
                };
                at += len.max(0) as usize;
                write!(out, " {value}").unwrap();
            }
            out
        }
        b'1' => "parsed".into(),
        b'2' => "bound".into(),
        b'3' => "closed".into(),
        b'n' => "no data".into(),
        b's' => "suspended".into(),
        b'I' => "empty".into(),
        b'G' => "copy in".into(),
        b'H' => "copy out".into(),
        b'd' => format!("data {}", printable(body)),
        b'c' => "copy done".into(),
        other => format!("?{}", other as char),
    })
}

/// A server that is silent for this long does not know that it is its turn.
const TIMEOUT: Duration = Duration::from_secs(5);

struct Conn(TcpStream);

impl Conn {
    fn open(port: u16) -> Self {
        loop {
            let mut c = Self::raw(port);
            c.0.write_all(&startup(&[("user", "postgres"), ("database", "postgres")]))
                .unwrap();
            match &c.until("ready")[..] {
                [ready] if ready == "ready I" => return c,
                // PostgreSQL has not noticed yet that earlier clients left.
                [fatal, ..] if fatal == "FATAL 53300" => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => panic!("{other:?}"),
            }
        }
    }

    fn raw(port: u16) -> Self {
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(TIMEOUT)).unwrap();
        tcp.set_write_timeout(Some(TIMEOUT)).unwrap();
        Self(tcp)
    }

    /// The error is what happened if there are no more messages.
    fn message(&mut self) -> Result<(u8, Vec<u8>), &'static str> {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        let end = |e: std::io::Error| match e.kind() {
            TimedOut | WouldBlock => "hangs",
            _ => "hung up",
        };
        let mut head = [0; 5];
        self.0.read_exact(&mut head).map_err(end)?;
        let len = i32::from_be_bytes(head[1..].try_into().unwrap());
        let mut body = vec![0; len as usize - 4];
        self.0.read_exact(&mut body).map_err(end)?;
        Ok((head[0], body))
    }

    /// The answers up to the first one that starts with `last`, or until the connection ends.
    fn until(&mut self, last: &str) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let text = match self.message() {
                Ok((kind, body)) => describe(kind, &body),
                Err(end) => {
                    out.push(end.into());
                    return out;
                }
            };
            let done = text.as_ref().is_some_and(|t| t.starts_with(last));
            out.extend(text);
            if done {
                return out;
            }
        }
    }

    fn rest(&mut self) -> Vec<String> {
        self.until("the end")
    }

    fn say(&mut self, lines: &[&str]) {
        let bytes: Vec<u8> = lines.iter().flat_map(|l| encode(l)).collect();
        // The server may have closed the connection already.
        let _ = self.0.write_all(&bytes);
    }

    fn ask(&mut self, line: &str) -> Vec<String> {
        self.say(&[line]);
        self.until("ready")
    }
}

const SETUP: &str = "Q DROP TABLE IF EXISTS t; CREATE TABLE t (id int PRIMARY KEY, v text); \
                     INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, NULL)";

/// Everything the server answers to `lines`, sent in one go, and the table afterwards.
fn converse(port: u16, lines: &[&str]) -> Vec<String> {
    Conn::open(port).ask(SETUP);
    let mut c = Conn::open(port);
    c.say(lines);
    c.say(&["X"]);
    let mut out: Vec<String> = Vec::new();
    for line in c.rest() {
        if line.starts_with("ERROR") {
            // PostgreSQL sends the rows that it found before the error.
            while out
                .last()
                .is_some_and(|l| l.starts_with("row") || l.starts_with("columns"))
            {
                out.pop();
            }
        }
        out.extend(Some(line).filter(|line| line != "hung up"));
    }
    out.push("--".into());
    out.extend(Conn::open(port).ask("Q SELECT id, v FROM t ORDER BY id"));
    out
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

#[test]
fn conversations_like_postgres() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/wire.txt");
    let text = std::fs::read_to_string(&path).unwrap();
    let blocks = text.split("\n\n").map(|block| {
        let (want, said): (Vec<&str>, Vec<&str>) = (block.lines())
            .filter(|l| !l.starts_with("--"))
            .partition(|l| l.starts_with("=> "));
        (said, want.concat())
    });
    if std::env::var_os("KVIST_GOLDEN_RECORD").is_some() {
        let pg = pg::Postgres::start().expect("PostgreSQL");
        let mut out = Vec::new();
        for block in text.split("\n\n") {
            let lines: Vec<&str> = block.lines().filter(|l| !l.starts_with("=> ")).collect();
            let said: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|l| !l.starts_with("--"))
                .collect();
            if !said.is_empty() {
                let answer = converse(pg.port, &said).join("; ");
                out.push(format!("{}\n=> {answer}", lines.join("\n")));
            }
        }
        std::fs::write(&path, out.join("\n\n") + "\n").unwrap();
        return;
    }
    let server = start(|s| s);
    let mut failures = String::new();
    for (said, want) in blocks {
        let got = format!("=> {}", converse(server.port, &said).join("; "));
        if got != want {
            writeln!(failures, "{}\n want {want}\n got  {got}\n", said.join("\n")).unwrap();
        }
    }
    assert!(failures.is_empty(), "\n{failures}");
}

struct Talk {
    rng: StdRng,
}

impl Talk {
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.rng.random_range(0..from.len())]
    }

    fn id(&mut self) -> i32 {
        self.rng.random_range(1..7)
    }

    /// The statement, and how many parameters it has.
    fn statement(&mut self) -> (String, usize) {
        let id = self.id();
        match self.rng.random_range(0..33) {
            0 | 1 => ("SELECT id, v FROM t ORDER BY id".into(), 0),
            2 => ("SELECT $1::int + 1 AS n".into(), 1),
            3 | 4 => ("SELECT v FROM t WHERE id = $1".into(), 1),
            5 | 6 => ("INSERT INTO t VALUES ($1, $2)".into(), 2),
            7..10 => (format!("INSERT INTO t VALUES ({id}, 'new')"), 0),
            10 => ("UPDATE t SET v = $2 WHERE id = $1".into(), 2),
            11 => (
                format!("UPDATE t SET v = v || '+' WHERE id = {id} RETURNING id, v"),
                0,
            ),
            12 => (format!("DELETE FROM t WHERE id = {id}"), 0),
            13 => ("SELECT 1 / (id - 1) AS n FROM t".into(), 0),
            14 => ("SELECT * FROM missing".into(), 0),
            15 => ("SELEC".into(), 0),
            16 => (String::new(), 0),
            17..20 => ("BEGIN".into(), 0),
            20 | 21 => ("COMMIT".into(), 0),
            22 => ("ROLLBACK".into(), 0),
            23 => ("SAVEPOINT a".into(), 0),
            24 => ("ROLLBACK TO a".into(), 0),
            25 => ("CREATE TABLE IF NOT EXISTS t (id int)".into(), 0),
            26 => ("SELECT generate_series(1, 5) AS n".into(), 0),
            27 => ("SET application_name = 'x'".into(), 0),
            28 => ("RELEASE a".into(), 0),
            29 => ("LISTEN c".into(), 0),
            30 => (format!("NOTIFY c, '{id}'"), 0),
            31 => (
                "INSERT INTO t VALUES ($1, 'x'); INSERT INTO t VALUES ($2, 'x')".into(),
                2,
            ),
            _ => (format!("SELECT {id} AS a, 'x' AS b"), 0),
        }
    }

    fn value(&mut self, format: &str) -> String {
        if format == "1" {
            let n = self.id();
            return self
                .pick(&[&format!("\\x{n:08x}"), "\\x01", "NULL"])
                .to_string();
        }
        let id = self.id().to_string();
        self.pick(&[&id, &id, &id, "NULL", "x", "\\xff"])
            .to_string()
    }

    fn lines(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        // The parameters of the statements that were parsed so far.
        let mut known = vec![("none".to_string(), 0)];
        for _ in 0..self.rng.random_range(2..16) {
            let name = self.pick(&["", "", "", "s", "r"]);
            let portal = self.pick(&["", "", "", "", "p", "q"]);
            match self.rng.random_range(0..40) {
                0..7 => {
                    let n = [1, 1, 2, 3][self.rng.random_range(0..4)];
                    if out
                        .last()
                        .is_some_and(|l: &String| l != "S" && !l.starts_with("Q "))
                    {
                        // Without it, PostgreSQL forgets what it did before.
                        out.push("S".into());
                    }
                    let sql: Vec<String> = (0..n)
                        .map(|_| self.statement().0.replace('$', ""))
                        .collect();
                    out.push(format!("Q {}", sql.join("; ")));
                }
                7..25 => {
                    // As drivers do it, or almost.
                    let (sql, n) = self.statement();
                    let oids = self.pick(&["", "", "", "23", "23,25", "23,25,16"]);
                    out.push(format!("P {name}|{sql}|{oids}"));
                    known.retain(|(k, _)| k != name);
                    known.push((name.into(), n));
                    if self.rng.random_bool(0.2) {
                        out.push(format!("D S {name}"));
                    }
                    self.bind(&mut out, name, portal, n);
                    if self.rng.random_bool(0.4) {
                        out.push(format!("D P {portal}"));
                    }
                    let max = self.pick(&["0", "0", "0", "1", "2"]);
                    out.push(format!("E {portal}|{max}"));
                    if self.rng.random_bool(0.6) {
                        out.push("S".into());
                    }
                }
                25..30 => {
                    let (name, n) = known.choose(&mut self.rng).unwrap().clone();
                    self.bind(&mut out, &name, portal, n);
                    out.push(format!("E {portal}|0"));
                }
                30 => out.push(format!("E {portal}|1")),
                31 => out.push(format!("D {} {name}", self.pick(&["S", "P", "X"]))),
                32 => out.push(format!("C {} {name}", self.pick(&["S", "P", "X"]))),
                33 => {
                    out.push("Q COPY t FROM STDIN".into());
                    let end = self.pick(&["c", "c", "f no", "S"]);
                    // PostgreSQL does not wait for the end if the data is bad.
                    let values = ["c", "\\N", "a\\tb"];
                    let values = &values[..if end == "c" { 3 } else { 2 }];
                    for _ in 0..self.rng.random_range(0..3) {
                        out.push(format!("d {}\\t{}\\n", self.id(), self.pick(values)));
                    }
                    out.push(end.into());
                }
                34 => out.push(self.pick(&["c", "d x", "f x"]).into()),
                35 => out.push("H".into()),
                36 if self.rng.random_bool(0.2) => {
                    // An unknown message, and some that are too short.
                    let raw = ["7a00000004", "50000000050a", "42000000050a", "4500000004"];
                    out.push(format!("raw {}", self.pick(&raw)));
                }
                _ => out.push("S".into()),
            }
        }
        out.push("S".into());
        out
    }

    fn bind(&mut self, out: &mut Vec<String>, name: &str, portal: &str, n: usize) {
        let n = if self.rng.random_bool(0.05) {
            self.rng.random_range(0..4)
        } else {
            n
        };
        let formats = self.pick(&["", "", "0", "1", "0,0", "0,1", "2"]);
        let format = |i: usize| match formats.split(',').collect::<Vec<_>>()[..] {
            [all] => all.to_string(),
            ref each => each.get(i).copied().unwrap_or_default().to_string(),
        };
        let values: Vec<String> = (0..n).map(|i| self.value(&format(i))).collect();
        let results = self.pick(&["", "", "0", "1", "0,1", "1,1,1"]);
        out.push(format!(
            "B {portal}|{name}|{formats}|{}|{results}",
            values.join(",")
        ));
    }
}

#[test]
fn random_conversations() {
    let seeds = number("KVIST_FUZZ_SEEDS", 0);
    if seeds == 0 {
        return;
    }
    let first = number("KVIST_FUZZ_SEED", 1);
    let pg = pg::Postgres::start().expect("PostgreSQL");
    let server = start(|s| s);
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0;
    for seed in first..first + seeds {
        if std::env::var_os("KVIST_FUZZ_VERBOSE").is_some() {
            println!("seed {seed}");
        }
        let mut lines = Talk {
            rng: StdRng::seed_from_u64(seed),
        }
        .lines();
        let differ = |lines: &[String]| {
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            let answers = [pg.port, server.port].map(|port| {
                let mut failed = false;
                let mut answers = converse(port, &lines);
                answers.retain(|a| {
                    if a.starts_with("ready") {
                        failed = a == "ready E";
                    }
                    // PostgreSQL still has some portals of a failed transaction, but no use for
                    // them.
                    let gone = ["ERROR 25P02", "ERROR 34000", "ERROR 42P03", "ERROR 3B001"];
                    !(failed && gone.contains(&a.as_str()))
                });
                answers
            });
            (answers[0] != answers[1]).then_some(answers)
        };
        // Where they start to differ.
        let key = |[want, got]: &[Vec<String>; 2]| {
            let same = want.iter().zip(got).take_while(|(a, b)| a == b).count();
            format!("{:?} {:?}", want.get(same), got.get(same))
        };
        let Some(answers) = differ(&lines) else {
            continue;
        };
        total += 1;
        if !seen.insert(key(&answers)) {
            continue;
        }
        // Leave out whatever does not matter.
        let mut at = 0;
        while at < lines.len() {
            if lines[at] == "c" {
                // Without it, only PostgreSQL tells about bad data.
                at += 1;
                continue;
            }
            let mut fewer = lines.clone();
            fewer.remove(at);
            match differ(&fewer) {
                Some(_) => lines = fewer,
                None => at += 1,
            }
        }
        if let Some([want, got]) = differ(&lines) {
            let (said, want, got) = (lines.join("\n"), want.join("; "), got.join("; "));
            found.push((
                lines.len(),
                format!("seed {seed}\n{said}\n pg {want}\n kv {got}\n"),
            ));
        }
    }
    found.sort();
    for (_, text) in found.iter().take(number("KVIST_FUZZ_SHOW", 25) as usize) {
        println!("{text}");
    }
    println!("{total} of {seeds} conversations differ");
    assert_eq!(total, 0);
}

/// Bytes as a client with a bug, or without good intentions, would send them.
fn damage(bytes: &mut Vec<u8>, rng: &mut StdRng) {
    for _ in 0..rng.random_range(1..4) {
        let at = rng.random_range(0..=bytes.len());
        match rng.random_range(0..6) {
            0 => bytes.truncate(at),
            1 => bytes.insert(at, rng.random()),
            2 => {
                let end = (at + rng.random_range(0..20)).min(bytes.len());
                bytes.drain(at..end);
            }
            3 => {
                let copy = bytes[at..].to_vec();
                bytes.extend(copy);
            }
            _ if at < bytes.len() => {
                let odd = [0, 1, 0x7f, 0x80, 0xff, b'Q', b'd', rng.random()];
                bytes[at] = *odd.choose(rng).unwrap();
            }
            _ => {}
        }
    }
}

/// Send `bytes` and nothing more. The server has to notice that this is the end.
fn send_and_leave(port: u16, bytes: &[u8]) -> Vec<u8> {
    let mut c = Conn::raw(port);
    let _ = c.0.write_all(bytes);
    let _ = c.0.shutdown(std::net::Shutdown::Write);
    let mut answers = Vec::new();
    if let Err(e) = c.0.read_to_end(&mut answers) {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        assert!(
            ![TimedOut, WouldBlock].contains(&e.kind()),
            "hangs after {bytes:02x?}"
        );
    }
    answers
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|w| w == part)
}

#[test]
fn damaged_messages_do_no_harm() {
    let server = start(|s| s);
    let mut c = Conn::open(server.port);
    c.ask(SETUP);
    for seed in 0..number("KVIST_CHAOS_SEEDS", 300) {
        let mut rng = StdRng::seed_from_u64(seed);
        let lines = Talk { rng: rng.clone() }.lines();
        let mut bytes: Vec<u8> = encode("Q SELECT pg_advisory_lock(1)");
        bytes.extend(lines.iter().flat_map(|l| encode(l)));
        damage(&mut bytes, &mut rng);
        let login = startup(&[("user", "postgres"), ("database", "postgres")]);
        send_and_leave(server.port, &[login, bytes].concat());
        c.ask("Q CREATE TABLE IF NOT EXISTS t (id int PRIMARY KEY, v text)");
    }
    server.check();
}

#[test]
fn damaged_logins_do_no_harm() {
    let server = start(|s| s.with_auth(AuthMode::scram_single("postgres", "secret")));
    let sasl = |rng: &mut StdRng| {
        let first = [
            "n,,n=,r=abc",
            "y,,r=",
            "p=tls-unique,,r=abc",
            "n,,",
            "",
            "\u{e9},,r=a",
        ];
        let first = *first.choose(rng).unwrap();
        let mut body = b"SCRAM-SHA-256\0".to_vec();
        body.extend((first.len() as i32).to_be_bytes());
        body.extend(first.as_bytes());
        body
    };
    for seed in 0..number("KVIST_CHAOS_SEEDS", 300) {
        let mut rng = StdRng::seed_from_u64(seed);
        let ssl = [0, 0, 0, 8, 4, 210, 22, 47];
        let mut bytes = match rng.random_range(0..4) {
            0 => [&ssl[..], &ssl[..]].concat(),
            1 => b"\0\0\0\x10\x04\xd2\x16\x2e\0\0\0\x01\0\0\0\x01".to_vec(),
            _ => startup(&[("user", "postgres@main"), ("options", "-c endpoint=main")]),
        };
        bytes.extend(frame(b'p', &sasl(&mut rng)));
        bytes.extend(frame(b'p', b"c=biws,r=abc,p=AAAA"));
        damage(&mut bytes, &mut rng);
        let answers = send_and_leave(server.port, &bytes);
        assert!(
            !contains(&answers, b"Z\0\0\0\x05I"),
            "logged in with {bytes:02x?}"
        );
    }
    assert_eq!(PANICS.load(Relaxed), 0);

    // Nobody has to wait for the 16 MB that this client promises.
    let mut c = Conn::raw(server.port);
    c.0.write_all(&startup(&[("user", "postgres")])).unwrap();
    c.0.write_all(b"p\x00\xff\xff\xff").unwrap();
    assert_eq!(c.rest().last().unwrap(), "hung up");
    assert!(log_in(server.port, "postgres", "secret").is_ok());
}

#[test]
fn other_protocol_versions() {
    let server = start(|s| s);
    let hello = |version: [u8; 4]| {
        let mut bytes = startup(&[("user", "postgres"), ("_pq_.x", "1")]);
        bytes[4..8].copy_from_slice(&version);
        bytes
    };
    // The newest minor version, and the options that the server does not know.
    let mut c = Conn::raw(server.port);
    c.0.write_all(&hello([0, 3, 0, 2])).unwrap();
    assert_eq!(
        c.message().unwrap(),
        (b'v', b"\0\0\0\0\0\0\0\x01_pq_.x\0".to_vec())
    );
    assert_eq!(c.until("ready"), ["ready I"]);

    let old = send_and_leave(server.port, &hello([0, 2, 0, 0]));
    assert!(contains(&old, b"FATAL\0C0A000\0"));
    let mut cut = startup(&[("user", "postgres")]);
    *cut.last_mut().unwrap() = b'x';
    assert!(contains(
        &send_and_leave(server.port, &cut),
        b"FATAL\0C08P01\0"
    ));
}

fn hmac(key: &[u8], text: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(text);
    mac.finalize().into_bytes().into()
}

/// What a client answers to the challenge of the server.
fn proof(password: &str, first: &str, challenge: &str, binding: &str) -> String {
    let field = |name: &str| {
        challenge
            .split(',')
            .find_map(|f| f.strip_prefix(name))
            .unwrap()
    };
    let mut block = hmac(
        password.as_bytes(),
        &[&B64.decode(field("s=")).unwrap()[..], &[0, 0, 0, 1]].concat(),
    );
    let mut salted = block;
    for _ in 1..field("i=").parse().unwrap() {
        block = hmac(password.as_bytes(), &block);
        salted.iter_mut().zip(block).for_each(|(a, b)| *a ^= b);
    }
    let client_key = hmac(&salted, b"Client Key");
    let end = format!("c={binding},r={}", field("r="));
    let signature = hmac(
        &Sha256::digest(client_key),
        format!("{first},{challenge},{end}").as_bytes(),
    );
    let proof: Vec<u8> = client_key
        .iter()
        .zip(signature)
        .map(|(a, b)| a ^ b)
        .collect();
    format!("{end},p={}", B64.encode(proof))
}

/// The answers up to the end of the login, or why it was refused.
fn log_in(port: u16, user: &str, password: &str) -> Result<Conn, String> {
    log_in_with(port, user, |first, challenge| {
        proof(password, first, challenge, "biws")
    })
}

fn log_in_with(
    port: u16,
    user: &str,
    answer: impl FnOnce(&str, &str) -> String,
) -> Result<Conn, String> {
    let mut c = Conn::raw(port);
    let _ = c.0.write_all(&startup(&[("user", user)]));
    let first = "n=,r=nonce";
    let expect = |c: &mut Conn, kind: i32| match c.message() {
        Ok((b'R', body)) if body[..4] == kind.to_be_bytes() => {
            Ok(String::from_utf8_lossy(&body[4..]).into_owned())
        }
        Ok((kind, body)) => Err(describe(kind, &body).unwrap_or_default()),
        Err(end) => Err(end.to_string()),
    };
    expect(&mut c, 10)?;
    let mut body = b"SCRAM-SHA-256\0".to_vec();
    body.extend((first.len() as i32 + 3).to_be_bytes());
    body.extend([b"n,,", first.as_bytes()].concat());
    let _ = c.0.write_all(&frame(b'p', &body));
    let challenge = expect(&mut c, 11)?;
    let _ =
        c.0.write_all(&frame(b'p', answer(first, &challenge).as_bytes()));
    expect(&mut c, 12)?;
    match &c.until("ready")[..] {
        [ready] if ready == "ready I" => Ok(c),
        other => Err(other.join("; ")),
    }
}

/// Every branch has its own password, which changes all the time.
#[test]
fn only_the_password_of_the_branch_opens_it() {
    let passwords = Arc::new(Mutex::new(vec!["a0".to_string(), "b0".into()]));
    let known = Arc::clone(&passwords);
    let (epoch, watched) = watch::channel(0);
    let server = start(|s| {
        let password_of = move |branch: &str| {
            let i = ["a", "b"].iter().position(|b| *b == branch)?;
            Some(known.lock().unwrap()[i].clone())
        };
        s.with_auth(AuthMode::PerBranch(Arc::new(password_of)))
            .with_session_epoch(watched)
    });
    for branch in ["a", "b"] {
        server.store.create_branch(branch, "main").unwrap();
    }
    let mut rng = StdRng::seed_from_u64(1);
    let mut old = vec!["", "a", "secret"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    let refused = Err("FATAL 28P01".to_string());
    for round in 1..=number("KVIST_CHAOS_SEEDS", 3) {
        let now = passwords.lock().unwrap().clone();
        let mut inside = Vec::new();
        for (i, branch) in ["a", "b", "main", "nothing"].into_iter().enumerate() {
            let user = format!("postgres@{branch}");
            for password in [&now[0], &now[1], old.choose(&mut rng).unwrap()] {
                let res = log_in(server.port, &user, password);
                if now.get(i) == Some(password) {
                    let mut c = res.unwrap_or_else(|e| panic!("{branch}: {e}"));
                    assert_eq!(c.ask("Q SHOW kvist.branch")[1], format!("row {branch}"));
                    inside.push(c);
                } else {
                    assert_eq!(res.map(|_| ()), refused, "{password} opened {branch}");
                }
            }
        }
        // A proof can't be used again, nor without the header that it belongs to.
        let mut seen = String::new();
        let user = "postgres@a";
        let spy = |first: &str, challenge: &str| {
            seen = proof(&now[0], first, challenge, "biws");
            seen.clone()
        };
        assert!(log_in_with(server.port, user, spy).is_ok());
        let again = log_in_with(server.port, user, |_, _| seen);
        assert_eq!(again.map(|_| ()), refused);
        let unbound = |first: &str, challenge: &str| proof(&now[0], first, challenge, "eSws");
        assert_eq!(log_in_with(server.port, user, unbound).map(|_| ()), refused);

        // A new password ends all sessions.
        let i = rng.random_range(0..2);
        old.push(std::mem::replace(
            &mut passwords.lock().unwrap()[i],
            format!("{}{round}", ["a", "b"][i]),
        ));
        epoch.send(round).unwrap();
        for mut c in inside {
            assert_eq!(c.rest(), ["FATAL 57P01", "hung up"]);
        }
    }
    assert_eq!(PANICS.load(Relaxed), 0);
}

/// Answers do not pile up in memory until the client says Sync.
#[test]
fn long_pipelines_are_answered_early() {
    let server = start(|s| s);
    let mut c = Conn::open(server.port);
    let mut lines = vec!["P |SELECT string_agg('0123456789', '') FROM generate_series(1, 10000)|"];
    lines.extend(["B ||||", "E |0"].repeat(30));
    c.say(&lines);
    let mut size = 0;
    while size < 1_000_000 {
        size += c.message().expect("nothing before Sync").1.len();
    }
    c.say(&["S"]);
    assert_eq!(c.until("ready").last().unwrap(), "ready I");
}

/// A client that does not read its answers can't keep its locks after its password changed.
#[test]
fn a_client_that_does_not_read_is_disconnected() {
    let (epoch, watched) = watch::channel(0);
    let server = start(|s| s.with_session_epoch(watched));
    Conn::open(server.port).ask(SETUP);
    let mut stuck = Conn::open(server.port);
    stuck.ask("Q BEGIN; UPDATE t SET v = 'x'");
    let long = "x".repeat(1000);
    stuck.say(&[&format!("Q SELECT '{long}' FROM generate_series(1, 30000)")]);
    std::thread::sleep(Duration::from_millis(300));
    epoch.send(1).unwrap();
    server.check();
    let answers = stuck.rest();
    assert_eq!(answers.last().unwrap(), "hung up");
    assert!(
        !answers.iter().any(|a| a.starts_with("done")),
        "it was not stuck"
    );
}

#[test]
fn a_silent_client_is_disconnected() {
    let server = start(|s| s.with_login_timeout(Duration::from_millis(200)));
    for bytes in [
        &b""[..],
        b"\0",
        b"\0\0\0\x20\0\x03\0\0user",
        &[0, 0, 0, 8, 4, 210, 22, 47],
    ] {
        let mut c = Conn::raw(server.port);
        c.0.write_all(bytes).unwrap();
        assert_eq!(c.rest().last().unwrap(), "hung up");
    }
}

#[test]
fn too_many_columns() {
    let server = start(|s| s);
    let mut c = Conn::open(server.port);
    let columns = |n: usize| vec!["1"; n].join(", ");
    assert_eq!(
        c.ask(&format!("Q SELECT {}", columns(1664)))[2],
        "done SELECT 1"
    );
    assert_eq!(
        c.ask(&format!("Q SELECT {}", columns(1665))),
        ["ERROR 54011", "ready I"]
    );
    let prepare = format!("P |SELECT {}|", columns(40_000));
    c.say(&[&prepare, "B ||||", "E |0", "S"]);
    assert_eq!(c.until("ready")[2..], ["ERROR 54011", "ready I"]);
}
