//! Credentials that are written in odd ways, reads that try to write, and secrets in logs.

use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvist_db::S3Config;
use serde_json::{Value, json};
use server::KvistRuntimeConfig;
use server::alerts::{AlertSeverity, send_alert};
use server::features::api_keys::types::CreateApiKeyOutput;
use server::features::observability::types::{CreateRoleInput, ResetRolePasswordInput};
use server::features::system::types::SetupAdminInput;
use server::ops::build_connection_info;

mod common;
use common::{Server, send};

const SECRET: &str = "hunter2";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_authorization_scheme_has_any_case() {
    let srv = Server::start().await;
    srv.project("App").await;
    let admin = srv.key(json!({ "role": "admin" })).await;
    let limited = srv.key(json!({ "role": "read" })).await;
    let closed = srv.router_with(|c| {
        c.auth_required = true;
        c.metrics_token = Some("scrape".into());
    });
    let list = |header: String| {
        let router = &srv.router;
        async move {
            let header = Some(header.as_bytes());
            send(router, "GET", "/api/v1/projects", header, None)
                .await
                .0
        }
    };
    for scheme in ["Bearer", "bearer", "BEARER", "bEaReR"] {
        assert_eq!(list(format!("{scheme} {admin}")).await, 200, "{scheme}");
        assert_eq!(list(format!("{scheme}   {admin}  ")).await, 200);
        assert_eq!(list(format!("{scheme} {admin}x")).await, 401);
        assert_eq!(list(format!("{scheme}{admin}")).await, 401);
        assert_eq!(list(format!("{scheme} {scheme} {admin}")).await, 401);

        for (token, want) in [("scrape", 200), ("Scrape", 401), ("", 401)] {
            let header = format!("{scheme} {token}");
            let got = send(&closed, "GET", "/metrics", Some(header.as_bytes()), None).await;
            assert_eq!(got.0, want, "{header}");
        }
        // A key that is sent counts, also when the dashboard needs no login.
        for (key, want) in [(admin.as_str(), 200), (&limited, 403), ("kvist_no", 401)] {
            let header = format!("{scheme} {key}");
            let got = send(
                &srv.router,
                "POST",
                "/rpc/projects.list",
                Some(header.as_bytes()),
                Some(&json!(null)),
            )
            .await;
            assert_eq!(got.0, want, "{header}: {}", got.1);
        }
    }
    for scheme in ["Bear", "Bearers", "Basic", "Token", "Bearer:"] {
        assert_eq!(list(format!("{scheme} {admin}")).await, 401, "{scheme}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_change_nothing_through_a_view() {
    let srv = Server::start().await;
    let main = srv.project("App").await;
    let dev = srv.branch(&main, "dev").await;
    let schema = "CREATE SEQUENCE s; CREATE VIEW v AS SELECT nextval('s') AS n";
    for branch in [&main, &dev] {
        branch.connect().await.batch_execute(schema).await.unwrap();
    }
    let protect = json!({ "id": main.id, "protected": true });
    srv.call("branches.setProtected", protect).await;
    let reader = srv.key(json!({ "role": "read" })).await;
    let writer = srv.key(json!({ "role": "write" })).await;
    let query = |branch: &'static str, key: &str, options: Value| {
        let mut body = json!({ "sql": "SELECT n FROM v" });
        let fields = options.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(fields);
        let (srv, key) = (&srv, key.to_string());
        async move {
            let path = format!("/branches/{branch}/query");
            let (status, out) = srv.rest("POST", &path, &key, Some(&body)).await;
            (status, out["result"]["rows"][0][0].clone(), out)
        }
    };

    for (branch, key, options) in [
        ("dev", &reader, json!({})),
        ("dev", &reader, json!({ "confirmProtectedWrite": true })),
        ("dev", &writer, json!({ "readOnly": true })),
        ("main", &reader, json!({ "confirmProtectedWrite": true })),
        ("main", &writer, json!({ "readOnly": true })),
    ] {
        let (status, _, out) = query(branch, key, options.clone()).await;
        assert_eq!(status, 400, "{branch} {options}: {out}");
        assert!(
            out["error"].as_str().unwrap().contains("read-only"),
            "{out}"
        );
    }
    // Whoever may confirm the write is told so. The dashboard shows a button for this status.
    let (status, _, out) = query("main", &writer, json!({})).await;
    assert_eq!(status, 403, "{out}");
    assert!(out["error"].as_str().unwrap().contains("Confirm"), "{out}");
    let sql = "SELECT set_config('default_transaction_read_only', 'off', false); SELECT n FROM v";
    let (status, ..) = query("dev", &reader, json!({ "sql": sql })).await;
    assert_eq!(status, 403);
    // The first values are still there for those who may take them.
    let (_, first, out) = query("dev", &writer, json!({})).await;
    assert_eq!(first, "1", "{out}");
    let confirmed = json!({ "confirmProtectedWrite": true });
    let (_, first, out) = query("main", &writer, confirmed).await;
    assert_eq!(first, "1", "{out}");
    let plain = json!({ "sql": "SELECT last_value FROM s" });
    for branch in ["main", "dev"] {
        assert_eq!(query(branch, &reader, plain.clone()).await.1, "1");
    }
}

/// Collects all log lines.
struct Log(Arc<Mutex<String>>);

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields<'a>(&'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{field}={value:?} ");
            }
        }
        event.record(&mut Fields(&mut self.0.lock().unwrap()));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_failed_webhook_does_not_log_its_url() {
    // Nothing listens on this port any more.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let config = KvistRuntimeConfig {
        alert_webhook_url: Some(format!("http://127.0.0.1:{port}/services/{SECRET}")),
        ..KvistRuntimeConfig::default()
    };
    let log = Arc::new(Mutex::new(String::new()));
    let guard = tracing::subscriber::set_default(Log(Arc::clone(&log)));
    send_alert(&config, AlertSeverity::Info, "test", "test", json!({})).await;
    drop(guard);
    let log = log.lock().unwrap();
    assert!(log.contains("failed delivering alert webhook"), "{log}");
    assert!(!log.contains(SECRET), "{log}");
}

