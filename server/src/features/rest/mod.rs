//! Public versioned REST API (`/api/v1/*`) + OpenAPI document for CI, CLI, and AI agents.
//! Authenticated via `Authorization: Bearer kvist_...` API keys (or open on loopback if no keys exist).

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::AppState;
use crate::db::{Branch, BranchCloneStrategy, Project, ProjectWalLevel};
use crate::features::api_keys::verify_bearer_token;
use crate::features::branches::types::CreateBranchInput;
use crate::features::branches::{
    create_branch_inner, delete_branch_inner, list_branches_inner, reset_branch_inner,
};
use crate::features::projects::create_project_inner;
use crate::features::snapshots::create_snapshot_inner;
use crate::features::snapshots::types::CreateSnapshotInput;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/openapi.json", get(openapi_spec))
        .route("/api/v1/projects", get(list_projects).post(create_project))
        .route("/api/v1/branches", get(list_branches).post(create_branch))
        .route(
            "/api/v1/branches/{slug}",
            get(get_branch).delete(delete_branch),
        )
        .route("/api/v1/branches/{slug}/reset", post(reset_branch))
        .route("/api/v1/branches/{slug}/snapshots", post(create_snapshot))
        .route("/api/v1/branches/{slug}/schema-diff", get(get_schema_diff))
        .route("/api/v1/branches/{slug}/metrics", get(get_metrics))
        .route("/api/v1/branches/{slug}/logs", get(get_logs))
        .route("/api/v1/branches/{slug}/roles", get(get_roles))
        .route("/api/v1/branches/{slug}/databases", get(get_databases))
}

async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    // Require Bearer key if at least one active API key is configured. Fail closed on DB errors.
    let active_keys: i64 = match sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "c!: i64" FROM api_keys WHERE revoked_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(error = %err, "failed checking API key count");
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "Authentication backend unavailable" })),
            )
                .into_response());
        }
    };

    if active_keys == 0 {
        if state.config.allow_open_api {
            return Ok(());
        }
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "No API keys configured. Create an API key in the Kvist dashboard (or set KVIST_ALLOW_OPEN_API=1 for local dev)."
            })),
        )
            .into_response());
    }

    let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Missing Authorization: Bearer <token> header" })),
        )
            .into_response());
    };

    let Some(token) = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
    else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Invalid Authorization scheme" })),
        )
            .into_response());
    };

    if !verify_bearer_token(&state.db, token).await {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Invalid or revoked API key" })),
        )
            .into_response());
    }

    Ok(())
}

async fn list_projects(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    match sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
        .fetch_all(&state.db)
        .await
    {
        Ok(projects) => Json(json!({ "projects": projects })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestCreateProject {
    name: String,
    slug: Option<String>,
    seed_demo_data: Option<bool>,
    wal_level: Option<ProjectWalLevel>,
}

async fn create_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RestCreateProject>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    match create_project_inner(
        &state,
        &body.name,
        body.slug.as_deref(),
        body.seed_demo_data.unwrap_or(false),
        body.wal_level.unwrap_or(ProjectWalLevel::Replica),
    )
    .await
    {
        Ok(out) => {
            state
                .realtime
                .invalidate_many(["projects", "branches", "system"]);
            (StatusCode::CREATED, Json(out)).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
struct ProjectQuery {
    project: Option<String>,
}

async fn resolve_project(state: &AppState, project_slug: Option<&str>) -> Option<Project> {
    match project_slug {
        Some(slug) => sqlx::query_as!(Project, r#"SELECT * FROM projects WHERE slug = $1"#, slug)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten(),
        None => sqlx::query_as!(
            Project,
            r#"SELECT * FROM projects ORDER BY created_at ASC LIMIT 1"#
        )
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten(),
    }
}

async fn list_branches(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let project_id = if let Some(ref slug) = query.project {
        match resolve_project(&state, Some(slug)).await {
            Some(p) => Some(p.id),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": format!("project '{slug}' not found") })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };
    match list_branches_inner(&state, project_id).await {
        Ok(branches) => Json(json!({ "branches": branches })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestCreateBranch {
    name: String,
    project: Option<String>,
    parent: Option<String>,
    strategy: Option<BranchCloneStrategy>,
    ttl_hours: Option<f64>,
    durable: Option<bool>,
}

async fn create_branch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RestCreateBranch>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }

    let Some(project) = resolve_project(&state, body.project.as_deref()).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "project not found" })),
        )
            .into_response();
    };

    let parent_id: Option<Uuid> = match body.parent {
        Some(ref parent_slug) => {
            match sqlx::query_scalar!(
                r#"SELECT id FROM branches WHERE project_id = $1 AND slug = $2"#,
                project.id,
                parent_slug
            )
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            {
                Some(id) => Some(id),
                None => {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(json!({
                            "error": format!(
                                "parent branch '{}' not found in project '{}'",
                                parent_slug, project.slug
                            )
                        })),
                    )
                        .into_response();
                }
            }
        }
        None => None,
    };

    match create_branch_inner(
        &state,
        CreateBranchInput {
            project_id: project.id,
            name: body.name,
            parent_branch_id: parent_id,
            from_snapshot_id: None,
            strategy: body.strategy,
            ttl_hours: body.ttl_hours,
            auto_scale_to_zero: None,
            durable: body.durable,
        },
    )
    .await
    {
        Ok(out) => {
            state
                .realtime
                .invalidate_many(["branches", "projects", "system"]);
            (StatusCode::CREATED, Json(out)).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn resolve_branch_by_slug(
    state: &AppState,
    slug: &str,
    project_slug: Option<&str>,
) -> Result<Branch, Response> {
    let Some(project) = resolve_project(state, project_slug).await else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "project not found" })),
        )
            .into_response());
    };
    sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1 AND slug = $2 LIMIT 1"#,
        project.id,
        slug
    )
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": format!("branch '{}' not found in project '{}'", slug, project.slug)
            })),
        )
            .into_response()
    })
}

