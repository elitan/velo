//! Downloads of backups from S3 that can take longer than a request.

use std::future::Future;

use dashmap::DashMap;
use northstack::{RpcError, RpcResult};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::AppState;
use crate::lifecycle::ProjectLocks;

#[derive(Default)]
pub(super) struct Downloads {
    /// One download per backup at a time.
    turns: ProjectLocks,
    /// Why a download failed that nobody was waiting for any more.
    failed: DashMap<Uuid, String>,
}

/// Run `work`, which downloads a backup, in a task of its own and wait for `backup_wait` at most.
///
/// Returns an error if it needs longer. It goes on, and if it fails, the next call for this backup
/// returns the reason. `problem` finds one in a result that is not an error.
pub(super) async fn download<T: Send + 'static>(
    state: &AppState,
    backup_id: Uuid,
    work: impl Future<Output = RpcResult<T>> + Send + 'static,
    problem: fn(&T) -> Option<&'static str>,
) -> RpcResult<RpcResult<T>> {
    let deadline = Instant::now() + state.config.backup_wait;
    let unfinished = |_| {
        RpcError::conflict(
            "the backup is still being downloaded from S3, and that goes on in the background. \
             Try again in a few minutes",
        )
    };
    let downloads = &state.backups.downloads;
    let turn = timeout_at(deadline, downloads.turns.lock(backup_id))
        .await
        .map_err(unfinished)?;
    if let Some((_, reason)) = downloads.failed.remove(&backup_id) {
        return Err(RpcError::conflict(format!(
            "the last download of this backup from S3 failed: {reason}. Try again to start a new one"
        )));
    }

    let (tx, rx) = oneshot::channel();
    let state = state.clone();
    tokio::spawn(async move {
        let _turn = turn;
        let Err(unheard) = tx.send(work.await) else {
            return;
        };
        let reason = match &unheard {
            Ok(done) => problem(done).map(ToString::to_string),
            Err(err) => Some(err.message.clone()),
        };
        if let Some(reason) = reason {
            tracing::warn!(%backup_id, reason, "a backup could not be downloaded from S3");
            state.backups.downloads.failed.insert(backup_id, reason);
        }
    });
    let done = timeout_at(deadline, rx).await.map_err(unfinished)?;
    done.map_err(RpcError::internal)
}
