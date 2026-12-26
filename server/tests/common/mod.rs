//! A whole server with its proxy, and a check that all places that know about branches agree.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request};
use kvist_db::KvistDbManager;
use kvist_proxy::{BranchLifecycleController, BranchRouteTable, ProxyConfig, ProxyServer};
use northstack::testing::{Client, TestDb};
use northstack::{Realtime, RpcError};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_postgres::NoTls;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

use server::controller::ControlPlaneLifecycleController;
use server::{AppState, KvistRuntimeConfig, MIGRATOR};

pub struct Server {
    pub state: AppState,
    pub router: Router,
    pub rpc: Client,
    pub db: TestDb,
    pub dir: tempfile::TempDir,
    _proxy: tokio_util::sync::DropGuard,
}

#[derive(Clone, Debug)]
pub struct Target {
    pub project_id: Uuid,
    pub id: Uuid,
    pub uri: String,
}

impl Target {
    pub async fn try_connect(&self) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
        let (client, conn) = tokio_postgres::connect(&self.uri, NoTls).await?;
        tokio::spawn(conn);
        Ok(client)
    }

    pub async fn connect(&self) -> tokio_postgres::Client {
        self.try_connect().await.unwrap()
    }
}

fn target(view: &Value, connection: &Value) -> Target {
    Target {
        project_id: view["projectId"].as_str().unwrap().parse().unwrap(),
        id: view["id"].as_str().unwrap().parse().unwrap(),
        uri: connection["uri"].as_str().unwrap().to_string(),
    }
}

