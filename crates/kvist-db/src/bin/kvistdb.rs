//! Standalone single-binary KvistDB PostgreSQL-compatible server, plus its branch commands.

use std::ffi::OsStr;
use std::io::BufReader;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

use kvist_db::KvistDb;
use kvist_db::admin::{AdminServer, BranchPasswords, lock_data_dir};
use kvist_db::cli::mcp::McpServer;
use kvist_db::cli::{Command, ServeOptions, USAGE, parse_args, run_branch, run_import};
use kvist_store::StoreConfig;
use kvist_wire::{
    AuthMode, DEFAULT_MAX_CONNECTIONS, PgWireServer, load_tls_acceptor, server_runtime,
};
use tokio::net::TcpSocket;
use tokio::sync::watch;

const VACUUM_INTERVAL: Duration = Duration::from_secs(3600);

fn main() -> ExitCode {
    // Scripts that asked for JSON get errors in it as well.
    let json = std::env::args_os()
        .take_while(|a| a != OsStr::new("--"))
        .any(|a| a == OsStr::new("--json"));
    let fail = |message: String| {
        if json {
            eprintln!("{}", serde_json::json!({ "error": message }));
        } else {
            eprintln!("Error: {message}");
        }
        ExitCode::FAILURE
    };
    let command = match parse_args(std::env::args_os().skip(1), |name| std::env::var_os(name)) {
        Ok(command) => command,
        Err(e) if json => {
            let _ = fail(e);
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(0)
        }
        Command::Branch {
            target,
            json,
            action,
        } => run_branch(&target, json, &action, &mut std::io::stdout()),
        Command::Import {
            target,
            json,
            options,
        } => run_import(&target, json, &options, &mut std::io::stdout()),
        Command::Mcp(target) => target.open().and_then(|backend| {
            McpServer::new(backend)
                .serve(BufReader::new(std::io::stdin()), std::io::stdout())
                .map(|()| 0)
                .map_err(|e| e.to_string())
        }),
        Command::Serve(opts) => server_runtime(DEFAULT_MAX_CONNECTIONS)
            .map_err(Into::into)
            .and_then(|runtime| runtime.block_on(serve(opts)))
            .map(|()| 0)
            .map_err(|e| e.to_string()),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => fail(e),
    }
}

async fn serve(opts: ServeOptions) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = opts.data_dir;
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
