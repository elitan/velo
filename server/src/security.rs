//! Control-plane authentication helpers, first-run admin bootstrap, and audit logging.

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use chrono::Utc;
use northstack::{Ctx, RpcError, RpcResult, ensure};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::AppState;
use crate::db::{ApiKey, ApiKeyRole, Branch, Project, Snapshot};
use crate::features::api_keys::authenticate_api_key;
use crate::features::explorer::SQL_PROTECTED;

const MIN_PASSWORD_LEN: usize = 8;
const MAX_PASSWORD_LEN: usize = 128;

/// Who sent a request, and what they may do.
#[derive(Debug, Clone)]
pub struct Principal {
    /// Name for the audit log.
    pub actor: String,
    /// `None` has full access: a signed-in user, or a server with authentication turned off.
    key: Option<ApiKey>,
}

/// `admin` includes `write`, which includes `read`.
fn rank(role: ApiKeyRole) -> u8 {
    match role {
        ApiKeyRole::Read => 0,
        ApiKeyRole::Write => 1,
        ApiKeyRole::Admin => 2,
    }
}

impl Principal {
    fn full_access(actor: impl Into<String>) -> Self {
        Self {
            actor: actor.into(),
            key: None,
        }
    }

    fn has_role(&self, need: ApiKeyRole) -> bool {
        self.key.as_ref().is_none_or(|k| rank(k.role) >= rank(need))
    }

    pub fn require_role(&self, need: ApiKeyRole) -> RpcResult<()> {
        if self.has_role(need) {
            return Ok(());
        }
        let need = match need {
            ApiKeyRole::Read => "read",
            ApiKeyRole::Write => "write",
            ApiKeyRole::Admin => "admin",
        };
        Err(RpcError::forbidden(format!(
            "This API key does not have the '{need}' role"
        )))
    }

    /// Not limited to a project or to some branches.
    pub fn is_unscoped(&self) -> bool {
        self.project_scope().is_none() && self.branch_prefix().is_none()
    }

    pub fn project_scope(&self) -> Option<Uuid> {
        self.key.as_ref().and_then(|k| k.project_id)
    }

    fn branch_prefix(&self) -> Option<&str> {
        self.key.as_ref().and_then(|k| k.branch_prefix.as_deref())
    }

    /// Database passwords give write access, so a `read` key never sees them.
    pub fn sees_passwords(&self) -> bool {
        self.has_role(ApiKeyRole::Write)
    }

    pub fn can_see_project(&self, project_id: Uuid) -> bool {
        self.project_scope().is_none_or(|id| id == project_id)
    }

    pub fn can_see_branch(&self, project_id: Uuid, slug: &str) -> bool {
        self.can_see_project(project_id) && self.branch_prefix().is_none_or(|p| slug.starts_with(p))
    }

    /// For actions on everything in a project, which a key limited to some branches must not do.
    pub fn require_whole_project(&self, project_id: Uuid, need: ApiKeyRole) -> RpcResult<()> {
        self.require_role(need)?;
        if self.can_see_project(project_id) && self.branch_prefix().is_none() {
            return Ok(());
        }
        Err(RpcError::forbidden(
            "This is outside the scope of this API key",
        ))
    }

    pub fn require_branch(&self, project_id: Uuid, slug: &str, need: ApiKeyRole) -> RpcResult<()> {
        self.require_role(need)?;
        if self.can_see_branch(project_id, slug) {
            return Ok(());
        }
        Err(RpcError::forbidden(format!(
            "Branch '{slug}' is outside the scope of this API key"
        )))
    }

    /// Whether data may be read *from* `branch` to create, reset or compare another branch. The
    /// root branch is always allowed: a key for `agent-` branches needs something to branch from.
    pub fn require_source(&self, branch: &Branch) -> RpcResult<()> {
        if branch.is_root && self.can_see_project(branch.project_id) {
            return Ok(());
        }
        self.require_branch(branch.project_id, &branch.slug, ApiKeyRole::Read)
    }

    /// For actions that no limited key may do, such as creating projects or managing API keys.
    pub fn require_full_access(&self) -> RpcResult<()> {
        if self.is_unscoped() && self.has_role(ApiKeyRole::Admin) {
            return Ok(());
        }
        Err(RpcError::forbidden(
            "This needs an API key with the 'admin' role and no project or branch scope",
        ))
    }
}

/// The token in an `Authorization` header. The scheme may have any case (RFC 9110).
pub fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.trim_start().split_once([' ', '\t'])?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Identify the API key behind a bearer token.
pub async fn authenticate_token(db: &SqlitePool, token: &str) -> RpcResult<Principal> {
    let key = authenticate_api_key(db, token).await?;
    Ok(Principal {
        actor: format!("api_key:{}", key.key_prefix),
        key: Some(key),
    })
}

