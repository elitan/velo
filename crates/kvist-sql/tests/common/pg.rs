//! A throwaway PostgreSQL server to compare against, and the comparison itself.
#![allow(dead_code)]

use std::net::TcpListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

use kvist_sql::{
    ColumnInfo, DataType, QueryResult, Session, SqlError, Value, parse_one, parse_sql,
};
use serde_json::{Value as Json, json};
use tokio::runtime::Runtime;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

/// Rows as text, `None` for NULL.
pub type Rows = Vec<Vec<Option<String>>>;

/// What a statement did, or its SQLSTATE and message.
pub type Outcome = Result<Done, (String, String)>;

#[derive(Clone)]
pub struct Done {
    pub rows: Rows,
    pub affected: u64,
    /// Type OIDs of the columns.
    pub types: Vec<i32>,
    pub names: Vec<String>,
}

/// Stops PostgreSQL and removes its files when dropped, and also when this process is killed:
/// the shell that runs it waits for its stdin to close.
pub struct Postgres {
    shell: Child,
    dir: PathBuf,
    clients: Vec<Client>,
    url: String,
    pub port: u16,
    rt: Runtime,
}

const RUN: &str = r#"
postgres -D "$1/data" -p "$2" -h 127.0.0.1 -k "$1" -F -c timezone=UTC -c jit=off \
    -c max_connections=10 -c work_mem=4MB -c temp_file_limit=100MB >"$1/log" 2>&1 </dev/null &
read -r _
kill -QUIT $! 2>/dev/null
wait $!
rm -rf "$1"
"#;