impl Server {
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    pub async fn start_with(change: impl FnOnce(&mut KvistRuntimeConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = northstack::testing::db(&MIGRATOR).await;
        let kvistdb = Arc::new(KvistDbManager::new(dir.path()).unwrap());
        let routes = Arc::new(BranchRouteTable::new());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = KvistRuntimeConfig {
            proxy_host: "127.0.0.1".into(),
            proxy_port: addr.port(),
            ..KvistRuntimeConfig::default()
        };
        change(&mut config);
        let realtime = if config.auth_required {
            Realtime::new()
        } else {
            Realtime::new().allow_anonymous()
        };
        let lifecycle: Arc<dyn BranchLifecycleController> =
            Arc::new(ControlPlaneLifecycleController {
                db: db.pool(),
                kvistdb: Arc::clone(&kvistdb),
                realtime: realtime.clone(),
            });
        let proxy_config = ProxyConfig {
            bind_addr: addr,
            freeze_after: None,
            stop_after: None,
            ..ProxyConfig::default()
        };
        let proxy = ProxyServer::new(proxy_config, Arc::clone(&routes), lifecycle);
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        tokio::spawn(async move { proxy.serve_listener(listener, stopped).await });

        let state = AppState::new(db.pool(), kvistdb, routes, realtime.clone(), config);
        let router = server::build_with_realtime(realtime).router(
            state.clone(),
            db.pool(),
            Duration::from_secs(30),
        );
        Self {
            state,
            rpc: Client::new(router.clone()),
            router,
            db,
            dir,
            _proxy: stop.drop_guard(),
        }
    }

    /// The same server with other settings.
    pub fn router_with(&self, change: impl FnOnce(&mut KvistRuntimeConfig)) -> Router {
        let mut state = self.state.clone();
        change(&mut state.config);
        let realtime = if state.config.auth_required {
            Realtime::new()
        } else {
            Realtime::new().allow_anonymous()
        };
        state.realtime = realtime.clone();
        server::build_with_realtime(realtime).router(state, self.db.pool(), Duration::from_secs(30))
    }

    /// The token of a new API key.
    pub async fn key(&self, options: Value) -> String {
        let mut input = json!({ "name": "test" });
        let fields = input.as_object_mut().unwrap();
        fields.extend(options.as_object().unwrap().clone());
        let out = self.call("apiKeys.create", input).await;
        out["token"].as_str().unwrap().to_string()
    }

    pub async fn try_call(&self, name: &str, input: Value) -> Result<Value, RpcError> {
        self.rpc.call(name, &input).await
    }

    pub async fn call(&self, name: &str, input: Value) -> Value {
        match self.try_call(name, input.clone()).await {
            Ok(out) => out,
            Err(e) => panic!("{name} {input}: {e:?}"),
        }
    }

    /// Returns the error as text, such as `NotFound: ...`.
    pub async fn error(&self, name: &str, input: Value) -> String {
        match self.try_call(name, input.clone()).await {
            Ok(out) => panic!("{name} {input} worked: {out}"),
            Err(e) => format!("{:?}: {}", e.code, e.message),
        }
    }

    /// The root branch of a new project.
    pub async fn project(&self, name: &str) -> Target {
        let out = self.call("projects.create", json!({ "name": name })).await;
        target(&out["rootBranch"], &out["connection"])
    }

    pub async fn try_branch(&self, parent: &Target, name: &str) -> Result<Target, RpcError> {
        let input = json!({
            "projectId": parent.project_id, "name": name, "parentBranchId": parent.id,
        });
        let out = self.try_call("branches.create", input).await?;
        let view = &out["branch"];
        Ok(target(&view["branch"], &view["connection"]))
    }

    pub async fn branch(&self, parent: &Target, name: &str) -> Target {
        self.try_branch(parent, name).await.unwrap()
    }

    pub async fn status(&self, branch: &Target) -> String {
        let got = self.call("branches.get", json!({ "id": branch.id })).await;
        got["branch"]["status"].as_str().unwrap().to_string()
    }

    /// A REST request below `/api/v1`. Returns the status and the JSON body.
    pub async fn rest(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let auth = format!("Bearer {token}");
        let path = format!("/api/v1{path}");
        send(&self.router, method, &path, Some(auth.as_bytes()), body).await
    }

    /// Start a procedure, and drop the request after it was polled `polls` times, like when the
    /// client disconnects. Returns whether it was done before that.
    pub async fn call_then_hang_up(&self, name: &str, input: Value, polls: usize) -> bool {
        let req = Request::post(format!("/rpc/{name}"))
            .header("content-type", "application/json")
            .body(Body::from(input.to_string()))
            .unwrap();
        let mut request = Box::pin(self.router.clone().oneshot(req));
        let mut left = polls;
        std::future::poll_fn(|cx| {
            if left == 0 {
                return std::task::Poll::Ready(false);
            }
            left -= 1;
            request.as_mut().poll(cx).map(|_| true)
        })
        .await
    }

    /// What SQLite, the stores, the route table and the disk disagree on.
    pub async fn disagreements(&self) -> Vec<String> {
        let mut wrong = Vec::new();
        let projects: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, slug FROM projects")
            .fetch_all(&*self.db)
            .await
            .unwrap();
        let mut routed = 0;
        for (project_id, project) in &projects {
            let rows: Vec<(Uuid, String, i64, String)> = sqlx::query_as(
                "SELECT id, slug, store_branch_id, status FROM branches WHERE project_id = $1",
            )
            .bind(project_id)
            .fetch_all(&*self.db)
            .await
            .unwrap();
            let pid = project_id.to_string();
            let Ok(store) = self.state.kvistdb.get_or_open_store(&pid) else {
                wrong.push(format!("{project}: no store"));
                continue;
            };
            let in_db: BTreeMap<String, i64> = rows.iter().map(|r| (r.1.clone(), r.2)).collect();
            let in_store: BTreeMap<String, i64> = (store.list_branches().into_iter())
                .map(|b| (b.name, b.id as i64))
                .collect();
            if in_db != in_store {
                wrong.push(format!(
                    "{project}: branches {in_db:?} in SQLite, {in_store:?} in the store"
                ));
            }
            for (id, slug, _, status) in &rows {
                routed += 1;
                let id = id.to_string();
                let route = self
                    .state
                    .routes
                    .resolve(Some(&format!("{project}/{slug}")));
                match route {
                    Some(r) if r.branch_id == id => {
                        let state = format!("{:?}", r.state).to_lowercase();
                        if state != *status {
                            wrong.push(format!("{project}/{slug}: {status}, but routed {state}"));
                        }
                    }
                    other => wrong.push(format!("{project}/{slug}: routed to {other:?}")),
                }
                let runs = self.state.kvistdb.get_handle(&id).is_some();
                // A frozen branch may still have its server, which costs nothing.
                if status != "frozen" && runs != (status == "running") {
                    wrong.push(format!("{project}/{slug}: {status}, but running: {runs}"));
                }
            }
            let snapshots: Vec<String> =
                sqlx::query_scalar("SELECT slot_id FROM snapshots WHERE project_id = $1")
                    .bind(project_id)
                    .fetch_all(&*self.db)
                    .await
                    .unwrap();
            let backups: Vec<Uuid> =
                sqlx::query_scalar("SELECT id FROM backups WHERE project_id = $1")
                    .bind(project_id)
                    .fetch_all(&*self.db)
                    .await
                    .unwrap();
            let vaults = names_in(&self.state.kvistdb.data_dir().join("backups").join(&pid));
            let ids: BTreeSet<String> = backups.iter().map(Uuid::to_string).collect();
            if ids != vaults {
                wrong.push(format!(
                    "{project}: backups {ids:?} in SQLite, {vaults:?} on disk"
                ));
            }
            let backups = backups.into_iter().map(|id| format!("_bk_{id}"));
            let in_db: BTreeSet<String> = snapshots.into_iter().chain(backups).collect();
            let in_store: BTreeSet<String> =
                store.list_snapshots().into_iter().map(|s| s.name).collect();
            if in_db != in_store {
                wrong.push(format!(
                    "{project}: snapshots {in_db:?} in SQLite, {in_store:?} in the store"
                ));
            }
        }
        let routes = self.state.routes.all_stats().len();
        if routes != routed {
            wrong.push(format!("{routes} routes for {routed} branches"));
        }
        let ids: BTreeSet<String> = projects.iter().map(|p| p.0.to_string()).collect();
        let data_dir = self.state.kvistdb.data_dir();
        let mut dirs = names_in(data_dir);
        dirs.retain(|name| name.parse::<Uuid>().is_ok());
        let mut vaults = names_in(&data_dir.join("backups"));
        vaults.retain(|project| !ids.contains(project));
        if !vaults.is_empty() {
            wrong.push(format!("backups of deleted projects: {vaults:?}"));
        }
        if ids != dirs {
            wrong.push(format!("projects {ids:?}, but directories {dirs:?}"));
        }
        wrong
    }

    /// Wait until everything agrees. Requests that were hung up on finish in the background.
    pub async fn settle(&self, after: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let wrong = self.disagreements().await;
            if wrong.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "after {after}: {wrong:#?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Names in a directory, which may be missing.
fn names_in(dir: &std::path::Path) -> BTreeSet<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// Send a request. Returns the status and the body, as a string if it is not JSON.
pub async fn send(
    router: &Router,
    method: &str,
    path: &str,
    authorization: Option<&[u8]>,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(value) = authorization {
        req = req.header("authorization", HeaderValue::from_bytes(value).unwrap());
    }
    let body = match body {
        Some(json) => {
            req = req.header("content-type", "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let resp = (router.clone().oneshot(req.body(body).unwrap()).await).unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 10 << 20)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, json)
}

/// Fails instead of hanging the test run.
pub async fn within<T>(secs: u64, what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(secs), work)
        .await
        .unwrap_or_else(|_| panic!("{what} hangs"))
}
