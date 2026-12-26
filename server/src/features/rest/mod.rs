//! Public versioned REST API (`/api/v1/*`) + OpenAPI document for CI, CLI, and AI agents.
//! Authenticated via `Authorization: Bearer kvist_...` API keys (or open on loopback if no keys exist).
//!
//! Every handler checks the key's role and scope before it looks anything up.

mod extract;
mod openapi;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{MethodRouter, delete, get, patch, post};
use chrono::{DateTime, Utc};
use kvist_db::admin::OnConflict;
use kvist_db::{MAX_LOG_ENTRIES, is_mutating_sql};
use northstack::{ErrorCode, RpcError};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use uuid::Uuid;

use self::extract::{
    ApiJson, ApiQuery, BranchPath, Caller, RestError, RestResult, database_name, load_parent,
    load_project, load_source,
};
use crate::AppState;
use crate::db::{ApiKeyRole, Branch, BranchCloneStrategy, Project, ProjectWalLevel, Snapshot};
use crate::features::branches::types::{BranchView, CreateBranchInput};
use crate::features::branches::{
    BranchPatch, branch_slug, create_branch_inner, data_diff_inner, delete_branch_inner,
    expiry_from_ttl_hours, get_branch_inner, list_branches_inner, merge_branch_inner,
    reset_branch_inner, rotate_branch_password_inner, update_branch_inner,
};
use crate::features::explorer::run_sql_inner;
use crate::features::explorer::types::RunSqlInput;
use crate::features::observability::branch_metrics;
use crate::features::projects::{create_project_inner, delete_project_inner};
use crate::features::snapshots::create_snapshot_inner;
use crate::features::snapshots::types::CreateSnapshotInput;
use crate::ops::{build_connection_info, ensure_branch_running, is_default_project};
use crate::security::{Principal, audit};

type Route = (&'static str, String, MethodRouter<AppState>);

/// All endpoints as (method, path below `/api/v1`, handler). A test compares them to the spec.
fn routes() -> Vec<Route> {
    let mut routes: Vec<Route> = vec![
        ("get", "/openapi.json".into(), get(openapi_spec)),
        ("get", "/projects".into(), get(list_projects)),
        ("post", "/projects".into(), post(create_project)),
        ("get", "/projects/{slug}".into(), get(get_project)),
        ("delete", "/projects/{slug}".into(), delete(delete_project)),
        ("get", "/branches".into(), get(list_branches)),
        ("post", "/branches".into(), post(create_branch)),
        (
            "get",
            "/projects/{slug}/branches".into(),
            get(list_project_branches),
        ),
        (
            "post",
            "/projects/{slug}/branches".into(),
            post(create_project_branch),
        ),
    ];
    for base in ["/branches/{slug}", "/projects/{slug}/branches/{branch}"] {
        let on_branch: [(&'static str, &str, MethodRouter<AppState>); 15] = [
            ("get", "", get(get_branch)),
            ("patch", "", patch(update_branch)),
            ("delete", "", delete(delete_branch)),
            ("get", "/connection", get(get_connection)),
            ("post", "/rotate-password", post(rotate_password)),
            ("post", "/reset", post(reset_branch)),
            ("get", "/snapshots", get(list_snapshots)),
            ("post", "/snapshots", post(create_snapshot)),
            ("get", "/schema-diff", get(get_schema_diff)),
            ("get", "/data-diff", get(get_data_diff)),
            ("post", "/merge", post(merge_branch)),
            ("post", "/query", post(run_query)),
            ("get", "/metrics", get(get_metrics)),
            ("get", "/logs", get(get_logs)),
            ("get", "/roles", get(get_roles)),
        ];
        for (method, action, handler) in on_branch {
            routes.push((method, format!("{base}{action}"), handler));
        }
        routes.push(("get", format!("{base}/databases"), get(get_databases)));
    }
    routes
}

pub fn router() -> Router<AppState> {
    routes()
        .into_iter()
        .fold(Router::new(), |router, (_, path, handler)| {
            router.route(&format!("/api/v1{path}"), handler)
        })
}

async fn openapi_spec() -> Json<serde_json::Value> {
    Json(openapi::spec())
}

/// Hide what the caller may not see: the password from those who must not write to the branch's
/// database, and the name of a parent outside the key's scope.
async fn show_all(
    state: &AppState,
    caller: &Principal,
    mut views: Vec<BranchView>,
) -> RestResult<Vec<BranchView>> {
    for view in &mut views {
        if !caller.sees_passwords() {
            view.connection.hide_password();
        }
        let project_id = view.branch.project_id;
        if let (Some(id), Some(slug)) = (view.branch.parent_branch_id, &view.parent_slug)
            && !caller.can_see_branch(project_id, slug)
        {
            let parent = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, id)
                .fetch_optional(&state.db)
                .await?;
            // The root branch may be read by every key of the project.
            if !parent.is_some_and(|p| caller.require_source(&p).is_ok()) {
                view.parent_slug = None;
            }
        }
    }
    Ok(views)
}

async fn show(state: &AppState, caller: &Principal, view: BranchView) -> RestResult<BranchView> {
    let mut shown = show_all(state, caller, vec![view]).await?;
    shown
        .pop()
        .ok_or_else(|| RpcError::not_found("branch not found").into())
}

/// Tell apart a field that is missing (`None`) and one that is `null` (`Some(None)`).
fn nullable<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(de).map(Some)
}