impl Postgres {
    /// `None` if PostgreSQL is not installed.
    pub fn start() -> Option<Self> {
        Command::new("postgres").arg("--version").output().ok()?;
        // Unix socket paths are limited to 104 bytes on macOS, so not the (long) temp dir.
        static STARTED: AtomicU32 = AtomicU32::new(0);
        let n = STARTED.fetch_add(1, Relaxed);
        let dir = PathBuf::from(format!("/tmp/kvist-diff-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let init = Command::new("initdb")
            .args(["-U", "postgres", "--auth=trust", "--no-sync"])
            .args(["--locale-provider=builtin", "--builtin-locale=C.UTF-8"])
            .args(["--locale=C", "--encoding=UTF8", "-D"])
            .arg(dir.join("data"))
            .output()
            .ok()?;
        if !init.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .ok()?
            .port();
        let mut shell = Command::new("sh")
            .args(["-c", RUN, "sh"])
            .arg(&dir)
            .arg(port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .ok()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let url = format!("host=127.0.0.1 port={port} user=postgres dbname=postgres");
        let deadline = Instant::now() + Duration::from_secs(20);
        let client = loop {
            match rt.block_on(tokio_postgres::connect(&url, NoTls)) {
                Ok((client, conn)) => {
                    rt.spawn(conn);
                    break client;
                }
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    drop(shell.stdin.take());
                    let _ = shell.wait();
                    panic!("PostgreSQL did not start: {e}");
                }
            }
        };
        let pg = Self {
            shell,
            dir,
            clients: vec![client],
            url,
            port,
            rt,
        };
        // Another process may have taken the port, even one that runs PostgreSQL as well.
        let found = pg.run("SHOW data_directory").unwrap().rows;
        let dir = pg.dir.canonicalize().unwrap().join("data");
        let is_ours =
            |d: &Option<String>| PathBuf::from(d.as_ref().unwrap()).canonicalize().unwrap() == dir;
        if !is_ours(&found[0][0]) {
            drop(pg);
            return Self::start();
        }
        pg.run("SET statement_timeout = '5s'").unwrap();
        Some(pg)
    }

    /// Add connections until there are `n`, for `run_as`.
    pub fn connect(&mut self, n: usize) {
        while self.clients.len() < n {
            let connect = tokio_postgres::connect(&self.url, NoTls);
            let (client, conn) = self.rt.block_on(connect).unwrap();
            self.rt.spawn(conn);
            self.clients.push(client);
        }
    }

    /// Run a single statement.
    pub fn run(&self, sql: &str) -> Outcome {
        self.run_as(0, sql)
    }

    /// The same on another connection.
    pub fn run_as(&self, client: usize, sql: &str) -> Outcome {
        let client = &self.clients[client];
        let failed = |e: tokio_postgres::Error| match e.as_db_error() {
            Some(d) => (d.code().code().to_string(), d.message().to_string()),
            None => panic!("PostgreSQL connection lost on {sql}: {e}"),
        };
        // Only this tells the types. It can't take several statements.
        let prepared = self.rt.block_on(client.prepare(sql)).map_err(failed);
        if let Err(e) = &prepared
            && !e.1.contains("multiple commands")
        {
            return Err(e.clone());
        }
        let (types, names) = prepared.map_or(Default::default(), |p| {
            let columns = p.columns().iter();
            columns
                .map(|c| (c.type_().oid() as i32, c.name().to_string()))
                .unzip()
        });
        let msgs = self.rt.block_on(client.simple_query(sql));
        let msgs = msgs.map_err(failed)?;
        let mut rows = Vec::new();
        let mut affected = 0;
        for m in msgs {
            match m {
                SimpleQueryMessage::Row(r) => {
                    rows.push((0..r.len()).map(|i| r.get(i).map(String::from)).collect());
                }
                SimpleQueryMessage::CommandComplete(n) => affected = n,
                _ => {}
            }
        }
        Ok(Done {
            rows,
            affected,
            types,
            names,
        })
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        drop(self.shell.stdin.take());
        let _ = self.shell.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Run a single statement. A panic counts as an error with the code `PANIC`.
pub fn run_kvist(s: &mut Session, sql: &str) -> Outcome {
    run_kvist_with(s, sql, Vec::new())
}

/// The same with parameters.
pub fn run_kvist_with(s: &mut Session, sql: &str, params: Vec<(Value, DataType)>) -> Outcome {
    let (values, types): (Vec<_>, Vec<_>) = params.into_iter().map(|(v, t)| (v, Some(t))).unzip();
    let run = || -> Result<_, SqlError> {
        // Clients see the types from before the query runs.
        // Only prepared statements have parameters.
        let stmts = match values.is_empty() {
            true => parse_sql(sql)?,
            false => vec![parse_one(sql)?],
        };
        let [stmt] = &stmts[..] else {
            return s.execute_sql(sql).map(|r| (r, None));
        };
        let described = s.describe(stmt, &types);
        let res = s.execute_typed(stmt, &values, types.clone())?;
        Ok((vec![res], Some(described)))
    };
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok((mut results, described))) => {
            let r = (results.pop()).unwrap_or_else(|| QueryResult::empty(""));
            let shape = |columns: &[ColumnInfo]| -> Vec<_> {
                (columns.iter())
                    .map(|c| (c.name.clone(), c.data_type.clone()))
                    .collect()
            };
            if let Some(described) = described
                && shape(&described) != shape(&r.columns)
            {
                let (d, c) = (shape(&described), shape(&r.columns));
                return Err(("DESCRIBE".into(), format!("described {d:?}, got {c:?}")));
            }
            let text = |(v, c): (&Value, &ColumnInfo)| {
                (!v.is_null()).then(|| v.to_column_text(&c.data_type))
            };
            let rows = (r.rows.iter()).map(|row| row.iter().zip(&r.columns).map(text).collect());
            Ok(Done {
                rows: rows.collect(),
                affected: r.rows_affected,
                types: r.columns.iter().map(|c| c.data_type.pg_oid()).collect(),
                names: r.columns.iter().map(|c| c.name.clone()).collect(),
            })
        }
        Ok(Err(e)) => Err((e.sqlstate().to_string(), e.to_string())),
        Err(_) => Err(("PANIC".into(), "panic".into())),
    }
}

/// Whether the rows of the statement itself have an order.
pub fn ordered(sql: &str) -> bool {
    let mut depth = 0;
    sql.char_indices().any(|(i, c)| {
        depth += i32::from(c == '(') - i32::from(c == ')');
        depth == 0 && sql[i..].starts_with("ORDER BY") && !sql.starts_with("INSERT")
    })
}

fn same_value(a: &Option<String>, b: &Option<String>) -> bool {
    if a == b {
        return true;
    }
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    // Which zero comes first in a sort is random.
    if [a, b].iter().all(|v| matches!(v.as_str(), "0" | "-0")) {
        return true;
    }
    // Sums of floats depend on the order of the rows.
    let float = |s: &str| {
        s.contains(['.', 'e'])
            .then(|| s.parse::<f64>().ok())
            .flatten()
    };
    match (float(a), float(b)) {
        (Some(x), Some(y)) if a.len() > 14 || b.len() > 14 => {
            (x - y).abs() <= 1e-9 * x.abs().max(y.abs())
        }
        _ => false,
    }
}

fn same_types(pg: &[i32], kv: &[i32]) -> bool {
    // Kvist has no types of their own for these.
    let base = |oid: &i32| match oid {
        18 | 19 | 26 | 705 | 1042 | 1043 | 2206 => 25,
        114 => 3802,
        199 => 3807,
        1015 => 1009,
        oid => *oid,
    };
    pg.iter().map(base).eq(kv.iter().map(base))
}

fn same_rows(a: &Rows, b: &Rows) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_value(x, y)))
}

