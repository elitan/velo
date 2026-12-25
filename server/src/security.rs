//! Control-plane authentication helpers, first-run admin bootstrap, and audit logging.

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use chrono::Utc;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::AppState;
use crate::features::api_keys::verify_bearer_token;

const MIN_PASSWORD_LEN: usize = 8;
const MAX_PASSWORD_LEN: usize = 128;

/// Enforce authentication on RPC procedures when `state.config.auth_required` is enabled.
/// Accepts either a valid `northstack` session cookie (`ctx.user()`) or an active
/// `Authorization: Bearer kvist_...` API key. Returns the actor identifier for audit logs.
pub async fn require_auth(ctx: &Ctx<AppState>) -> RpcResult<String> {
    if let Some(user) = ctx.user() {
        return Ok(user.email.clone());
    }

    if let Some(auth_header) = ctx.header("authorization")
        && let Some(token) = auth_header
            .strip_prefix("Bearer ")
            .or_else(|| auth_header.strip_prefix("bearer "))
        && verify_bearer_token(&ctx.state.db, token).await
    {
        return Ok(format!("api_key:{}", &token[..token.len().min(13)]));
    }

    if !ctx.state.config.auth_required {
        return Ok("local".to_string());
    }

    Err(RpcError::unauthorized(
        "Authentication required. Sign in to Kvist first.",
    ))
}

/// Record a high-impact control-plane action into `audit_logs`.
pub async fn record_audit(
    db: &SqlitePool,
    actor: &str,
    action: &str,
    target: &str,
    detail: Option<&str>,
) {
    let id = Uuid::now_v7();
    let now = Utc::now();
    if let Err(err) = sqlx::query!(
        r#"INSERT INTO audit_logs (id, actor, action, target, detail, created_at)
           VALUES ($1, $2, $3, $4, $5, $6)"#,
        id,
        actor,
        action,
        target,
        detail,
        now
    )
    .execute(db)
    .await
    {
        tracing::warn!(error = %err, action, target, "failed writing audit log entry");
    }
}

/// Returns `true` if at least one user account exists in `northstack_users`.
pub async fn has_any_users(db: &SqlitePool) -> sqlx::Result<bool> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM northstack_users")
        .fetch_one(db)
        .await?;
    Ok(count > 0)
}

/// Create the initial administrator account when zero users exist.
/// Atomically enforces single-admin bootstrap inside a `BEGIN IMMEDIATE` write transaction.
pub async fn setup_first_admin(
    db: &SqlitePool,
    raw_email: &str,
    password: &str,
    raw_name: Option<&str>,
) -> RpcResult<String> {
    let email = raw_email.trim().to_ascii_lowercase();
    ensure!(
        email.contains('@') && email.len() >= 3 && email.len() <= 254,
        "enter a valid email address"
    );
    ensure!(
        password.len() >= MIN_PASSWORD_LEN,
        "password must be at least {MIN_PASSWORD_LEN} characters"
    );
    ensure!(
        password.len() <= MAX_PASSWORD_LEN,
        "password must be at most {MAX_PASSWORD_LEN} characters"
    );

    let name = raw_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Admin")
        .to_string();

    let pw_owned = password.to_string();
    let password_hash = northstack::cpu::spawn(move || hash_password_argon2(&pw_owned))
        .await
        .map_err(RpcError::internal)?
        .map_err(RpcError::internal)?;

    let mut tx = northstack::db::begin(db).await?;
    let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM northstack_users")
        .fetch_one(&mut *tx)
        .await?;
    if existing > 0 {
        return Err(RpcError::forbidden(
            "An administrator account already exists. Sign in instead.",
        ));
    }

    let id = Uuid::now_v7();
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO northstack_users (id, email, name, password_hash, created_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(&email)
    .bind(&name)
    .bind(&password_hash)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    record_audit(
        db,
        &email,
        "auth.setup_admin",
        &email,
        Some("Created initial Kvist administrator account"),
    )
    .await;

    Ok(email)
}

/// Optional headless bootstrap: if `KVIST_ADMIN_EMAIL` and `KVIST_ADMIN_PASSWORD` are set
/// and no users exist yet, seed the initial admin account on startup.
pub async fn seed_admin_from_env(db: &SqlitePool) -> anyhow::Result<()> {
    let Ok(email) = std::env::var("KVIST_ADMIN_EMAIL") else {
        return Ok(());
    };
    let Ok(password) = std::env::var("KVIST_ADMIN_PASSWORD") else {
        return Ok(());
    };
    if email.trim().is_empty() || password.is_empty() {
        return Ok(());
    }
    if has_any_users(db).await? {
        return Ok(());
    }

    let name = std::env::var("KVIST_ADMIN_NAME").ok();
    match setup_first_admin(db, &email, &password, name.as_deref()).await {
        Ok(created) => {
            tracing::info!(email = %created, "seeded initial admin account from KVIST_ADMIN_EMAIL");
            Ok(())
        }
        Err(err) => anyhow::bail!("failed seeding KVIST_ADMIN_EMAIL: {err}"),
    }
}

fn hash_password_argon2(password: &str) -> anyhow::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("argon2 hash error: {e}"))?;
    Ok(hash.to_string())
}
