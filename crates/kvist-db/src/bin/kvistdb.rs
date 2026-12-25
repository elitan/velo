//! Standalone single-binary KvistDB PostgreSQL-compatible server.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use kvist_db::KvistDb;
use kvist_store::StoreConfig;
use kvist_wire::{AuthMode, PgWireServer, load_tls_acceptor};
use tokio::sync::watch;

const USAGE: &str = "\
KvistDB — Native Rust Copy-on-Write Branching SQL Database

Usage: kvistdb [OPTIONS]

  --data-dir <DIR>            Where to store the database [default: kvistdb-data]
  --listen <HOST:PORT>        [default: 127.0.0.1:5432]
  --user <NAME>               Login user when a password is set [default: postgres]
  --password <PASSWORD>       Require this password. Other local users can see command lines, so
                              prefer the KVISTDB_PASSWORD environment variable.
  --tls-cert <PEM> --tls-key <PEM>
                              Offer TLS to clients
  --no-auth                   Allow listening beyond loopback without a password
  --retention-hours <N|forever>
                              How far back time travel reaches [default: 168, 7 days]. Older
                              history is dropped hourly; snapshots and branches are always kept.
";

const VACUUM_INTERVAL: Duration = Duration::from_secs(3600);

struct Args {
    data_dir: PathBuf,
    listen: SocketAddr,
    user: String,
    password: Option<String>,
    tls: Option<(PathBuf, PathBuf)>,
    retention: Option<Duration>,
}

/// `Ok(None)` means `--help`.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Args>, String> {
    let mut out = Args {
        data_dir: "kvistdb-data".into(),
        listen: SocketAddr::from(([127, 0, 0, 1], 5432)),
        user: "postgres".into(),
        password: std::env::var("KVISTDB_PASSWORD").ok(),
        tls: None,
        retention: Some(Duration::from_secs(168 * 3600)),
    };
    let (mut cert, mut key, mut no_auth) = (None, None, false);
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "-h" | "--help" => return Ok(None),
            "--data-dir" => out.data_dir = value()?.into(),
            "--listen" => {
                out.listen = value()?
                    .parse()
                    .map_err(|_| "--listen needs an address like 127.0.0.1:5432")?;
            }
            "--user" => out.user = value()?,
            "--password" => out.password = Some(value()?),
            "--tls-cert" => cert = Some(value()?.into()),
            "--tls-key" => key = Some(value()?.into()),
            "--no-auth" => no_auth = true,
            "--retention-hours" => {
                out.retention = match value()?.as_str() {
                    "forever" => None,
                    n => {
                        let hours: u32 = n
                            .parse()
                            .map_err(|_| "--retention-hours needs a whole number or `forever`")?;
                        Some(Duration::from_secs(u64::from(hours) * 3600))
                    }
                }
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if out.password.as_deref() == Some("") {
        return Err("the password must not be empty".into());
    }
    out.tls = match (cert, key) {
        (Some(c), Some(k)) => Some((c, k)),
        (None, None) => None,
        _ => return Err("--tls-cert and --tls-key must be given together".into()),
    };
    if out.password.is_none() && !no_auth && !out.listen.ip().is_loopback() {
        return Err(format!(
            "refusing to listen on {} without a password: anyone who can reach it could read and \
             change all data. Set KVISTDB_PASSWORD, or pass --no-auth if that is intended.",
            out.listen
        ));
    }
    Ok(Some(out))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print!("{USAGE}");
            return Ok(());
        }
        Err(e) => {
            eprintln!("kvistdb: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    let config = StoreConfig {
        history_retention: args.retention,
        ..StoreConfig::default()
    };
    let db = KvistDb::open_with_config(&args.data_dir, config)?;
    let mut server = PgWireServer::new(db.store().clone());
    if let Some(password) = &args.password {
        server = server.with_auth(AuthMode::scram_single(&args.user, password));
    }
    if let Some((cert, key)) = &args.tls {
        server = server.with_tls(load_tls_acceptor(cert, key)?);
    }
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    let listen = listener.local_addr()?;
    let (tx, mut rx) = watch::channel(false);

    println!(
        "KvistDB listening on postgresql://{}@{listen}/postgres (data: {}, password: {}, TLS: {})",
        args.user,
        args.data_dir.display(),
        if args.password.is_some() {
            "required"
        } else {
            "off"
        },
        if args.tls.is_some() { "on" } else { "off" },
    );
    match args.retention {
        Some(d) => println!(
            "Keeping {} hours of history (--retention-hours)",
            d.as_secs() / 3600
        ),
        None => println!("Keeping all history; the data directory will keep growing"),
    }

    let db_vacuum = db.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(VACUUM_INTERVAL).await;
            let db = db_vacuum.clone();
            match tokio::task::spawn_blocking(move || db.vacuum()).await {
                Ok(Ok(r)) => tracing::debug!(?r, "vacuumed"),
                Ok(Err(e)) => eprintln!("kvistdb: vacuum failed: {e}"),
                Err(e) => eprintln!("kvistdb: vacuum failed: {e}"),
            }
        }
    });

    let db_shutdown = db.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        println!("\nShutting down KvistDB (checkpointing CoW pages)...");
        let _ = db_shutdown.checkpoint();
        let _ = tx.send(true);
    });

    server.serve_listener(listener, &mut rx).await?;
    Ok(())
}
