use northstack::{Ctx, RpcError, RpcResult, ensure};
use rand::Rng;
use velo_engine as eng;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, Project};
use crate::errors::map_velo_err;
use crate::ops::{ensure_branch_running, is_default_project};
use crate::security::{record_audit, require_auth};

pub async fn metrics(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<MetricsOutput> {
    require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");
    eng::collect_branch_observability(port, db)
        .await
        .map_err(map_velo_err)
}

pub async fn query_stats(
    ctx: Ctx<AppState>,
    input: QueryStatsInput,
) -> RpcResult<QueryStatsOutput> {
    require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");
    let limit = input.limit.unwrap_or(30);
    eng::collect_query_stats(port, db, limit)
        .await
        .map_err(map_velo_err)
}

pub async fn reset_query_stats(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ResetQueryStatsOutput> {
    require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");
    eng::reset_query_stats(port, db)
        .await
        .map_err(map_velo_err)?;
    Ok(ResetQueryStatsOutput { reset: true })
}

pub async fn logs(ctx: Ctx<AppState>, input: BranchLogsInput) -> RpcResult<BranchLogsOutput> {
    require_auth(&ctx).await?;
    let branch = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("branch not found"))?;

    let log_path = ctx
        .state
        .engine
        .slot_dir_path(&branch.slot_id)
        .join("postgres.log");
    let limit = input.limit.unwrap_or(150).clamp(1, 500) as usize;
    let entries = eng::read_postgres_logs(
        &log_path,
        input.level.as_deref(),
        input.search.as_deref(),
        limit,
    )
    .await;

    Ok(BranchLogsOutput { entries })
}

pub async fn schema_diff(
    ctx: Ctx<AppState>,
    input: SchemaDiffInput,
) -> RpcResult<SchemaDiffOutput> {
    require_auth(&ctx).await?;
    let target = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("target branch not found"))?;

    let base = match input.base_branch_id.or(target.parent_branch_id) {
        Some(bid) => sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, bid)
            .fetch_optional(&ctx.state.db)
            .await?
            .ok_or_else(|| RpcError::not_found("base branch not found"))?,
        None => sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE project_id = $1 AND is_root = true LIMIT 1"#,
            target.project_id
        )
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("base branch not found"))?,
    };

    let (base_port, target_port) = tokio::try_join!(
        async {
            ensure_branch_running(&ctx.state, base.id)
                .await
                .map_err(map_velo_err)
        },
        async {
            ensure_branch_running(&ctx.state, target.id)
                .await
                .map_err(map_velo_err)
        }
    )?;

    let db = input.database.as_deref().unwrap_or("postgres");
    eng::compute_schema_diff(
        ctx.state.engine.runtime().binaries(),
        base_port,
        &base.slug,
        target_port,
        &target.slug,
        db,
    )
    .await
    .map_err(map_velo_err)
}

pub async fn list_roles(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ListRolesOutput> {
    require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    let roles = eng::list_roles(port).await.map_err(map_velo_err)?;
    Ok(ListRolesOutput { roles })
}

pub async fn create_role(
    ctx: Ctx<AppState>,
    input: CreateRoleInput,
) -> RpcResult<CreateRoleOutput> {
    let actor = require_auth(&ctx).await?;
    let name = input.name.trim();
    ensure!(!name.is_empty(), "role name is required");
    let password = input
        .password
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(generate_password);

    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    eng::create_role(
        port,
        name,
        &password,
        input.superuser.unwrap_or(false),
        input.can_create_db.unwrap_or(true),
    )
    .await
    .map_err(map_velo_err)?;

    let uri = role_proxy_uri(&ctx.state, input.branch_id, name, &password).await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "roles.create",
        name,
        Some(&format!("branch={}", input.branch_id)),
    )
    .await;
    Ok(CreateRoleOutput {
        name: name.to_string(),
        password,
        connection_uri: uri,
    })
}

pub async fn reset_role_password(
    ctx: Ctx<AppState>,
    input: ResetRolePasswordInput,
) -> RpcResult<CreateRoleOutput> {
    let actor = require_auth(&ctx).await?;
    let name = input.name.trim();
    ensure!(!name.is_empty(), "role name is required");
    let password = input
        .password
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(generate_password);

    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    eng::reset_role_password(port, name, &password)
        .await
        .map_err(map_velo_err)?;

    let uri = role_proxy_uri(&ctx.state, input.branch_id, name, &password).await?;
    record_audit(
        &ctx.state.db,
        &actor,
        "roles.reset_password",
        name,
        Some(&format!("branch={}", input.branch_id)),
    )
    .await;
    Ok(CreateRoleOutput {
        name: name.to_string(),
        password,
        connection_uri: uri,
    })
}

pub async fn delete_role(
    ctx: Ctx<AppState>,
    input: DeleteRoleInput,
) -> RpcResult<DeleteRoleOutput> {
    let actor = require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    eng::delete_role(port, &input.name)
        .await
        .map_err(map_velo_err)?;
    record_audit(
        &ctx.state.db,
        &actor,
        "roles.delete",
        &input.name,
        Some(&format!("branch={}", input.branch_id)),
    )
    .await;
    Ok(DeleteRoleOutput { deleted: true })
}

pub async fn list_databases(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ListDatabasesOutput> {
    require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    let databases = eng::list_databases_detailed(port)
        .await
        .map_err(map_velo_err)?;
    Ok(ListDatabasesOutput { databases })
}

pub async fn create_database(
    ctx: Ctx<AppState>,
    input: CreateDatabaseInput,
) -> RpcResult<CreateDatabaseOutput> {
    let actor = require_auth(&ctx).await?;
    let name = input.name.trim();
    ensure!(!name.is_empty(), "database name is required");
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    eng::create_database(port, name, input.owner.as_deref())
        .await
        .map_err(map_velo_err)?;
    record_audit(
        &ctx.state.db,
        &actor,
        "databases.create",
        name,
        Some(&format!("branch={}", input.branch_id)),
    )
    .await;
    Ok(CreateDatabaseOutput {
        name: name.to_string(),
    })
}

pub async fn delete_database(
    ctx: Ctx<AppState>,
    input: DeleteDatabaseInput,
) -> RpcResult<DeleteDatabaseOutput> {
    let actor = require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_velo_err)?;
    eng::delete_database(port, &input.name)
        .await
        .map_err(map_velo_err)?;
    record_audit(
        &ctx.state.db,
        &actor,
        "databases.delete",
        &input.name,
        Some(&format!("branch={}", input.branch_id)),
    )
    .await;
    Ok(DeleteDatabaseOutput { deleted: true })
}

async fn role_proxy_uri(
    state: &AppState,
    branch_id: uuid::Uuid,
    role_name: &str,
    password: &str,
) -> RpcResult<String> {
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_one(&state.db)
        .await?;
    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        branch.project_id
    )
    .fetch_one(&state.db)
    .await?;
    let is_default = is_default_project(&state.db, project.id).await;
    let route_key = if is_default {
        branch.slug
    } else {
        format!("{}/{}", project.slug, branch.slug)
    };
    let sslmode = if state.config.proxy_tls_enabled() {
        "require"
    } else {
        "disable"
    };
    Ok(format!(
        "postgresql://{role_name}%40{route_key}:{password}@{}:{}/{}?sslmode={sslmode}",
        state.config.proxy_host, state.config.proxy_port, project.default_database
    ))
}

fn generate_password() -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut rng = rand::rng();
    (0..24)
        .map(|_| {
            let idx = rng.random_range(0..CHARS.len());
            CHARS[idx] as char
        })
        .collect()
}