async fn get_branch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match list_branches_inner(&state, Some(branch.project_id)).await {
        Ok(list) => match list.into_iter().find(|b| b.branch.id == branch.id) {
            Some(view) => Json(json!({ "branch": view })).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn delete_branch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match delete_branch_inner(&state, branch.id).await {
        Ok(deleted) => {
            state
                .realtime
                .invalidate_many(["branches", "projects", "system"]);
            Json(json!({ "deleted": deleted, "slug": slug })).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn reset_branch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match reset_branch_inner(&state, branch.id).await {
        Ok(out) => {
            state.realtime.invalidate_many(["branches", "system"]);
            Json(out).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct RestCreateSnapshot {
    name: Option<String>,
}

async fn create_snapshot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
    Json(body): Json<RestCreateSnapshot>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match create_snapshot_inner(
        &state,
        CreateSnapshotInput {
            branch_id: branch.id,
            name: body.name,
        },
    )
    .await
    {
        Ok(out) => {
            state
                .realtime
                .invalidate_many(["snapshots", "branches", "system"]);
            (StatusCode::CREATED, Json(out)).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
struct SchemaDiffQuery {
    project: Option<String>,
    base: Option<String>,
    database: Option<String>,
}

async fn get_schema_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<SchemaDiffQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let target = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let base = if let Some(ref base_slug) = query.base {
        match resolve_branch_by_slug(&state, base_slug, query.project.as_deref()).await {
            Ok(b) => b,
            Err(resp) => return resp,
        }
    } else if let Some(pid) = target.parent_branch_id {
        match sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, pid)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
        {
            Some(b) => b,
            None => target.clone(),
        }
    } else {
        target.clone()
    };

    let (Ok(base_port), Ok(target_port)) = (
        crate::ops::ensure_branch_running(&state, base.id).await,
        crate::ops::ensure_branch_running(&state, target.id).await,
    ) else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "failed to wake branches for schema diff" })),
        )
            .into_response();
    };

    if let Some(vdb) = &state.kvistdb {
        let Ok(store) = vdb.get_or_open_store(&target.project_id.to_string()) else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed opening KvistDB store" })),
            )
                .into_response();
        };
        match store.diff_branches(&base.slug, &target.slug) {
            Ok((diffs, _)) => {
                return Json(json!({
                    "base_branch": base.slug,
                    "target_branch": target.slug,
                    "has_changes": !diffs.is_empty(),
                    "change_count": diffs.len(),
                }))
                .into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    }

    let Ok(eng) = state.pg_engine() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "engine unavailable" })),
        )
            .into_response();
    };
    let db = query.database.as_deref().unwrap_or("postgres");
    match kvist_engine::compute_schema_diff(
        eng.runtime().binaries(),
        base_port,
        &base.slug,
        target_port,
        &target.slug,
        db,
    )
    .await
    {
        Ok(diff) => Json(diff).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_metrics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Ok(port) = crate::ops::ensure_branch_running(&state, branch.id).await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "failed to wake branch" })),
        )
            .into_response();
    };
    match kvist_engine::collect_branch_observability(port, "postgres").await {
        Ok(m) => Json(m).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Some(eng) = &state.engine else {
        return Json(json!({ "entries": [] })).into_response();
    };
    let log_path = eng.slot_dir_path(&branch.slot_id).join("postgres.log");
    let entries = kvist_engine::read_postgres_logs(&log_path, None, None, 150).await;
    Json(json!({ "entries": entries })).into_response()
}

async fn get_roles(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Ok(port) = crate::ops::ensure_branch_running(&state, branch.id).await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "failed to wake branch" })),
        )
            .into_response();
    };
    match kvist_engine::list_roles(port).await {
        Ok(roles) => Json(json!({ "roles": roles })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn get_databases(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers).await {
        return resp;
    }
    let branch = match resolve_branch_by_slug(&state, &slug, query.project.as_deref()).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Ok(port) = crate::ops::ensure_branch_running(&state, branch.id).await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "failed to wake branch" })),
        )
            .into_response();
    };
    match kvist_engine::list_databases_detailed(port).await {
        Ok(databases) => Json(json!({ "databases": databases })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn openapi_spec() -> Json<serde_json::Value> {
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Kvist v3 API",
            "version": "0.3.0",
            "description": "High-speed self-hosted Copy-on-Write PostgreSQL branching API."
        },
        "servers": [{ "url": "/api/v1" }],
        "paths": {
            "/projects": {
                "get": { "summary": "List PostgreSQL projects" },
                "post": { "summary": "Create a new PostgreSQL project (supports walLevel: replica | logical)" }
            },
            "/branches": {
                "get": { "summary": "List all branches with live telemetry and proxy connection strings" },
                "post": { "summary": "Create a new COW PostgreSQL branch (WarmStandby / CheckpointCow)" }
            },
            "/branches/{slug}": {
                "get": { "summary": "Get a branch by slug" },
                "delete": { "summary": "Delete a branch and reclaim COW storage" }
            },
            "/branches/{slug}/reset": { "post": { "summary": "Atomically reset a branch to its parent with zero connection-string change" } },
            "/branches/{slug}/snapshots": { "post": { "summary": "Capture an instant COW snapshot of a branch" } }
        }
    }))
}