#[tokio::test]
async fn debug_output_has_no_secrets() {
    let secret = || Some(SECRET.to_string());
    let config = KvistRuntimeConfig {
        alert_webhook_url: Some(format!("https://hooks.example.com/{SECRET}")),
        alert_webhook_secret: secret(),
        metrics_token: secret(),
        s3_access_key_id: secret(),
        s3_secret_access_key: secret(),
        ..KvistRuntimeConfig::default()
    };
    let srv = Server::start().await;
    let made = srv.call("apiKeys.create", json!({ "name": "k" })).await;
    let mut made: CreateApiKeyOutput = serde_json::from_value(made).unwrap();
    made.token = SECRET.into();
    let mut s3 = S3Config::new("host", "bucket", "region", "id", SECRET);
    s3.timeout = Duration::from_secs(1);
    let id = uuid::Uuid::nil();
    for shown in [
        format!("{config:?}"),
        format!("{made:?}"),
        format!("{s3:?}"),
        format!(
            "{:?}",
            build_connection_info(&config, "p", "b", "db", true, secret(), 1)
        ),
        format!(
            "{:?}",
            SetupAdminInput {
                email: "a@example.com".into(),
                password: SECRET.into(),
                name: None,
            }
        ),
        format!(
            "{:?}",
            CreateRoleInput {
                branch_id: id,
                name: "r".into(),
                password: secret(),
                superuser: None,
                can_create_db: None,
            }
        ),
        format!(
            "{:?}",
            ResetRolePasswordInput {
                branch_id: id,
                name: "r".into(),
                password: secret(),
            }
        ),
    ] {
        assert!(!shown.contains(SECRET), "{shown}");
    }
}
