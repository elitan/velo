//! The standalone `kvistdb` binary: command line, authentication, retention.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use tokio_postgres::NoTls;

fn kvistdb(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kvistdb"));
    cmd.args(args).env_remove("KVISTDB_PASSWORD");
    cmd
}

struct Running(Child, std::path::PathBuf, u16);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn start(name: &str, args: &[&str], password: Option<&str>) -> Running {
    let dir = std::env::temp_dir().join(format!("kvistdb-bin-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cmd = kvistdb(args);
    cmd.arg("--data-dir").arg(&dir).stdout(Stdio::piped());
    if let Some(p) = password {
        cmd.env("KVISTDB_PASSWORD", p);
    }
    let mut child = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line.split('@').nth(1).unwrap().split('/').next().unwrap();
    let port = addr.rsplit(':').next().unwrap().parse().unwrap();
    Running(child, dir, port)
}

async fn login(port: u16, password: &str) -> Result<i64, tokio_postgres::Error> {
    let mut cfg = tokio_postgres::Config::new();
    cfg.host("127.0.0.1").port(port).user("postgres");
    if !password.is_empty() {
        cfg.password(password);
    }
    let (client, conn) = cfg.connect(NoTls).await?;
    tokio::spawn(conn);
    client.batch_execute("VACUUM").await?;
    Ok(client
        .query_one("SELECT count(*) FROM pg_class", &[])
        .await?
        .get(0))
}

#[test]
fn bad_command_lines_are_refused() {
    for (args, msg) in [
        (&["--listen", "0.0.0.0:0"][..], "without a password"),
        (&["--pasword", "x"], "unknown option --pasword"),
        (&["--password"], "needs a value"),
        (&["--password", ""], "must not be empty"),
        (&["--tls-cert", "x.pem"], "given together"),
        (&["--retention-hours", "-1"], "whole number"),
    ] {
        let out = kvistdb(args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains(msg), "{args:?}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_is_enforced() {
    let srv = start("auth", &["--listen", "0.0.0.0:0"], Some("s3cret"));
    assert!(login(srv.2, "s3cret").await.is_ok());
    assert!(login(srv.2, "wrong").await.is_err());
    assert!(login(srv.2, "").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_works_without_a_password() {
    let srv = start("open", &["--listen", "127.0.0.1:0"], None);
    assert!(login(srv.2, "").await.is_ok());
}