/// Enforce authentication on RPC procedures when `state.config.auth_required` is enabled.
/// Accepts either a valid `northstack` session cookie (`ctx.user()`) or an
/// `Authorization: Bearer kvist_...` API key. Returns the actor identifier for audit logs.
///
/// RPC procedures belong to the dashboard and reach every project, so a key needs full access.
/// Limited keys use `/api/v1`, which checks their role and scope for every request.
pub async fn require_auth(ctx: &Ctx<AppState>) -> RpcResult<String> {
    if let Some(user) = ctx.user() {
        return Ok(user.email.clone());
    }

    // A key that is sent has to be good, also when authentication is turned off.
    if let Some(token) = ctx.header("authorization").and_then(bearer_token)
        && token.starts_with("kvist_")
    {
        let caller = authenticate_token(&ctx.state.db, token).await?;
        caller.require_full_access()?;
        return Ok(caller.actor);
    }

    if !ctx.state.config.auth_required {
        return Ok("local".to_string());
    }

    Err(RpcError::unauthorized(
        "Authentication required. Sign in to Kvist first.",
    ))
}

/// Authenticate a `/api/v1` request. Only API keys work here, so a dashboard session cookie can not
/// be used against it from another site.
pub async fn authenticate_rest(state: &AppState, headers: &HeaderMap) -> RpcResult<Principal> {
    // Expired keys count: a server must not open up because its last key ran out.
    let keys = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "c!: i64" FROM api_keys WHERE revoked_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await?;
    if keys == 0 {
        if state.config.allow_open_api {
            return Ok(Principal::full_access("open_api"));
        }
        return Err(RpcError::unauthorized(
            "No API keys configured. Create an API key in the Kvist dashboard (or set KVIST_ALLOW_OPEN_API=1 for local dev).",
        ));
    }
    let header = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| RpcError::unauthorized("Missing Authorization: Bearer <token> header"))?;
    let token = bearer_token(header)
        .ok_or_else(|| RpcError::unauthorized("Invalid Authorization scheme"))?;
    authenticate_token(&state.db, token).await
}

/// The project and branch that an audit log entry is about.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditScope {
    pub project_id: Option<Uuid>,
    pub branch_id: Option<Uuid>,
}

impl AuditScope {
    pub fn project(id: Uuid) -> Self {
        Self {
            project_id: Some(id),
            branch_id: None,
        }
    }
}

impl From<&Project> for AuditScope {
    fn from(project: &Project) -> Self {
        Self::project(project.id)
    }
}

impl From<&Branch> for AuditScope {
    fn from(branch: &Branch) -> Self {
        Self {
            project_id: Some(branch.project_id),
            branch_id: Some(branch.id),
        }
    }
}

impl From<&Snapshot> for AuditScope {
    fn from(snapshot: &Snapshot) -> Self {
        Self {
            project_id: Some(snapshot.project_id),
            branch_id: Some(snapshot.branch_id),
        }
    }
}

/// Record a high-impact action, and show it in open audit logs.
pub async fn audit(
    state: &AppState,
    scope: impl Into<AuditScope>,
    actor: &str,
    action: &str,
    target: &str,
    detail: Option<&str>,
) {
    insert_audit(&state.db, scope.into(), actor, action, target, detail).await;
    state
        .realtime
        .invalidate_many(["system.auditLogs", "system.auditActions"]);
}

/// Like [`audit`], for actions that belong to no project and happen without an `AppState`.
pub async fn record_audit(
    db: &SqlitePool,
    actor: &str,
    action: &str,
    target: &str,
    detail: Option<&str>,
) {
    insert_audit(db, AuditScope::default(), actor, action, target, detail).await;
}

async fn insert_audit(
    db: &SqlitePool,
    scope: AuditScope,
    actor: &str,
    action: &str,
    target: &str,
    detail: Option<&str>,
) {
    let id = Uuid::now_v7();
    let now = Utc::now();
    if let Err(err) = sqlx::query!(
        r#"INSERT INTO audit_logs (id, actor, action, target, detail, created_at, project_id, branch_id)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
        id,
        actor,
        action,
        target,
        detail,
        now,
        scope.project_id,
        scope.branch_id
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

/// Older versions stored the SQL of confirmed writes with its values. A migration marked those
/// entries; take the values out before anybody can read or search them.
pub async fn redact_old_audit_logs(db: &SqlitePool) -> anyhow::Result<()> {
    let mut tx = northstack::db::begin(db).await?;
    let old = sqlx::query!(
        r#"SELECT id AS "id!: Uuid", detail FROM audit_logs
           WHERE action = 'explorer.sql_protected_raw'"#
    )
    .fetch_all(&mut *tx)
    .await?;
    for log in &old {
        let detail = log.detail.as_deref().map(kvist_db::redact_sql);
        sqlx::query!(
            r#"UPDATE audit_logs SET action = $1, detail = $2 WHERE id = $3"#,
            SQL_PROTECTED,
            detail,
            log.id
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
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
