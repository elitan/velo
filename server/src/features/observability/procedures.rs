use kvist_engine as eng;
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
    if let Some(kdb) = ctx.state.kvistdb.as_ref() {
        let branch = sqlx::query_as!(
            Branch,
            r#"SELECT * FROM branches WHERE id = $1"#,
            input.branch_id
        )
        .fetch_optional(&ctx.state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))?;
        let store = kdb
            .get_or_open_store(&branch.project_id.to_string())
            .map_err(map_kvist_err)?;
        let st = store.stats();
        let total_reads = st.cache_hits + st.cache_misses;
        let hit_ratio = if total_reads > 0 {
            (st.cache_hits as f64 / total_reads as f64) * 100.0
        } else {
            100.0
        };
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
        return Ok(eng::BranchObservability {
            database: input.database.unwrap_or_else(|| "postgres".into()),
            database_size_bytes: (st.next_page_id * kvist_db::PAGE_SIZE as u64) as i64,
            wal_lsn: format!("0/{:X}", st.wal_lsn.max(1)),
            in_recovery: false,
            active_backends: active,
            idle_backends: 0,
            waiting_backends: 0,
            max_connections: 10_000,
            cache_hit_ratio: (hit_ratio * 100.0).round() / 100.0,
            xact_commit: st.commits as i64,
            xact_rollback: 0,
            tup_fetched: st.cache_hits as i64,
            tup_inserted: st.commits as i64,
            tup_updated: 0,
            tup_deleted: 0,
            deadlocks: 0,
            temp_bytes: 0,
            sessions: Vec::new(),
        });
    }
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");
    eng::collect_branch_observability(port, db)
        .await
        .map_err(map_kvist_err)
}

pub async fn query_stats(
    ctx: Ctx<AppState>,
    input: QueryStatsInput,
) -> RpcResult<QueryStatsOutput> {
    require_auth(&ctx).await?;
    if ctx.state.kvistdb.is_some() {
        return Ok(eng::QueryStatsResult {
            enabled: false,
            queries: Vec::new(),
        });
    }
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");
    let limit = input.limit.unwrap_or(30);
    eng::collect_query_stats(port, db, limit)
        .await
        .map_err(map_kvist_err)
}

pub async fn reset_query_stats(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ResetQueryStatsOutput> {
    require_auth(&ctx).await?;
    if ctx.state.kvistdb.is_some() {
        return Ok(ResetQueryStatsOutput { reset: true });
    }
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");
    eng::reset_query_stats(port, db)
        .await
        .map_err(map_kvist_err)?;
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

    let Some(eng) = &ctx.state.engine else {
        return Ok(BranchLogsOutput {
            entries: Vec::new(),
        });
    };
    let log_path = eng.slot_dir_path(&branch.slot_id).join("postgres.log");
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
                .map_err(map_kvist_err)
        },
        async {
            ensure_branch_running(&ctx.state, target.id)
                .await
                .map_err(map_kvist_err)
        }
    )?;

    if let Some(vdb) = &ctx.state.kvistdb {
        let t0 = std::time::Instant::now();
        let all_diffs = vdb
            .sql_data_diff(&target.project_id.to_string(), &base.slug, &target.slug)
            .map_err(map_kvist_err)?;
        let schema_diffs: Vec<_> = all_diffs
            .into_iter()
            .filter(|d| d.kind == "schema")
            .collect();
        let mut added = 0usize;
        let mut removed = 0usize;
        let mut diff_lines = Vec::new();
        let mut unified = vec![format!("--- {}\n+++ {}", base.slug, target.slug)];
        let mut base_ln = 1usize;
        let mut target_ln = 1usize;
        for d in &schema_diffs {
            match d.change.as_str() {
                "ADDED" => {
                    added += 1;
                    let ddl = format!(
                        "CREATE TABLE {};",
                        d.new_value.as_deref().unwrap_or(&d.table_name)
                    );
                    unified.push(format!("+ {ddl}"));
                    diff_lines.push(eng::DiffLine {
                        kind: "added".into(),
                        content: ddl,
                        base_line: None,
                        target_line: Some(target_ln),
                    });
                    target_ln += 1;
                }
                "REMOVED" => {
                    removed += 1;
                    let ddl = format!(
                        "DROP TABLE {}; -- was {}",
                        d.table_name,
                        d.old_value.as_deref().unwrap_or("")
                    );
                    unified.push(format!("- {ddl}"));
                    diff_lines.push(eng::DiffLine {
                        kind: "removed".into(),
                        content: ddl,
                        base_line: Some(base_ln),
                        target_line: None,
                    });
                    base_ln += 1;
                }
                _ => {
                    if let Some(before) = &d.old_value {
                        removed += 1;
                        unified.push(format!("- {before}"));
                        diff_lines.push(eng::DiffLine {
                            kind: "removed".into(),
                            content: before.clone(),
                            base_line: Some(base_ln),
                            target_line: None,
                        });
                        base_ln += 1;
                    }
                    if let Some(after) = &d.new_value {
                        added += 1;
                        unified.push(format!("+ {after}"));
                        diff_lines.push(eng::DiffLine {
                            kind: "added".into(),
                            content: after.clone(),
                            base_line: None,
                            target_line: Some(target_ln),
                        });
                        target_ln += 1;
                    }
                }
            }
        }
        return Ok(eng::SchemaDiffResult {
            base_label: base.slug,
            target_label: target.slug,
            database: input.database.unwrap_or_else(|| "postgres".into()),
            identical: schema_diffs.is_empty(),
            added_lines: added,
            removed_lines: removed,
            duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
            lines: diff_lines,
            unified_diff: unified.join("\n"),
        });
    }

    let db = input.database.as_deref().unwrap_or("postgres");
    eng::compute_schema_diff(
        ctx.state.pg_engine()?.runtime().binaries(),
        base_port,
        &base.slug,
        target_port,
        &target.slug,
        db,
    )
    .await
    .map_err(map_kvist_err)
}

pub async fn list_roles(
    ctx: Ctx<AppState>,
    input: BranchObservabilityInput,
) -> RpcResult<ListRolesOutput> {
    require_auth(&ctx).await?;
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let roles = eng::list_roles(port).await.map_err(map_kvist_err)?;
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
        .map_err(map_kvist_err)?;
    eng::create_role(
        port,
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

    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    eng::reset_role_password(port, name, &password)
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
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    eng::delete_role(port, &input.name)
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
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let databases = eng::list_databases_detailed(port)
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
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    eng::create_database(port, name, input.owner.as_deref())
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
    let port = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    eng::delete_database(port, &input.name)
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
