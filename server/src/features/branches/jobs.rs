use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::features::branches::delete_branch_inner;

#[derive(Debug, Serialize, Deserialize)]
pub struct CleanupExpiredBranches;

impl northstack::Job for CleanupExpiredBranches {
    const KIND: &'static str = "branches.cleanup_expired";
}

pub async fn cleanup_expired_branches(
    state: AppState,
    _job: CleanupExpiredBranches,
) -> anyhow::Result<()> {
    let now = Utc::now();
    let expired = sqlx::query!(
        r#"SELECT b.id, b.slug
           FROM branches b
           WHERE b.is_root = false
             AND b.protected = false
             AND b.expires_at IS NOT NULL
             AND b.expires_at <= $1
             AND NOT EXISTS (SELECT 1 FROM branches c WHERE c.parent_branch_id = b.id)"#,
        now
    )
    .fetch_all(&state.db)
    .await?;

    for row in expired {
        tracing::info!(branch_id = %row.id, slug = %row.slug, "deleting TTL-expired branch");
        if let Err(err) = delete_branch_inner(&state, row.id).await {
            tracing::warn!(branch_id = %row.id, error = %err, "failed deleting expired branch");
        }
    }

    Ok(())
}
