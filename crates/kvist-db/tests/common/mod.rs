//! A `kvistdb` process to test against.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tokio_postgres::{Client, NoTls};

pub const BIN: &str = env!("CARGO_BIN_EXE_kvistdb");

pub struct Server {
    pub child: Child,
    pub dir: PathBuf,
}

impl Server {
    pub fn start(name: &str, extra: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("kv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self {
            child: spawn(&dir, extra),
            dir,
        }
    }

    pub fn restart_after_kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.child = spawn(&self.dir, &[]);
    }

    pub fn try_branch(&self, args: &[&str]) -> Output {
        branch(&self.dir, args)
    }

    pub fn branch(&self, args: &[&str]) -> String {
        let out = self.try_branch(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn branch(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("branch")
        .args(args)
        .arg("--data-dir")
        .arg(dir)
        .output()
        .unwrap()
}

pub fn spawn(dir: &Path, extra: &[&str]) -> Child {
    let mut child = Command::new(BIN)
        .args(["--listen", "127.0.0.1:0", "--data-dir"])
        .arg(dir)
        .args(extra)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !branch(dir, &["list"]).status.success() {
        assert!(child.try_wait().unwrap().is_none(), "kvistdb exited");
        assert!(Instant::now() < deadline, "kvistdb did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

pub async fn connect(url: &str) -> Result<Client, tokio_postgres::Error> {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(conn);
    Ok(client)
}

pub async fn count(client: &Client) -> i64 {
    let row = client.query_one("SELECT COUNT(*) FROM t", &[]).await;
    row.unwrap().get(0)
}