// ---------------------------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------------------------

async fn list_projects(State(state): State<AppState>, Caller(caller): Caller) -> RestResult {
    let mut projects =
        sqlx::query_as!(Project, r#"SELECT * FROM projects ORDER BY created_at ASC"#)
            .fetch_all(&state.db)
            .await?;
    projects.retain(|p| caller.can_see_project(p.id));
    Ok(Json(json!({ "projects": projects })).into_response())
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
    Caller(caller): Caller,
    ApiJson(body): ApiJson<RestCreateProject>,
) -> RestResult {
    caller.require_full_access()?;
    let out = create_project_inner(
        &state,
        &body.name,
        body.slug.as_deref(),
        body.seed_demo_data.unwrap_or(false),
        body.wal_level.unwrap_or(ProjectWalLevel::Replica),
    )
    .await?;
    audit(
        &state,
        &out.project,
        &caller.actor,
        "projects.create",
        &out.project.slug,
        None,
    )
    .await;
    state
        .realtime
        .invalidate_many(["projects", "branches", "system"]);
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

async fn get_project(
    State(state): State<AppState>,
    Caller(caller): Caller,
    Path(slug): Path<String>,
) -> RestResult {
    let project = load_project(&state, &caller, Some(&slug)).await?;
    Ok(Json(json!({ "project": project })).into_response())
}

async fn delete_project(
    State(state): State<AppState>,
    Caller(caller): Caller,
    Path(slug): Path<String>,
) -> RestResult {
    caller.require_role(ApiKeyRole::Admin)?;
    let project = load_project(&state, &caller, Some(&slug)).await?;
    caller.require_whole_project(project.id, ApiKeyRole::Admin)?;
    let deleted = delete_project_inner(&state, project.id, &caller.actor).await?;
    Ok(Json(json!({ "deleted": deleted, "slug": project.slug })).into_response())
}

// ---------------------------------------------------------------------------------------------
// Branches
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ListBranchesQuery {
    project: Option<String>,
}

async fn list_branches(
    State(state): State<AppState>,
    Caller(caller): Caller,
    ApiQuery(query): ApiQuery<ListBranchesQuery>,
) -> RestResult {
    let project_id = match query.project {
        Some(slug) => Some(load_project(&state, &caller, Some(&slug)).await?.id),
        None => caller.project_scope(),
    };
    branch_list(&state, &caller, project_id).await
}

async fn list_project_branches(
    State(state): State<AppState>,
    Caller(caller): Caller,
    Path(slug): Path<String>,
) -> RestResult {
    let project = load_project(&state, &caller, Some(&slug)).await?;
    branch_list(&state, &caller, Some(project.id)).await
}

async fn branch_list(state: &AppState, caller: &Principal, project_id: Option<Uuid>) -> RestResult {
    let branches: Vec<BranchView> = list_branches_inner(state, project_id)
        .await?
        .into_iter()
        .filter(|b| caller.can_see_branch(b.branch.project_id, &b.branch.slug))
        .collect();
    let branches = show_all(state, caller, branches).await?;
    Ok(Json(json!({ "branches": branches })).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestCreateBranch {
    name: String,
    project: Option<String>,
    parent: Option<String>,
    snapshot_id: Option<Uuid>,
    at_timestamp: Option<DateTime<Utc>>,
    at_commit: Option<i64>,
    strategy: Option<BranchCloneStrategy>,
    ttl_hours: Option<f64>,
    durable: Option<bool>,
}

async fn create_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    ApiJson(body): ApiJson<RestCreateBranch>,
) -> RestResult {
    new_branch(&state, &caller, body).await
}

async fn create_project_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    Path(slug): Path<String>,
    ApiJson(mut body): ApiJson<RestCreateBranch>,
) -> RestResult {
    if body.project.as_ref().is_some_and(|p| *p != slug) {
        return Err(RestError::bad_request(
            "'project' in the body is not the project in the URL",
        ));
    }
    body.project = Some(slug);
    new_branch(&state, &caller, body).await
}

async fn new_branch(state: &AppState, caller: &Principal, body: RestCreateBranch) -> RestResult {
    caller.require_role(ApiKeyRole::Write)?;
    let project = load_project(state, caller, body.project.as_deref()).await?;
    caller.require_branch(project.id, &branch_slug(&body.name)?, ApiKeyRole::Write)?;

    if body.snapshot_id.is_some()
        && (body.parent.is_some() || body.at_timestamp.is_some() || body.at_commit.is_some())
    {
        return Err(RestError::bad_request(
            "'snapshotId' can not be combined with 'parent', 'atTimestamp' or 'atCommit'",
        ));
    }
    if let Some(id) = body.snapshot_id {
        require_snapshot(state, caller, &project, id).await?;
    }
    let parent_branch_id = match &body.parent {
        Some(slug) => Some(load_source(state, caller, &project, slug).await?.id),
        None => None,
    };

    let out = create_branch_inner(
        state,
        CreateBranchInput {
            project_id: project.id,
            name: body.name,
            parent_branch_id,
            from_snapshot_id: body.snapshot_id,
            strategy: body.strategy,
            ttl_hours: body.ttl_hours,
            auto_scale_to_zero: None,
            durable: body.durable,
            at_timestamp: body.at_timestamp,
            at_commit: body.at_commit,
        },
    )
    .await?;
    audit(
        state,
        &out.branch.branch,
        &caller.actor,
        "branches.create",
        &out.branch.branch.slug,
        None,
    )
    .await;
    state
        .realtime
        .invalidate_many(["branches", "projects", "system"]);
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

/// Fails unless the caller may read the branch the snapshot was taken of.
async fn require_snapshot(
    state: &AppState,
    caller: &Principal,
    project: &Project,
    id: Uuid,
) -> RestResult<()> {
    let source = sqlx::query_as!(
        Branch,
        r#"SELECT b.* FROM branches b JOIN snapshots s ON s.branch_id = b.id
           WHERE s.id = $1 AND s.project_id = $2"#,
        id,
        project.id
    )
    .fetch_optional(&state.db)
    .await?;
    // A snapshot outside the scope looks like one that does not exist: ids are not secret, and
    // there is no name in the request to refuse.
    match source {
        Some(branch) if caller.require_source(&branch).is_ok() => Ok(()),
        _ => Err(RpcError::not_found("snapshot not found").into()),
    }
}

async fn get_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let view = show(&state, &caller, get_branch_inner(&state, branch.id).await?).await?;
    Ok(Json(json!({ "branch": view })).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestUpdateBranch {
    #[serde(default, deserialize_with = "nullable")]
    expires_at: Option<Option<DateTime<Utc>>>,
    ttl_hours: Option<f64>,
    protected: Option<bool>,
}

async fn update_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    ApiJson(body): ApiJson<RestUpdateBranch>,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    if body.protected.is_some() {
        caller.require_role(ApiKeyRole::Admin)?;
    }
    let expires_at = match (body.expires_at, body.ttl_hours) {
        (Some(_), Some(_)) => {
            return Err(RestError::bad_request(
                "use either 'expiresAt' or 'ttlHours'",
            ));
        }
        (given, None) => given,
        (None, Some(hours)) => Some(Some(expiry_from_ttl_hours(hours)?)),
    };
    if expires_at.is_none() && body.protected.is_none() {
        return Err(RestError::bad_request(
            "nothing to change: give 'expiresAt', 'ttlHours' or 'protected'",
        ));
    }
    let patch = BranchPatch {
        expires_at,
        protected: body.protected,
    };
    let view = update_branch_inner(&state, branch.id, patch, &caller.actor).await?;
    Ok(Json(json!({ "branch": show(&state, &caller, view).await? })).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteBranchQuery {
    expected_id: Option<Uuid>,
}

async fn delete_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    ApiQuery(query): ApiQuery<DeleteBranchQuery>,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    if query.expected_id.is_some_and(|id| id != branch.id) {
        return Err(RpcError::conflict(format!(
            "branch '{}' was deleted and created again: its id is {}",
            branch.slug, branch.id
        ))
        .into());
    }
    let deleted = match delete_branch_inner(&state, branch.id).await {
        // The message names a child branch, which can be outside the key's scope.
        Err(e) if e.code == ErrorCode::Conflict && !caller.is_unscoped() => {
            return Err(
                RpcError::conflict("delete the child branches of this branch first").into(),
            );
        }
        other => other?,
    };
    if deleted {
        audit(
            &state,
            &branch,
            &caller.actor,
            "branches.delete",
            &branch.slug,
            None,
        )
        .await;
    }
    state
        .realtime
        .invalidate_many(["branches", "projects", "snapshots", "system"]);
    Ok(Json(json!({ "deleted": deleted, "slug": branch.slug })).into_response())
}

#[derive(Deserialize)]
struct DatabaseQuery {
    database: Option<String>,
}

async fn get_connection(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    ApiQuery(query): ApiQuery<DatabaseQuery>,
) -> RestResult {
    // The password allows writes.
    let (project, branch) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    let database = database_name(&project, query.database.as_deref())?;
    let password = state.kvistdb.branch_password(
        &project.id.to_string(),
        &branch.slug,
        branch.password_version.max(1) as u64,
    )?;
    let info = build_connection_info(
        &state.config,
        &project.slug,
        &branch.slug,
        &database,
        is_default_project(&state.db, project.id).await,
        password,
        branch.password_version,
    );
    Ok(Json(info).into_response())
}

async fn rotate_password(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    let out = rotate_branch_password_inner(&state, branch.id, &caller.actor).await?;
    let view = show(&state, &caller, out.branch).await?;
    Ok(Json(json!({
        "connection": view.connection,
        "branch": view,
    }))
    .into_response())
}

async fn reset_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    load_parent(&state, &caller, &branch).await?;
    let out = reset_branch_inner(&state, branch.id).await?;
    audit(
        &state,
        &branch,
        &caller.actor,
        "branches.reset",
        &branch.slug,
        None,
    )
    .await;
    state
        .realtime
        .invalidate_many(["branches", "explorer", "system"]);
    Ok(Json(out).into_response())
}

// ---------------------------------------------------------------------------------------------
// Snapshots, diff, merge and SQL
// ---------------------------------------------------------------------------------------------

async fn list_snapshots(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let snapshots = sqlx::query_as!(
        Snapshot,
        r#"SELECT * FROM snapshots WHERE branch_id = $1 ORDER BY created_at DESC"#,
        branch.id
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(json!({ "snapshots": snapshots })).into_response())
}

#[derive(Deserialize)]
struct RestCreateSnapshot {
    name: Option<String>,
}

async fn create_snapshot(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    body: Option<ApiJson<RestCreateSnapshot>>,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    let out = create_snapshot_inner(
        &state,
        CreateSnapshotInput {
            branch_id: branch.id,
            name: body.and_then(|ApiJson(b)| b.name),
        },
    )
    .await?;
    audit(
        &state,
        &branch,
        &caller.actor,
        "snapshots.create",
        &out.snapshot.name,
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    state
        .realtime
        .invalidate_many(["snapshots", "branches", "system"]);
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

#[derive(Deserialize)]
struct DiffQuery {
    base: Option<String>,
    database: Option<String>,
}

/// The branch to compare with: `base`, else the parent, else (for a root branch) the branch itself.
async fn diff_base(
    state: &AppState,
    caller: &Principal,
    project: &Project,
    branch: &Branch,
    base: Option<&str>,
) -> RestResult<Branch> {
    match base {
        Some(slug) => load_source(state, caller, project, slug).await,
        None => Ok(load_parent(state, caller, branch)
            .await?
            .unwrap_or_else(|| branch.clone())),
    }
}

async fn get_schema_diff(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    ApiQuery(query): ApiQuery<DiffQuery>,
) -> RestResult {
    let (project, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let base = diff_base(&state, &caller, &project, &branch, query.base.as_deref()).await?;
    let database = database_name(&project, query.database.as_deref())?;
    let diff = state.kvistdb.compute_schema_diff(
        &project.id.to_string(),
        &base.slug,
        &branch.slug,
        &database,
    )?;
    Ok(Json(diff).into_response())
}

async fn get_data_diff(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    ApiQuery(query): ApiQuery<DiffQuery>,
) -> RestResult {
    let (project, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let base = diff_base(&state, &caller, &project, &branch, query.base.as_deref()).await?;
    Ok(Json(data_diff_inner(&state, &branch, &base)?).into_response())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestMerge {
    target: Option<String>,
    #[serde(default)]
    strategy: OnConflict,
    #[serde(default)]
    confirm_protected_write: bool,
}

async fn merge_branch(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    body: Option<ApiJson<RestMerge>>,
) -> RestResult {
    let body = body.map(|ApiJson(b)| b).unwrap_or_default();
    let (project, source) = path.load(&state, &caller, ApiKeyRole::Write).await?;
    let target = match &body.target {
        Some(slug) => {
            let target = BranchPath {
                project: Some(project.slug.clone()),
                branch: slug.clone(),
            };
            target.load(&state, &caller, ApiKeyRole::Write).await?.1
        }
        None => load_parent(&state, &caller, &source)
            .await?
            .ok_or_else(|| {
                RestError::bad_request("the root branch has no parent: give a 'target'")
            })?,
    };
    // `load_parent` only checked that the target may be read.
    caller.require_branch(target.project_id, &target.slug, ApiKeyRole::Write)?;
    if target.protected && !body.confirm_protected_write {
        return Err(RpcError::forbidden(format!(
            "Branch '{}' is protected. Send \"confirmProtectedWrite\": true to merge into it.",
            target.slug
        ))
        .into());
    }
    let out = merge_branch_inner(&state, &source, &target, body.strategy, &caller.actor).await?;
    state.realtime.invalidate("explorer");
    Ok(Json(out).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestQuery {
    sql: String,
    database: Option<String>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    confirm_protected_write: bool,
    as_of_commit: Option<i64>,
}

async fn run_query(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
    ApiJson(body): ApiJson<RestQuery>,
) -> RestResult {
    let (project, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    if is_mutating_sql(&body.sql) {
        let allowed = caller.require_role(ApiKeyRole::Write);
        if body.read_only || allowed.is_err() {
            // Tell about a syntax error as such.
            kvist_db::check_syntax(&body.sql)?;
        }
        allowed?;
        if body.read_only {
            return Err(RestError::bad_request(
                "'readOnly' is set, but this SQL is not a plain read",
            ));
        }
    }
    let input = RunSqlInput {
        branch_id: branch.id,
        database: Some(database_name(&project, body.database.as_deref())?),
        sql: body.sql,
        confirm_protected_write: Some(body.confirm_protected_write),
        as_of_commit: body.as_of_commit,
    };
    let out = run_sql_inner(&state, input, &caller.actor).await?;
    Ok(Json(out).into_response())
}

// ---------------------------------------------------------------------------------------------
// Inspecting a branch
// ---------------------------------------------------------------------------------------------

async fn get_metrics(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (project, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let metrics = branch_metrics(&state, &branch, &project.default_database)?;
    Ok(Json(metrics).into_response())
}

async fn get_logs(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (project, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let entries = state.kvistdb.telemetry().query_log(
        &project.id.to_string(),
        &branch.id.to_string(),
        MAX_LOG_ENTRIES,
    );
    Ok(Json(json!({ "entries": entries })).into_response())
}

async fn get_roles(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let ep = ensure_branch_running(&state, branch.id).await?;
    let roles = kvist_db::list_roles(&ep.backend, ep.password.as_deref()).await?;
    Ok(Json(json!({ "roles": roles })).into_response())
}

async fn get_databases(
    State(state): State<AppState>,
    Caller(caller): Caller,
    path: BranchPath,
) -> RestResult {
    let (_, branch) = path.load(&state, &caller, ApiKeyRole::Read).await?;
    let ep = ensure_branch_running(&state, branch.id).await?;
    let databases = kvist_db::list_databases_detailed(&ep.backend, ep.password.as_deref()).await?;
    Ok(Json(json!({ "databases": databases })).into_response())
}
