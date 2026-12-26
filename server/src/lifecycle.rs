//! Changes that touch SQLite, a store and the route table, one after the other and to the end.
//!
//! A request can end at any `.await`: the client hangs up, or it times out. A branch that exists
//! in the store but not in SQLite would then block its name forever. So this work runs in a task
//! of its own, and changes to the branches of one project wait for each other.

use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use dashmap::DashMap;
use northstack::{RpcError, RpcResult};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::AppState;
use crate::db::Branch;

/// One lock per project, or per anything else with an id, for as long as somebody uses it.
#[derive(Clone, Default)]
pub struct ProjectLocks(Arc<DashMap<Uuid, Arc<Mutex<()>>>>);

/// Nothing else changes the branches of a project while this exists.
pub struct ProjectLock {
    locks: ProjectLocks,
    project_id: Uuid,
    guard: Option<OwnedMutexGuard<()>>,
}

impl ProjectLocks {
    pub async fn lock(&self, project_id: Uuid) -> ProjectLock {
        // Also cleans up if this is dropped while it waits.
        let mut held = ProjectLock {
            locks: self.clone(),
            project_id,
            guard: None,
        };
        let lock = Arc::clone(&*self.0.entry(project_id).or_default());
        held.guard = Some(lock.lock_owned().await);
        held
    }

    /// Whether somebody has the lock or waits for it.
    pub fn is_used(&self, project_id: Uuid) -> bool {
        self.0.contains_key(&project_id)
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        self.guard = None;
        let unused = |_: &Uuid, lock: &Arc<Mutex<()>>| Arc::strong_count(lock) == 1;
        self.locks.0.remove_if(&self.project_id, unused);
    }
}

/// The work of all [`spawn_work`] calls.
static WORK: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);

/// Wait for work whose callers are gone already, before the process ends.
pub async fn wait_for_work(limit: Duration) {
    WORK.close();
    if tokio::time::timeout(limit, WORK.wait()).await.is_err() {
        tracing::warn!(tasks = WORK.len(), "stopping before all changes were done");
    }
}

/// Run `work` in a task of its own, which [`wait_for_work`] waits for.
pub fn spawn_work<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> JoinHandle<T> {
    WORK.spawn(work)
}

/// Run `work` to the end, also if the caller goes away.
pub async fn finish<T: Send + 'static>(
    work: impl Future<Output = RpcResult<T>> + Send + 'static,
) -> RpcResult<T> {
    spawn_work(work).await.map_err(RpcError::internal)?
}

/// Run `work` to the end, while nothing else changes the branches of the project.
///
/// A caller that goes away while it still waits for its turn changes nothing: whoever was told
/// that a reset timed out must not lose what they write after that.
pub async fn change_project<T: Send + 'static>(
    state: &AppState,
    project_id: Uuid,
    work: impl Future<Output = RpcResult<T>> + Send + 'static,
) -> RpcResult<T> {
    let lock = state.project_locks.lock(project_id).await;
    finish(async move {
        let _lock = lock;
        work.await
    })
    .await
}

/// Like [`change_project`], for one branch. `work` gets the branch as it is when its turn comes.
pub async fn change_branch<T, F>(
    state: &AppState,
    branch_id: Uuid,
    work: impl FnOnce(AppState, Branch) -> F + Send + 'static,
) -> RpcResult<T>
where
    T: Send + 'static,
    F: Future<Output = RpcResult<T>> + Send,
{
    let project_id = load_branch(state, branch_id).await?.project_id;
    let owned = state.clone();
    change_project(state, project_id, async move {
        let branch = load_branch(&owned, branch_id).await?;
        work(owned, branch).await
    })
    .await
}

pub async fn load_branch(state: &AppState, id: Uuid) -> RpcResult<Branch> {
    sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| RpcError::not_found("branch not found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unused_locks_are_dropped() {
        let locks = ProjectLocks::default();
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let first = locks.lock(a).await;
        let other = locks.lock(b).await;
        assert_eq!(locks.0.len(), 2);
        let mut second = Box::pin(locks.lock(a));
        assert!(futures_now(&mut second).is_none());
        drop(first);
        assert_eq!(locks.0.len(), 2, "someone waits for it");
        let second = futures_now(&mut second).unwrap();
        // Hanging up while waiting leaves nothing either.
        let mut third = Box::pin(locks.lock(a));
        assert!(futures_now(&mut third).is_none());
        drop(third);
        drop((second, other));
        assert!(locks.0.is_empty());
    }

    fn futures_now<T>(f: &mut std::pin::Pin<Box<impl Future<Output = T>>>) -> Option<T> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match f.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(v) => Some(v),
            std::task::Poll::Pending => None,
        }
    }
}
