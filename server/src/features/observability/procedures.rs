use kvist_db as kdb;
use kvist_db::{CancelOutcome, MAX_LOG_ENTRIES, MAX_STATEMENTS};
use northstack::{Ctx, RpcError, RpcResult, ensure};
use rand::Rng;
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{Branch, Project};
use crate::errors::map_kvist_err;
use crate::ops::{ensure_branch_running, is_default_project};
use crate::security::{audit, require_auth};

/// The branch, if the caller may see it. With `project_id`, only if it belongs to that project.
///
/// Every procedure here starts with this: telemetry is then looked up by the ids of this row, so
/// nobody reaches the sessions of a branch by guessing process ids.
async fn authorize(
    ctx: &Ctx<AppState>,
    branch_id: Uuid,
    project_id: Option<Uuid>,
) -> RpcResult<(String, Branch)> {
    let actor = require_auth(ctx).await?;
    let branch = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, branch_id)
        .fetch_optional(&ctx.state.db)
        .await?
        .filter(|b| project_id.is_none_or(|p| p == b.project_id))
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
    Ok((actor, branch))
}

/// The ids that telemetry is stored under.
fn keys(branch: &Branch) -> (String, String) {
    (branch.project_id.to_string(), branch.id.to_string())
}

pub fn branch_metrics(
    state: &AppState,
    branch: &Branch,
    database: &str,
) -> kvist_core::Result<MetricsOutput> {
    let (project_id, branch_id) = keys(branch);
    let max_connections = state.config.proxy_max_connections_per_branch;
    state.kvistdb.branch_observability(
        &project_id,
        &branch_id,
        &branch.slug,
        database,
        max_connections as i64,
    )
}

