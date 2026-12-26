//! `kvistdb branch ... --url` and `kvistdb mcp --url` against a real server's REST API.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use kvist_db::KvistDbManager;
use kvist_db::cli::mcp::McpServer;
use kvist_db::cli::{Command, Target, parse_args, run_branch};
use kvist_proxy::BranchRouteTable;
use northstack::Realtime;
use northstack::testing::Client;
use serde_json::{Value, json};

use server::features::api_keys::types::CreateApiKeyOutput;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

/// Runs the command line client as `kvistdb` does, with one API key.
#[derive(Clone)]
struct Cli {
    url: String,
    key: String,
}

impl Cli {
    async fn run(&self, args: &[&str]) -> Result<(u8, String), String> {
        let args: Vec<OsString> = ["branch"].iter().chain(args).map(OsString::from).collect();
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let env = |name: &str| match name {
                "KVIST_URL" => Some(OsString::from(&this.url)),
                "KVIST_API_KEY" => Some(OsString::from(&this.key)),
                _ => None,
            };
            let Command::Branch {
                target,
                json,
                action,
            } = parse_args(args, env)?
            else {
                panic!("not a branch command");
            };
            let mut out = Vec::new();
            let code = run_branch(&target, json, &action, &mut out)?;
            Ok((code, String::from_utf8(out).unwrap().trim().to_string()))
        })
        .await
        .unwrap()
    }

    async fn text(&self, args: &[&str]) -> String {
        let (code, out) = self.run(args).await.unwrap();
        assert_eq!(code, 0);
        out
    }

    async fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.text(&[args, &["--json"]].concat()).await).unwrap()
    }

    async fn fails(&self, args: &[&str], why: &str) {
        let err = self.run(args).await.unwrap_err();
        assert!(err.contains(why), "{args:?}: {err}");
    }

    async fn tool(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        let target = Target::Remote {
            url: self.url.clone(),
            api_key: Some(self.key.clone()),
            project: None,
        };
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        tokio::task::spawn_blocking(move || {
            let mcp = McpServer::new(target.open()?);
            let result = mcp.handle(call.to_string().as_bytes()).unwrap()["result"].clone();
            if result["isError"] == true {
                return Err(result["content"][0]["text"].as_str().unwrap().to_string());
            }
            Ok(result["structuredContent"].clone())
        })
        .await
        .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_and_mcp_drive_a_remote_server() {
    let db = northstack::testing::db(&MIGRATOR).await;
    let tmp = tempfile::tempdir().unwrap();
    let kvistdb = Arc::new(KvistDbManager::new(tmp.path()).unwrap());
    let realtime = Realtime::new().allow_anonymous();
    let state = AppState::new(
        db.pool(),
        Arc::clone(&kvistdb),
        Arc::new(BranchRouteTable::new()),
        realtime.clone(),
        KvistRuntimeConfig::default(),
    );
    let router =
        server::build_with_realtime(realtime).router(state, db.pool(), Duration::from_secs(30));
    let rpc = Client::new(router.clone());
    let _: Value = rpc
        .call("projects.create", &json!({ "name": "App" }))
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let login = |options: Value| {
        let (rpc, url) = (rpc.clone(), url.clone());
        async move {
            let mut input = json!({ "name": "cli" });
            input
                .as_object_mut()
                .unwrap()
                .extend(options.as_object().unwrap().clone());
            let made: CreateApiKeyOutput = rpc.call("apiKeys.create", &input).await.unwrap();
            Cli {
                url,
                key: made.token,
            }
        }
    };

    let cli = login(json!({ "role": "write" })).await;
    let created = cli.json(&["create", "Agent-1", "--ttl", "90m"]).await;
    assert_eq!(
        (&created["name"], &created["parent"]),
        (&json!("agent-1"), &json!("main"))
    );
    let expires = created["expiresAt"].as_str().unwrap();
    let left = chrono::DateTime::parse_from_rfc3339(expires)
        .unwrap()
        .to_utc()
        - chrono::Utc::now();
    assert!((5300..=5400).contains(&left.num_seconds()), "{expires}");
    let conn = cli.text(&["url", "agent-1"]).await;
    assert!(conn.starts_with("postgresql://"));
    assert_eq!(created["url"], conn);
    assert_eq!(cli.text(&["list"]).await, "main\nagent-1");
    assert_eq!(
        cli.json(&["info", "agent-1", "--project", "app"]).await,
        created
    );
    cli.fails(&["info", "nope"], "'nope' not found").await;
    cli.fails(
        &["info", "agent-1", "--project", "x"],
        "project 'x' not found",
    )
    .await;
    cli.fails(&["create", "agent-1"], "already exists").await;

    // Branches of other projects are not mixed in.
    let _: Value = rpc
        .call("projects.create", &json!({ "name": "Other" }))
        .await
        .unwrap();
    cli.json(&["create", "agent-1", "--project", "other"]).await;
    cli.json(&["create", "agent-9", "--project", "other"]).await;
    assert_eq!(cli.text(&["list"]).await, "main\nagent-1");
    let other = cli.text(&["list", "--project", "other"]).await;
    assert_eq!(other, "main\nagent-1\nagent-9");

    // The name used to create a branch keeps working.
    for _ in 0..2 {
        cli.text(&["exec", "Feature/Login", "--", "true"]).await;
    }
    let info = cli.json(&["info", "Feature/Login"]).await;
    assert_eq!(info["name"], "feature-login");
    cli.text(&["delete", "Feature/Login"]).await;

    // Work on the branch, look at it, and merge it.
    let query = |branch: &str, sql: &str| json!({ "branch": branch, "sql": sql });
    let change = "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)";
    cli.tool("query_sql", query("agent-1", change))
        .await
        .unwrap();
    let diff = cli.json(&["diff", "agent-1"]).await;
    assert_eq!(diff["base"], "main");
    assert!(!diff["rows"].as_array().unwrap().is_empty());
    let diff = cli
        .tool("schema_diff", json!({ "branch": "agent-1" }))
        .await
        .unwrap();
    assert_eq!(diff["identical"], false);
    cli.fails(&["merge", "agent-1"], "--confirm-protected")
        .await;
    let merged = cli.text(&["merge", "agent-1", "--confirm-protected"]).await;
    assert!(merged.starts_with("Merged agent-1 into main"), "{merged}");
    cli.fails(&["reset", "agent-1", "--from", "other"], "which is main")
        .await;
    assert_eq!(
        cli.text(&["reset", "agent-1", "--from", "main"]).await,
        "Reset agent-1 to main"
    );

    // `exec` deletes the branch again, also when the command fails.
    let script = "test \"$KVIST_BRANCH\" = tmp && case $DATABASE_URL in *tmp*) exit 9;; esac";
    let exec = [
        "exec",
        "tmp",
        "--ephemeral",
        "--json",
        "--",
        "sh",
        "-c",
        script,
    ];
    let (code, report) = cli.run(&exec).await.unwrap();
    assert_eq!(code, 9);
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["deleted"], true);
    assert_eq!(cli.text(&["list"]).await, "main\nagent-1");
    cli.fails(
        &["exec", "agent-1", "--ephemeral", "--", "true"],
        "already exists",
    )
    .await;

    // Through MCP a protected branch stays as it is.
    let drop = query("main", "DROP TABLE t");
    assert!(cli.tool("query_sql", drop).await.is_err());
    let typo = cli.tool("query_sql", query("main", "SELEC 1")).await;
    assert!(!typo.unwrap_err().contains("protected"));
    let name = json!({ "name": "main" });
    assert!(cli.tool("delete_branch", name.clone()).await.is_err());
    assert!(cli.tool("reset_branch", name.clone()).await.is_err());
    let main = cli.tool("branch_info", name).await.unwrap();
    assert!(main.get("url").is_none());
    let rows = cli
        .tool("query_sql", query("main", "SELECT id FROM t"))
        .await;
    assert_eq!(rows.unwrap()["rows"], json!([["1"]]));

    // The server decides what a key may do.
    let reader = login(json!({ "role": "read" })).await;
    assert_eq!(reader.text(&["list"]).await, "main\nagent-1");
    reader.fails(&["create", "x"], "'write' role").await;
    reader.fails(&["url", "agent-1"], "'write' role").await;
    reader
        .fails(&["exec", "agent-1", "--", "true"], "'write' role")
        .await;
    let write = query("agent-1", "DELETE FROM t");
    assert!(reader.tool("query_sql", write).await.is_err());
    let scoped = login(json!({ "role": "write", "branchPrefix": "agent-" })).await;
    assert_eq!(scoped.text(&["list"]).await, "agent-1");
    scoped.fails(&["create", "x"], "outside the scope").await;
    scoped
        .fails(
            &["merge", "agent-1", "--confirm-protected"],
            "outside the scope",
        )
        .await;
    assert_eq!(scoped.text(&["delete", "agent-1"]).await, "Deleted agent-1");

    kvistdb.shutdown_all().await;
}
