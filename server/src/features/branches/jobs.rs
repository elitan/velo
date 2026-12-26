use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::db::Branch;
use crate::features::branches::delete_branch_if;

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
    // A branch can go once its last child is gone, so go on for as long as that helps.
    while delete_expired(&state, now).await? > 0 {}
    Ok(())
}

/// Returns how many branches were deleted.
async fn delete_expired(state: &AppState, now: DateTime<Utc>) -> anyhow::Result<usize> {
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

    let mut deleted = 0;
    for row in expired {
        // The branch may have been given more time since the query above.
        let expired = move |b: &Branch| b.expires_at.is_some_and(|at| at <= now);
        match delete_branch_if(state, row.id, None, expired).await {
            Ok(true) => {
                deleted += 1;
                tracing::info!(branch_id = %row.id, slug = %row.slug, "deleted TTL-expired branch");
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(branch_id = %row.id, error = %err, "failed deleting expired branch");
            }
        }
    }
    Ok(deleted)
}
