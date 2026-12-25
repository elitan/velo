//! Standalone single-binary KvistDB PostgreSQL-compatible server, plus its branch commands.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use kvist_db::KvistDb;
use kvist_db::admin::{AdminServer, BranchCommand, BranchPasswords, lock_data_dir, send_command};
use kvist_store::StoreConfig;
use kvist_wire::{AuthMode, PgWireServer, load_tls_acceptor};
use tokio::net::TcpSocket;
use tokio::sync::watch;

const USAGE: &str = "\
Kvist: a Postgres-compatible database that branches instantly

Start the server:
  kvistdb [--data-dir <DIR>] [--listen <HOST:PORT>] [--no-password]
          [--tls-cert <PEM> --tls-key <PEM>] [--retention-hours <N|forever>]

Manage branches of the running server:
  kvistdb branch create <NAME> [--from <BRANCH>] [--at <TIME>]
                                    Create a branch and print its connection string
  kvistdb branch list               List branches
  kvistdb branch url <NAME>         Print a branch's connection string
  kvistdb branch reset <NAME> [--from <BRANCH>]
                                    Replace a branch with a fresh copy
  kvistdb branch delete <NAME>      Delete a branch

Options:
  --data-dir <DIR>   Where the data is stored. Default: ./kvistdb-data if it
                     exists, otherwise ~/.kvist/data
  --listen <ADDR>    Address to listen on. Default: 127.0.0.1:5432
  --no-password      Let anyone who can connect open every branch
  --tls-cert <PEM>   Offer TLS to clients. Needs --tls-key as well
  --tls-key <PEM>
  --retention-hours <N|forever>
                     How far back --at and time travel reach. Default: 168 (7 days).
                     Older history is dropped hourly; branches are always kept
  --from <BRANCH>    Branch to copy. Default: main
  --at <TIME>        Copy the branch as it was, e.g. -5m, -2h or a timestamp";

const VACUUM_INTERVAL: Duration = Duration::from_secs(3600);

struct ServeOptions {
    listen: SocketAddr,
    no_password: bool,
    /// Certificate and key files.
    tls: Option<(PathBuf, PathBuf)>,
    /// `None` keeps all history.
    retention: Option<Duration>,
}

enum Command {
    Help,
    Serve(ServeOptions),
    Branch(BranchCommand),
}

fn default_data_dir() -> PathBuf {
    let local = PathBuf::from("kvistdb-data");
    match std::env::var_os("HOME") {
        Some(home) if !local.exists() => PathBuf::from(home).join(".kvist/data"),
        _ => local,
    }
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<(PathBuf, Command), String> {
    let mut words = Vec::new();
    let mut data_dir = None;
    let mut listen = None;
    let mut no_password = false;
    let mut cert = None;
    let mut key = None;
    let mut retention = None;
    let mut from = None;
    let mut at = None;

    let mut args = args.into_iter();
    while let Some(raw_arg) = args.next() {
        let arg = raw_arg
            .to_str()
            .ok_or_else(|| format!("invalid UTF-8 argument: {}", raw_arg.to_string_lossy()))?;
        let mut value_os = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        let mut value_str = || -> Result<String, String> {
            let v = value_os()?;
            v.into_string()
                .map_err(|bad| format!("{arg} needs UTF-8 text: {}", bad.to_string_lossy()))
        };
        match arg {
            "-h" | "--help" => return Ok((PathBuf::new(), Command::Help)),
            "--data-dir" => data_dir = Some(PathBuf::from(value_os()?)),
            "--listen" => {
                let v = value_str()?;
                listen = Some(v.parse().map_err(|_| format!("invalid address: {v}"))?);
            }
            "--no-password" => no_password = true,
            "--tls-cert" => cert = Some(PathBuf::from(value_os()?)),
            "--tls-key" => key = Some(PathBuf::from(value_os()?)),
            "--retention-hours" => retention = Some(parse_retention(&value_str()?)?),
            "--from" => from = Some(value_str()?),
            "--at" => at = Some(value_str()?),
            a if a.starts_with('-') => return Err(format!("unknown option: {a}")),
            _ => words.push(arg.to_string()),
        }
    }

    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let takes_from = matches!(words[..], ["branch", "create" | "reset", _]);
    let takes_at = matches!(words[..], ["branch", "create", _]);
    if from.is_some() && !takes_from {
        return Err("--from only works with branch create and branch reset".into());
    }
    if at.is_some() && !takes_at {
        return Err("--at only works with branch create".into());
    }
    let serves = [
        (listen.is_some(), "--listen"),
        (no_password, "--no-password"),
        (cert.is_some(), "--tls-cert"),
        (key.is_some(), "--tls-key"),
        (retention.is_some(), "--retention-hours"),
    ];
    if let Some((_, flag)) = serves.iter().find(|(given, _)| *given && !words.is_empty()) {
        return Err(format!("{flag} only works when starting the server"));
    }
    let tls = match (cert, key) {
        (Some(c), Some(k)) => Some((c, k)),
        (None, None) => None,
        _ => return Err("--tls-cert and --tls-key must be given together".into()),
    };
    let from = from.unwrap_or_else(|| "main".to_string());
    let command = match words[..] {
        [] => Command::Serve(ServeOptions {
            listen: listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 5432))),
            no_password,
            tls,
            retention: retention.unwrap_or(Some(Duration::from_secs(168 * 3600))),
        }),
        ["branch", "create", name] => Command::Branch(BranchCommand::Create {
            name: name.into(),
            from,
            at,
            at_commit: None,
        }),
        ["branch", "list"] => Command::Branch(BranchCommand::List),
        ["branch", "url", name] => Command::Branch(BranchCommand::Url { name: name.into() }),
        ["branch", "reset", name] => Command::Branch(BranchCommand::Reset {
            name: name.into(),
            from,
        }),
        ["branch", "delete", name] => Command::Branch(BranchCommand::Delete { name: name.into() }),
        _ => return Err(format!("unknown command: {}", words.join(" "))),
    };
    Ok((data_dir.unwrap_or_else(default_data_dir), command))
}

