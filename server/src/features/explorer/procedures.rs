use std::time::Duration;

use kvist_core::KvistError;
use kvist_db::{
    execute_sql_at_commit, get_table_rows, is_mutating_sql, list_databases, list_schemas,
    list_tables, redact_sql,
};
use northstack::{Ctx, RpcError, RpcResult, ensure};

use super::types::*;
use crate::AppState;
use crate::db::Branch;
use crate::errors::map_kvist_err;
use crate::ops::ensure_branch_running;
use crate::security::{audit, require_auth};

/// Audit log action of a confirmed write to a protected branch.
pub const SQL_PROTECTED: &str = "explorer.sql_protected";

pub async fn metadata(
    ctx: Ctx<AppState>,
    input: ExplorerMetadataInput,
) -> RpcResult<ExplorerMetadataOutput> {
    require_auth(&ctx).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let pw = ep.password.as_deref();

    let databases = list_databases(&ep.backend, pw)
        .await
        .map_err(map_kvist_err)?;
    let selected_database = input
        .database
        .filter(|d| databases.contains(d))
        .or_else(|| {
            if databases.iter().any(|d| d == "postgres") {
                Some("postgres".to_string())
            } else {
                databases.first().cloned()
            }
        })
        .unwrap_or_else(|| "postgres".to_string());

    let schemas = list_schemas(&ep.backend, &selected_database, pw)
        .await
        .map_err(map_kvist_err)?;
    let selected_schema = input
        .schema
        .filter(|s| schemas.contains(s))
        .or_else(|| {
            if schemas.iter().any(|s| s == "public") {
                Some("public".to_string())
            } else {
                schemas.first().cloned()
            }
        })
        .unwrap_or_else(|| "public".to_string());

    let tables = list_tables(&ep.backend, &selected_database, pw, &selected_schema)
        .await
        .map_err(map_kvist_err)?;

    Ok(ExplorerMetadataOutput {
        databases,
        selected_database,
        schemas,
        selected_schema,
        tables,
    })
}

pub async fn rows(ctx: Ctx<AppState>, input: ExplorerRowsInput) -> RpcResult<ExplorerRowsOutput> {
    require_auth(&ctx).await?;
    let ep = ensure_branch_running(&ctx.state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let page = get_table_rows(
        &ep.backend,
        &input.database,
        ep.password.as_deref(),
        &input.schema,
        &input.table,
        input.offset.unwrap_or(0),
        input.limit.unwrap_or(50),
    )
    .await
    .map_err(map_kvist_err)?;
    Ok(page)
}

pub async fn run_sql(ctx: Ctx<AppState>, input: RunSqlInput) -> RpcResult<RunSqlOutput> {
    let actor = require_auth(&ctx).await?;
    run_sql_inner(&ctx.state, input, &actor, false).await
}

/// With `read_only`, SQL that looks like a read must not change anything through a view either. The
/// caller has refused all other SQL. The same goes for a protected branch without a confirmation.
pub async fn run_sql_inner(
    state: &AppState,
    input: RunSqlInput,
    actor: &str,
    read_only: bool,
) -> RpcResult<RunSqlOutput> {
    let sql = input.sql.trim();
    ensure!(!sql.is_empty(), "SQL query cannot be empty");
    ensure!(sql.len() <= 200_000, "SQL query is too large");

    let branch = sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE id = $1"#,
        input.branch_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("branch not found"))?;

    let mutating = is_mutating_sql(sql);
    let needs_confirmation = || {
        RpcError::forbidden(format!(
            "Branch '{}' is protected. Confirm protected write before running mutating SQL.",
            branch.slug
        ))
    };
    let unconfirmed = branch.protected && input.confirm_protected_write != Some(true);
    if unconfirmed && mutating {
        // SQL that can't be read counts as a write, but agreeing to it would not help.
        kvist_db::check_syntax(sql).map_err(map_kvist_err)?;
        return Err(needs_confirmation());
    }

    let ep = ensure_branch_running(state, input.branch_id)
        .await
        .map_err(map_kvist_err)?;
    let db = input.database.as_deref().unwrap_or("postgres");

    let result = execute_sql_at_commit(
        &ep.backend,
        db,
        ep.password.as_deref(),
        sql,
        input.as_of_commit,
        read_only || unconfirmed,
        Duration::from_secs(30),
    )
    .await
    .map_err(|e| match e {
        KvistError::ReadOnly(_) if unconfirmed && !read_only => needs_confirmation(),
        e => map_kvist_err(e),
    })?;
    if !result.command.starts_with("SELECT")
        && !result.command.starts_with("SHOW")
        && !result.command.starts_with("EXPLAIN")
    {
        state.realtime.invalidate("explorer");
    }

    if branch.protected && mutating {
        let preview = redact_sql(sql);
        audit(
            state,
            &branch,
            actor,
            SQL_PROTECTED,
            &branch.slug,
            Some(&preview),
        )
        .await;
    }
    Ok(RunSqlOutput { result })
}