/// How two outcomes differ, if they do. The order of rows only counts if `ordered`.
pub fn difference(pg: &Outcome, kv: &Outcome, ordered: bool) -> Option<&'static str> {
    match (pg, kv) {
        (_, Err((code, _))) if code == "PANIC" || code == "XX000" => Some("CRASH"),
        (Ok(a), Ok(b)) => {
            let same = if ordered {
                same_rows(&a.rows, &b.rows)
            } else {
                let (mut a, mut b) = (a.rows.clone(), b.rows.clone());
                a.sort();
                b.sort();
                same_rows(&a, &b)
            };
            match () {
                () if !same => Some("ROWS"),
                () if a.affected != b.affected => Some("COUNT"),
                () if !same_types(&a.types, &b.types) => Some("TYPES"),
                () if a.names != b.names => Some("NAMES"),
                () => None,
            }
        }
        (Ok(_), Err(_)) => Some("KVIST-REJECTS"),
        (Err(_), Ok(_)) => Some("KVIST-ACCEPTS"),
        (Err((a, _)), Err((b, _))) => (a != b).then_some("SQLSTATE"),
    }
}

/// One line of a golden file.
pub fn to_json(o: &Outcome) -> Json {
    match o {
        Ok(d) => {
            json!({"rows": d.rows, "affected": d.affected, "types": d.types, "names": d.names})
        }
        Err((code, _)) => json!({"error": code}),
    }
}

pub fn from_json(j: &Json) -> Outcome {
    if let Some(code) = j["error"].as_str() {
        return Err((code.into(), String::new()));
    }
    let field = |name: &str| j[name].clone();
    Ok(Done {
        rows: serde_json::from_value(field("rows")).unwrap(),
        affected: serde_json::from_value(field("affected")).unwrap(),
        types: serde_json::from_value(field("types")).unwrap(),
        names: serde_json::from_value(field("names")).unwrap(),
    })
}

pub fn show(o: &Outcome) -> String {
    match o {
        Err((code, msg)) => format!("error {code}: {msg}"),
        Ok(Done {
            rows,
            affected,
            types,
            names,
        }) => {
            let shown = rows.iter().take(12).map(|r| {
                let cells = r.iter().map(|c| c.as_deref().unwrap_or("NULL"));
                cells.collect::<Vec<_>>().join(" | ")
            });
            format!(
                "{affected} {types:?} {names:?}: {}",
                shown.collect::<Vec<_>>().join(" ; ")
            )
        }
    }
}
