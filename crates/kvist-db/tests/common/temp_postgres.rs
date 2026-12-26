//! A PostgreSQL server that exists for as long as a test runs.

use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub struct TempPostgres {
    dir: PathBuf,
    pub port: u16,
}

impl TempPostgres {
    pub fn start() -> Option<Self> {
        // Skip gracefully if `initdb` / `pg_ctl` aren't installed on CI machines without PG
        if Command::new("initdb").arg("--version").output().is_err() {
            return None;
        }
        // Use a short directory under /tmp so macOS 104-byte Unix socket path limit is never exceeded
        let dir = PathBuf::from(format!("/tmp/vpg-oracle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;

        // Pick a free TCP port
        let probe = StdTcpListener::bind("127.0.0.1:0").ok()?;
        let port = probe.local_addr().ok()?.port();
        drop(probe);

        let init = Command::new("initdb")
            .args([
                "-D",
                dir.to_str()?,
                "-U",
                "postgres",
                "--auth=trust",
                "--no-sync",
            ])
            .output()
            .ok()?;
        if !init.status.success() {
            eprintln!("initdb failed: {}", String::from_utf8_lossy(&init.stderr));
            return None;
        }

        let log = dir.join("pg.log");
        let start = Command::new("pg_ctl")
            .args([
                "-D",
                dir.to_str()?,
                "-l",
                log.to_str()?,
                "-o",
                &format!("-p {port} -h 127.0.0.1 -k {} -F", dir.to_str()?),
                "start",
            ])
            .output()
            .ok()?;
        if !start.status.success() {
            eprintln!(
                "pg_ctl start failed: {}\nlog: {}",
                String::from_utf8_lossy(&start.stderr),
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }

        Some(Self { dir, port })
    }
}

impl Drop for TempPostgres {
    fn drop(&mut self) {
        let _ = Command::new("pg_ctl")
            .args([
                "-D",
                self.dir.to_str().unwrap_or(""),
                "-m",
                "immediate",
                "stop",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
