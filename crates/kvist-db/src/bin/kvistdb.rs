//! Standalone single-binary KvistDB PostgreSQL-compatible server, plus its branch commands.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use kvist_db::KvistDb;
use kvist_db::admin::{
    AdminServer, BranchCommand, BranchPasswords, ensure_not_running, send_command,
};
use kvist_wire::{AuthMode, PgWireServer};
use tokio::sync::watch;

const USAGE: &str = "\
Kvist: a Postgres-compatible database that branches instantly

Start the server:
  kvistdb [--listen <HOST:PORT>] [--no-password]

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
  --from <BRANCH>    Branch to copy. Default: main
  --at <TIME>        Copy the branch as it was, e.g. -5m, -2h or a timestamp";

enum Command {
    Help,
    Serve {
        listen: SocketAddr,
        no_password: bool,
    },
    Branch(BranchCommand),
}

fn default_data_dir() -> PathBuf {
    let local = PathBuf::from("kvistdb-data");
    match std::env::var_os("HOME") {
        Some(home) if !local.exists() => PathBuf::from(home).join(".kvist/data"),
        _ => local,
    }
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<(PathBuf, Command), String> {
    let mut words = Vec::new();
    let mut data_dir = None;
    let mut listen = None;
    let mut no_password = false;
    let mut from = None;
    let mut at = None;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok((PathBuf::new(), Command::Help)),
            "--data-dir" => data_dir = Some(PathBuf::from(value()?)),
            "--listen" => {
                let v = value()?;
                listen = Some(v.parse().map_err(|_| format!("invalid address: {v}"))?);
            }
            "--no-password" => no_password = true,
            "--from" => from = Some(value()?),
            "--at" => at = Some(value()?),
            a if a.starts_with('-') => return Err(format!("unknown option: {a}")),
            _ => words.push(arg),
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
    if !words.is_empty() && (listen.is_some() || no_password) {
        return Err("--listen and --no-password only work when starting the server".into());
    }
    let from = from.unwrap_or_else(|| "main".to_string());
    let command = match words[..] {
        [] => Command::Serve {
            listen: listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 5432))),
            no_password,
        },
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
    let (data_dir, command) = match parse_args(std::env::args().skip(1)) {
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
        Command::Serve {
            listen,
            no_password,
        } => serve(data_dir, listen, no_password).map_err(|e| e.to_string()),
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
async fn serve(
    data_dir: PathBuf,
    listen: SocketAddr,
    no_password: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    ensure_not_running(&data_dir)?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let listen = listener.local_addr()?;

    let db = KvistDb::open(&data_dir)?;
    let mut server = PgWireServer::new(db.store().clone());
    let passwords = if no_password {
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
        AdminServer::bind(&data_dir, db.store().clone(), passwords, listen).map_err(|e| {
            format!(
                "cannot open the branch socket in {}: {e}",
                data_dir.display()
            )
        })?;
    let admin_task = tokio::spawn(admin.serve());

    println!(
        "Kvist is listening on {listen} (data: {})",
        data_dir.display()
    );
    println!("Get the connection string with: kvistdb branch url main");
    if no_password && !listen.ip().is_loopback() {
        eprintln!("Warning: --no-password lets anyone on the network open every branch");
    }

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
        parse_args(s.split_whitespace().map(String::from)).map(|(_, c)| c)
    }

    #[test]
    fn parses_branch_commands_and_rejects_mistakes() {
        assert!(matches!(
            parse("branch create a --from b --at -5m"),
            Ok(Command::Branch(BranchCommand::Create { name, from, at, .. }))
                if name == "a" && from == "b" && at.as_deref() == Some("-5m")
        ));
        assert!(matches!(
            parse("--listen 127.0.0.1:5433"),
            Ok(Command::Serve { listen, no_password: false }) if listen.port() == 5433
        ));
        for bad in [
            "branch",
            "branch create",
            "brnach list",
            "--password x",
            "--listen",
            "branch delete a --from b",
            "branch list --no-password",
        ] {
            assert!(parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
