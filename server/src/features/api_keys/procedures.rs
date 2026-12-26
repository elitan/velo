use chrono::Utc;
use kvist_core::naming::display_name;
use kvist_core::normalize_slug;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use rand::Rng;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::{ApiKey, ApiKeyRole};
use crate::errors::map_kvist_err;
use crate::security::{AuditScope, audit, require_auth};

pub async fn list(ctx: Ctx<AppState>, _input: ()) -> RpcResult<ListApiKeysOutput> {
    require_auth(&ctx).await?;
    let keys = sqlx::query_as!(ApiKey, r#"SELECT * FROM api_keys ORDER BY created_at DESC"#)
        .fetch_all(&ctx.state.db)
        .await?;
    Ok(ListApiKeysOutput {
        keys,
        allow_open_api: ctx.state.config.allow_open_api,
    })
}

pub async fn create(ctx: Ctx<AppState>, input: CreateApiKeyInput) -> RpcResult<CreateApiKeyOutput> {
    let actor = require_auth(&ctx).await?;
    let name = display_name(&input.name, "API key", 80).map_err(map_kvist_err)?;
    if let Some(project_id) = input.project_id {
        sqlx::query_scalar!(r#"SELECT id FROM projects WHERE id = $1"#, project_id)
            .fetch_optional(&ctx.state.db)
            .await?
            .ok_or_else(|| RpcError::not_found("project not found"))?;
    }
    let branch_prefix = input
        .branch_prefix
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(normalize_slug)
        .transpose()
        .map_err(map_kvist_err)?;

    let mut bytes = [0u8; 24];
    rand::rng().fill(&mut bytes);
    let hex_secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let token = format!("kvist_{hex_secret}");
    let prefix = format!("kvist_{}", &hex_secret[..8]);
    let now = Utc::now();
    ensure!(
        input.expires_at.is_none_or(|at| at > now),
        "the expiry time must be in the future"
    );

    let key = ApiKey {
        id: Uuid::now_v7(),
        name,
        key_prefix: prefix,
        key_hash: sha256_hex(&token),
        last_used_at: None,
        revoked_at: None,
        created_at: now,
        project_id: input.project_id,
        branch_prefix,
        role: input.role.unwrap_or(ApiKeyRole::Admin),
        expires_at: input.expires_at,
    };
    // No `RETURNING *`: sqlx takes the bound NULLs for values that are never NULL.
    sqlx::query!(
        r#"INSERT INTO api_keys
           (id, name, key_prefix, key_hash, created_at, project_id, branch_prefix, role, expires_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
        key.id,
        key.name,
        key.key_prefix,
        key.key_hash,
        key.created_at,
        key.project_id,
        key.branch_prefix,
        key.role,
        key.expires_at
    )
    .execute(&ctx.state.db)
    .await?;

    audit(
        &ctx.state,
        AuditScope {
            project_id: key.project_id,
            branch_id: None,
        },
        &actor,
        "api_keys.create",
        &key.name,
        Some(&format!(
            "{} role={:?} project={} branches={}",
            key.key_prefix,
            key.role,
            key.project_id.map_or("*".into(), |id| id.to_string()),
            key.branch_prefix.as_deref().unwrap_or(""),
        )),
    )
    .await;

    if let Some(rt) = ctx.realtime() {
        rt.invalidate("apiKeys");
    }

    Ok(CreateApiKeyOutput { key, token })
}

pub async fn revoke(ctx: Ctx<AppState>, input: RevokeApiKeyInput) -> RpcResult<RevokeApiKeyOutput> {
    let actor = require_auth(&ctx).await?;
    let now = Utc::now();
    let key = sqlx::query!(
        r#"UPDATE api_keys SET revoked_at = $1 WHERE id = $2 AND revoked_at IS NULL
           RETURNING name AS "name!", key_prefix AS "key_prefix!", project_id AS "project_id: Uuid""#,
        now,
        input.id
    )
    .fetch_optional(&ctx.state.db)
    .await?;
    let revoked = key.is_some();

    if let Some(key) = key {
        audit(
            &ctx.state,
            AuditScope {
                project_id: key.project_id,
                branch_id: None,
            },
            &actor,
            "api_keys.revoke",
            &key.name,
            Some(&key.key_prefix),
        )
        .await;
    }

    if revoked && let Some(rt) = ctx.realtime() {
        rt.invalidate("apiKeys");
    }

    Ok(RevokeApiKeyOutput { revoked })
}

/// An authenticated request rewrites `last_used_at` only when it is at least this old.
const LAST_USED_RESOLUTION: chrono::Duration = chrono::Duration::seconds(60);

/// Look up the key behind a bearer token. Unknown, revoked and expired keys are `UNAUTHORIZED`.
pub async fn authenticate_api_key(db: &SqlitePool, raw_token: &str) -> RpcResult<ApiKey> {
    let token = raw_token.trim();
    let invalid = || RpcError::unauthorized("Invalid or revoked API key");
    if !token.starts_with("kvist_") {
        return Err(invalid());
    }
    let hash = sha256_hex(token);
    let key = sqlx::query_as!(
        ApiKey,
        r#"SELECT * FROM api_keys WHERE key_hash = $1 AND revoked_at IS NULL"#,
        hash
    )
    .fetch_optional(db)
    .await?
    .ok_or_else(invalid)?;

    let now = Utc::now();
    if key.expires_at.is_some_and(|at| at <= now) {
        return Err(RpcError::unauthorized("This API key has expired"));
    }
    // Skipped while recent, so that reads do not queue for SQLite's single write lock. A time in
    // the future (the clock moved back) counts as old.
    if key
        .last_used_at
        .is_none_or(|at| (now - at).abs() >= LAST_USED_RESOLUTION)
    {
        let _ = sqlx::query!(
            r#"UPDATE api_keys SET last_used_at = $1 WHERE id = $2"#,
            now,
            key.id
        )
        .execute(db)
        .await;
    }
    Ok(key)
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
