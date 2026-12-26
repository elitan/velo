use kvist_db as kdb;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use rand::Rng;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, Project};
use crate::errors::map_kvist_err;
use crate::ops::{ensure_branch_running, is_default_project};
use crate::security::{record_audit, require_auth};

pub async fn metrics(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<MetricsOutput> {
    require_auth(&ctx).await?;
    let branch = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.branch_id
    )
    .fetch_optional(&ctx.state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("branch not found"))?;
    let proxy_st = ctx
        .state
        .routes
        .all_stats()
        .into_iter()
        .find(|s| s.branch_id == branch.id.to_string());
    let active = proxy_st
        .as_ref()
        .map(|s| s.active_connections as i64)
        .unwrap_or(0);
    let db = input.database.as_deref().unwrap_or("postgres");
    ctx.state
        .kvistdb
        .branch_observability(&branch.project_id.to_string(), db, active)
        .map_err(map_kvist_err)
}

pub async fn query_stats(
    ctx: Ctx<AppState>,
    _input: QueryStatsInput,
) -> RpcResult<QueryStatsOutput> {
    require_auth(&ctx).await?;
    Ok(kdb::QueryStatsResult {
        enabled: false,
        queries: Vec::new(),
    })
}

pub async fn reset_query_stats(
    ctx: Ctx<AppState>,
    _input: BranchObservabilityInput,
) -> RpcResult<ResetQueryStatsOutput> {
    require_auth(&ctx).await?;
    Ok(ResetQueryStatsOutput { reset: true })
}

pub async fn logs(ctx: Ctx<AppState>, _input: BranchLogsInput) -> RpcResult<BranchLogsOutput> {
    require_auth(&ctx).await?;
    Ok(BranchLogsOutput {
        entries: Vec::new(),
    })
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

    let db = input.database.as_deref().unwrap_or("postgres");
    ctx.state
        .kvistdb
        .compute_schema_diff(&target.project_id.to_string(), &base.slug, &target.slug, db)
        .map_err(map_kvist_err)
}

pub async fn list_roles(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ListRolesOutput> {
    require_auth(&ctx).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let roles = kdb::list_roles(ep.port, ep.password.as_deref())
        .await
        .map_err(map_kvist_err)?;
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

    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::create_role(
        ep.port,
        ep.password.as_deref(),
        name,
        &password,
        input.superuser.unwrap_or(false),
        input.can_create_db.unwrap_or(true),
    )
    .await
    .map_err(map_kvist_err)?;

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

    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::reset_role_password(ep.port, ep.password.as_deref(), name, &password)
        .await
        .map_err(map_kvist_err)?;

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
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::delete_role(ep.port, ep.password.as_deref(), &input.name)
        .await
        .map_err(map_kvist_err)?;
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
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let databases = kdb::list_databases_detailed(ep.port, ep.password.as_deref())
        .await
        .map_err(map_kvist_err)?;
    Ok(ListDatabasesOutput { databases })
}

pub async fn create_database(
    ctx: Ctx<AppState>,
    input: CreateDatabaseInput,
) -> RpcResult<CreateDatabaseOutput> {
    let actor = require_auth(&ctx).await?;
    let name = input.name.trim();
    ensure!(!name.is_empty(), "database name is required");
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::create_database(
        ep.port,
        ep.password.as_deref(),
        name,
        input.owner.as_deref(),
    )
    .await
    .map_err(map_kvist_err)?;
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
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::delete_database(ep.port, ep.password.as_deref(), &input.name)
        .await
        .map_err(map_kvist_err)?;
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
        branch.slug.clone()
    } else {
        format!("{}/{}", project.slug, branch.slug)
    };
    // KvistDB authenticates every wire connection with the branch's SCRAM-SHA-256 password.
    let effective_pw = state
        .kvistdb
        .branch_password(
            &project.id.to_string(),
            &branch.slug,
            branch.password_version.max(1) as u64,
        )
        .map_err(map_kvist_err)?
        .unwrap_or_else(|| password.to_string());
    Ok(format_role_proxy_uri(
        &state.config,
        role_name,
        &route_key,
        &effective_pw,
        &project.default_database,
    ))
}

fn format_role_proxy_uri(
    config: &crate::KvistRuntimeConfig,
    role_name: &str,
    route_key: &str,
    password: &str,
    database: &str,
) -> String {
    let encoded_route = crate::ops::percent_encode_uri_component(route_key);
    let encoded_role = crate::ops::percent_encode_uri_component(role_name);
    let encoded_db = crate::ops::percent_encode_uri_component(database);
    let encoded_pw = crate::ops::percent_encode_uri_component(password);
    let sslmode = if config.proxy_tls_enabled() {
        "require"
    } else {
        "disable"
    };
    format!(
        "postgresql://{encoded_role}%40{encoded_route}:{encoded_pw}@{}:{}/{encoded_db}?sslmode={sslmode}",
        config.formatted_proxy_public_host(),
        config.effective_proxy_public_port()
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_proxy_uri_uses_public_host_and_port() {
        let cfg = crate::KvistRuntimeConfig {
            proxy_host: "0.0.0.0".into(),
            proxy_port: 54320,
            proxy_public_host: Some("db.acme.example".into()),
            proxy_public_port: Some(5432),
            ..crate::KvistRuntimeConfig::default()
        };
        let uri = format_role_proxy_uri(&cfg, "app_user", "main", "secret", "postgres");
        assert_eq!(
            uri,
            "postgresql://app_user%40main:secret@db.acme.example:5432/postgres?sslmode=disable"
        );
    }
}