pub async fn metrics(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<MetricsOutput> {
    let (_, branch) = authorize(&ctx, input.branch_id, input.project_id).await?;
    let db = input.database.as_deref().unwrap_or("postgres");
    branch_metrics(&ctx.state, &branch, db).map_err(map_kvist_err)
}

pub async fn sessions(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<SessionsOutput> {
    let (_, branch) = authorize(&ctx, input.branch_id, input.project_id).await?;
    let (project_id, branch_id) = keys(&branch);
    let telemetry = ctx.state.kvistdb.telemetry();
    Ok(SessionsOutput {
        sessions: telemetry.sessions(&project_id, &branch_id),
        max_connections: ctx.state.config.proxy_max_connections_per_branch as i64,
    })
}

pub async fn cancel_query(
    ctx: Ctx<AppState>,
    input: CancelQueryInput,
) -> RpcResult<CancelQueryOutput> {
    let (actor, branch) = authorize(&ctx, input.branch_id, Some(input.project_id)).await?;
    let (project_id, branch_id) = keys(&branch);
    let telemetry = ctx.state.kvistdb.telemetry();
    let cancelled =
        match telemetry.cancel_query(&project_id, &branch_id, input.pid, input.query_seq) {
            CancelOutcome::Cancelled => true,
            CancelOutcome::NotRunning => false,
            CancelOutcome::NotFound => {
                return Err(RpcError::not_found("this session has already ended"));
            }
        };
    if cancelled {
        audit(
            &ctx.state,
            &branch,
            &actor,
            "sessions.cancel_query",
            &format!("pid {}", input.pid),
            Some(&format!("branch={}", branch.slug)),
        )
        .await;
        ctx.state.realtime.invalidate("observability");
    }
    Ok(CancelQueryOutput { cancelled })
}

pub async fn terminate_session(
    ctx: Ctx<AppState>,
    input: TerminateSessionInput,
) -> RpcResult<TerminateSessionOutput> {
    let (actor, branch) = authorize(&ctx, input.branch_id, Some(input.project_id)).await?;
    let (project_id, branch_id) = keys(&branch);
    let telemetry = ctx.state.kvistdb.telemetry();
    if !telemetry.terminate_session(&project_id, &branch_id, input.pid) {
        return Err(RpcError::not_found("this session has already ended"));
    }
    audit(
        &ctx.state,
        &branch,
        &actor,
        "sessions.terminate",
        &format!("pid {}", input.pid),
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    ctx.state.realtime.invalidate("observability");
    Ok(TerminateSessionOutput { terminated: true })
}

pub async fn query_stats(
    ctx: Ctx<AppState>,
    input: QueryStatsInput,
) -> RpcResult<QueryStatsOutput> {
    let (_, branch) = authorize(&ctx, input.branch_id, input.project_id).await?;
    let (project_id, branch_id) = keys(&branch);
    let telemetry = ctx.state.kvistdb.telemetry();
    let mut stats = telemetry.query_stats(&project_id, &branch_id);
    if let Some(db) = &input.database {
        stats.queries.retain(|q| &q.database == db);
    }
    let limit = input.limit.unwrap_or(MAX_STATEMENTS as i64).max(1);
    stats.queries.truncate(limit as usize);
    Ok(stats)
}

pub async fn reset_query_stats(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ResetQueryStatsOutput> {
    let (actor, branch) = authorize(&ctx, input.branch_id, input.project_id).await?;
    let (project_id, branch_id) = keys(&branch);
    let telemetry = ctx.state.kvistdb.telemetry();
    let removed = telemetry.reset_query_stats(&project_id, &branch_id);
    audit(
        &ctx.state,
        &branch,
        &actor,
        "query_stats.reset",
        &branch.slug,
        Some(&format!("queries={removed}")),
    )
    .await;
    ctx.state.realtime.invalidate("observability.queryStats");
    Ok(ResetQueryStatsOutput {
        removed: removed as i64,
    })
}

pub async fn logs(ctx: Ctx<AppState>, input: BranchLogsInput) -> RpcResult<BranchLogsOutput> {
    let (_, branch) = authorize(&ctx, input.branch_id, input.project_id).await?;
    let (project_id, branch_id) = keys(&branch);
    let telemetry = ctx.state.kvistdb.telemetry();
    let mut entries = telemetry.query_log(&project_id, &branch_id, MAX_LOG_ENTRIES);
    if let Some(level) = &input.level {
        entries.retain(|e| e.level.eq_ignore_ascii_case(level));
    }
    let search = input.search.unwrap_or_default().to_ascii_lowercase();
    if !search.trim().is_empty() {
        entries.retain(|e| {
            let sqlstate = e.sqlstate.as_deref().unwrap_or_default();
            let text = [&e.query, &e.message, &e.application_name, &e.username].map(String::as_str);
            let text = format!("{} {sqlstate}", text.join(" ")).to_ascii_lowercase();
            search.split_whitespace().all(|word| text.contains(word))
        });
    }
    let limit = input.limit.unwrap_or(MAX_LOG_ENTRIES as i64).max(1);
    entries.truncate(limit as usize);
    Ok(BranchLogsOutput {
        entries,
        slow_query_ms: telemetry.slow_threshold().map(|d| d.as_millis() as i64),
    })
}

pub async fn schema_diff(
    ctx: Ctx<AppState>,
    input: SchemaDiffInput,
) -> RpcResult<SchemaDiffOutput> {
    let (_, target) = authorize(&ctx, input.branch_id, None).await?;

    let base = match input.base_branch_id.or(target.parent_branch_id) {
        Some(bid) => sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, bid)
            .fetch_optional(&ctx.state.db)
            .await?
            .filter(|b| b.project_id == target.project_id)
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
    authorize(&ctx, input.branch_id, input.project_id).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let roles = kdb::list_roles(&ep.backend, ep.password.as_deref())
        .await
        .map_err(map_kvist_err)?;
    Ok(ListRolesOutput { roles })
}

pub async fn create_role(
    ctx: Ctx<AppState>,
    input: CreateRoleInput,
) -> RpcResult<CreateRoleOutput> {
    let (actor, branch) = authorize(&ctx, input.branch_id, None).await?;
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
        &ep.backend,
        ep.password.as_deref(),
        name,
        &password,
        input.superuser.unwrap_or(false),
        input.can_create_db.unwrap_or(true),
    )
    .await
    .map_err(map_kvist_err)?;

    let uri = role_proxy_uri(&ctx.state, input.branch_id, name, &password).await?;
    audit(
        &ctx.state,
        &branch,
        &actor,
        "roles.create",
        name,
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    ctx.state.realtime.invalidate("observability");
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
    let (actor, branch) = authorize(&ctx, input.branch_id, None).await?;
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
    kdb::reset_role_password(&ep.backend, ep.password.as_deref(), name, &password)
        .await
        .map_err(map_kvist_err)?;

    let uri = role_proxy_uri(&ctx.state, input.branch_id, name, &password).await?;
    audit(
        &ctx.state,
        &branch,
        &actor,
        "roles.reset_password",
        name,
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    ctx.state.realtime.invalidate("observability");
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
    let (actor, branch) = authorize(&ctx, input.branch_id, None).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::delete_role(&ep.backend, ep.password.as_deref(), &input.name)
        .await
        .map_err(map_kvist_err)?;
    audit(
        &ctx.state,
        &branch,
        &actor,
        "roles.delete",
        &input.name,
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    ctx.state.realtime.invalidate("observability");
    Ok(DeleteRoleOutput { deleted: true })
}

pub async fn list_databases(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ListDatabasesOutput> {
    authorize(&ctx, input.branch_id, input.project_id).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let databases = kdb::list_databases_detailed(&ep.backend, ep.password.as_deref())
        .await
        .map_err(map_kvist_err)?;
    Ok(ListDatabasesOutput { databases })
}

pub async fn create_database(
    ctx: Ctx<AppState>,
    input: CreateDatabaseInput,
) -> RpcResult<CreateDatabaseOutput> {
    let (actor, branch) = authorize(&ctx, input.branch_id, None).await?;
    let name = input.name.trim();
    ensure!(!name.is_empty(), "database name is required");
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::create_database(
        &ep.backend,
        ep.password.as_deref(),
        name,
        input.owner.as_deref(),
    )
    .await
    .map_err(map_kvist_err)?;
    audit(
        &ctx.state,
        &branch,
        &actor,
        "databases.create",
        name,
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    ctx.state.realtime.invalidate("observability");
    Ok(CreateDatabaseOutput {
        name: name.to_string(),
    })
}

pub async fn delete_database(
    ctx: Ctx<AppState>,
    input: DeleteDatabaseInput,
) -> RpcResult<DeleteDatabaseOutput> {
    let (actor, branch) = authorize(&ctx, input.branch_id, None).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    kdb::delete_database(&ep.backend, ep.password.as_deref(), &input.name)
        .await
        .map_err(map_kvist_err)?;
    audit(
        &ctx.state,
        &branch,
        &actor,
        "databases.delete",
        &input.name,
        Some(&format!("branch={}", branch.slug)),
    )
    .await;
    ctx.state.realtime.invalidate("observability");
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
