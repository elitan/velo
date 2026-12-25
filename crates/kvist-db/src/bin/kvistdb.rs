//! Standalone single-binary KvistDB PostgreSQL-compatible server.
//!
//! Usage:
//!   kvistdb [--data-dir ./kvistdb-data] [--listen 127.0.0.1:5432]

use std::net::SocketAddr;
use std::path::PathBuf;

use kvist_db::KvistDb;
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut data_dir = PathBuf::from("kvistdb-data");
    let mut listen: SocketAddr = "127.0.0.1:5432".parse()?;

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" if i + 1 < args.len() => {
                data_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--listen" if i + 1 < args.len() => {
                listen = args[i + 1].parse()?;
                i += 2;
            }
            "-h" | "--help" => {
                println!("KvistDB — Native Rust Copy-on-Write Branching SQL Database");
                println!("Usage: kvistdb [--data-dir <DIR>] [--listen <HOST:PORT>]");
                return Ok(());
            }
            _ => i += 1,
        }
    }

    let db = KvistDb::open(&data_dir)?;
    let (tx, rx) = watch::channel(false);

    println!(
        "KvistDB listening on postgresql://postgres@{listen}/postgres (data: {})",
        data_dir.display()
    );
    println!("Connect with: psql \"postgresql://postgres@{listen}/postgres\"");

    let db_shutdown = db.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        println!("\nShutting down KvistDB (checkpointing CoW pages)...");
        let _ = db_shutdown.checkpoint();
        let _ = tx.send(true);
    });

    db.serve_pgwire(listen, rx).await?;
    Ok(())
}