fn parse_retention(value: &str) -> Result<Option<Duration>, String> {
    if value == "forever" {
        return Ok(None);
    }
    let hours: u32 =
        (value.parse()).map_err(|_| "--retention-hours needs a whole number or `forever`")?;
    Ok(Some(Duration::from_secs(u64::from(hours) * 3600)))
}

fn print_reply(reply: &serde_json::Value) {
    match reply {
        serde_json::Value::String(s) => println!("{s}"),
        // `list` is the only command that answers with more than a string.
        other => {
            for branch in other.as_array().into_iter().flatten() {
                println!("{}", branch["name"].as_str().unwrap_or_default());
            }
        }
    }
}

fn main() -> ExitCode {
    let (data_dir, command) = match parse_args(std::env::args_os().skip(1)) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::Branch(cmd) => send_command(&data_dir, &cmd).map(|out| print_reply(&out)),
        Command::Serve(opts) => serve(data_dir, opts).map_err(|e| e.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve(data_dir: PathBuf, opts: ServeOptions) -> Result<(), Box<dyn std::error::Error>> {
    let listen = opts.listen;
    let _lock = lock_data_dir(&data_dir)?;
    // Clients can connect only after `listen` below, when branches can be managed as well.
    let bind = || {
        let socket = match listen {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        socket.set_reuseaddr(true)?;
        socket.bind(listen)?;
        Ok(socket)
    };
    let cannot_listen = |e: std::io::Error| format!("cannot listen on {listen}: {e}");
    let socket = bind().map_err(cannot_listen)?;
    let bound = socket.local_addr()?;

    let config = StoreConfig {
        history_retention: opts.retention,
        ..StoreConfig::default()
    };
    let db = KvistDb::open_with_config(&data_dir, config)?;
    let mut server = PgWireServer::new(db.store().clone());
    if let Some((cert, key)) = &opts.tls {
        server = server.with_tls(load_tls_acceptor(cert, key)?);
    }
    let passwords = if opts.no_password {
        None
    } else {
        let p = BranchPasswords::load_or_create(&data_dir, db.store().clone())?;
        let lookup = p.clone();
        server = server.with_auth(AuthMode::PerBranch(std::sync::Arc::new(move |branch| {
            lookup.password_for(branch)
        })));
        Some(p)
    };

    let admin =
        AdminServer::bind(&data_dir, db.store().clone(), passwords, bound).map_err(|e| {
            format!(
                "cannot open the branch socket in {}: {e}",
                data_dir.display()
            )
        })?;
    let admin_task = tokio::spawn(admin.serve());
    let listener = socket.listen(1024).map_err(cannot_listen)?;

    println!(
        "Kvist is listening on {bound} (data: {})",
        data_dir.display()
    );
    println!("Get the connection string with: kvistdb branch url main");
    match opts.retention {
        Some(d) => println!(
            "Keeping {} hours of history (--retention-hours)",
            d.as_secs() / 3600
        ),
        None => println!("Keeping all history; the data directory will keep growing"),
    }
    if opts.no_password && !bound.ip().is_loopback() {
        eprintln!("Warning: --no-password lets anyone on the network open every branch");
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

    let (tx, mut rx) = watch::channel(false);
    let db_shutdown = db.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        println!("\nShutting down Kvist...");
        let _ = db_shutdown.checkpoint();
        let _ = tx.send(true);
    });

    server.serve_listener(listener, &mut rx).await?;
    // Dropping the task removes the socket file.
    admin_task.abort();
    let _ = admin_task.await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
        }
        Err(_) => {
            let _ = ctrl_c.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Command, String> {
        parse_args(s.split_whitespace().map(OsString::from)).map(|(_, c)| c)
    }

    #[test]
    fn parses_branch_commands_and_rejects_mistakes() {
        assert!(matches!(
            parse("branch create a --from b --at -5m"),
            Ok(Command::Branch(BranchCommand::Create { name, from, at, .. }))
                if name == "a" && from == "b" && at.as_deref() == Some("-5m")
        ));
        assert!(matches!(
            parse("--listen 127.0.0.1:5433 --retention-hours 2 --tls-cert c --tls-key k"),
            Ok(Command::Serve(o)) if o.listen.port() == 5433
                && !o.no_password
                && o.tls.is_some()
                && o.retention == Some(Duration::from_secs(7200))
        ));
        for bad in [
            "branch",
            "branch create",
            "brnach list",
            "--password x",
            "--listen",
            "branch delete a --from b",
            "branch list --no-password",
            "branch list --retention-hours 5",
            "--retention-hours -1",
            "--tls-cert c",
        ] {
            assert!(parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
