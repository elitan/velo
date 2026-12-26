use chrono::Utc;
use northstack::{Ctx, RpcResult, ensure};
use rand::Rng;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::types::*;
use crate::AppState;
use crate::db::ApiKey;
use crate::security::{record_audit, require_auth};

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
    let name = input.name.trim();
    ensure!(!name.is_empty(), "API key name is required");
    ensure!(name.chars().count() <= 80, "API key name is too long");

    let mut bytes = [0u8; 24];
    rand::rng().fill(&mut bytes);
    let hex_secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let token = format!("kvist_{hex_secret}");
    let prefix = format!("kvist_{}", &hex_secret[..8]);
    let hash = sha256_hex(&token);
    let id = Uuid::now_v7();
    let now = Utc::now();

    let key = sqlx::query_as!(
        ApiKey,
        r#"INSERT INTO api_keys (id, name, key_prefix, key_hash, last_used_at, revoked_at, created_at)
           VALUES ($1, $2, $3, $4, NULL, NULL, $5)
           RETURNING *"#,
        id,
        name,
        prefix,
        hash,
        now
    )
    .fetch_one(&ctx.state.db)
    .await?;

    record_audit(
        &ctx.state.db,
        &actor,
        "api_keys.create",
        &key.name,
        Some(&key.key_prefix),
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
    let revoked = sqlx::query!(
        r#"UPDATE api_keys SET revoked_at = $1 WHERE id = $2 AND revoked_at IS NULL"#,
        now,
        input.id
    )
    .execute(&ctx.state.db)
    .await?
    .rows_affected()
        > 0;

    if revoked {
        record_audit(
            &ctx.state.db,
            &actor,
            "api_keys.revoke",
            &input.id.to_string(),
            None,
        )
        .await;
    }

    if revoked && let Some(rt) = ctx.realtime() {
        rt.invalidate("apiKeys");
    }

    Ok(RevokeApiKeyOutput { revoked })
}

pub async fn verify_bearer_token(db: &SqlitePool, raw_token: &str) -> bool {
    let token = raw_token.trim();
    if !token.starts_with("kvist_") {
        return false;
    }
    let hash = sha256_hex(token);
    let Ok(Some(id)) = sqlx::query_scalar!(
        r#"SELECT id FROM api_keys WHERE key_hash = $1 AND revoked_at IS NULL"#,
        hash
    )
    .fetch_optional(db)
    .await
    else {
        return false;
    };

    let now = Utc::now();
    let _ = sqlx::query!(
        r#"UPDATE api_keys SET last_used_at = $1 WHERE id = $2"#,
        now,
        id
    )
    .execute(db)
    .await;
    true
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
