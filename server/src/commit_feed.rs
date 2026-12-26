//! Turns engine commits into one bounded stream of realtime events.
//!
//! The engine calls its commit hook for every commit, which can be thousands of
//! times a second. The first commit after a quiet moment is published at once.
//! Commits that land within [`WINDOW`] of a publish wait for the next one, which
//! names each branch once, with the commit it is at now. Nothing is dropped: every
//! branch that advanced is in a later batch.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Notify;

/// The shortest time between two published batches.
pub const WINDOW: Duration = Duration::from_millis(300);

/// Name of the realtime event. Its payload is a list of [`BranchCommit`].
pub const EVENT: &str = "kvist.commits";

/// A branch that moved, and the commit it is at now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchCommit {
    pub project_id: String,
    pub branch: String,
    pub commit_id: u64,
}

#[derive(Default)]
pub struct CommitFeed {
    /// `project_id` -> `branch` -> the commit it is at, not published yet.
    pending: Mutex<HashMap<String, HashMap<String, u64>>>,
    wake: Notify,
}

impl CommitFeed {
    /// Note a commit. Runs on the engine's commit path, so it only updates a map.
    pub fn record(&self, project_id: &str, branch: &str, commit_id: u64) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if !pending.contains_key(project_id) {
                pending.insert(project_id.to_string(), HashMap::new());
            }
            if let Some(branches) = pending.get_mut(project_id) {
                match branches.get_mut(branch) {
                    // The store reports commits in order, and a reset goes back to an older id.
                    Some(head) => *head = commit_id,
                    None => {
                        branches.insert(branch.to_string(), commit_id);
                    }
                }
            }
        }
        // Keeps one permit when `run` isn't waiting, so a commit during the pause
        // is picked up right after it.
        self.wake.notify_one();
    }

    /// Publish batches forever. Run exactly one of these per feed.
    pub async fn run(&self, publish: impl Fn(Vec<BranchCommit>)) {
        loop {
            self.wake.notified().await;
            let batch = self.take();
            // Empty when the commit that left the permit was in the previous batch.
            if batch.is_empty() {
                continue;
            }
            publish(batch);
            tokio::time::sleep(WINDOW).await;
        }
    }

    fn take(&self) -> Vec<BranchCommit> {
        let pending =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        pending
            .into_iter()
            .flat_map(|(project_id, branches)| {
                branches
                    .into_iter()
                    .map(move |(branch, commit_id)| BranchCommit {
                        project_id: project_id.clone(),
                        branch,
                        commit_id,
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::time::{Instant, sleep};

    type Published = Arc<Mutex<Vec<(Duration, Vec<BranchCommit>)>>>;

    /// Runs a feed on a paused clock and records when each batch went out.
    fn start() -> (Arc<CommitFeed>, Published) {
        let feed = Arc::new(CommitFeed::default());
        let published = Published::default();
        let started = Instant::now();
        tokio::spawn({
            let (feed, published) = (Arc::clone(&feed), Arc::clone(&published));
            async move {
                feed.run(|batch| published.lock().unwrap().push((started.elapsed(), batch)))
                    .await;
            }
        });
        (feed, published)
    }

    fn commit(branch: &str, commit_id: u64) -> BranchCommit {
        BranchCommit {
            project_id: "p".into(),
            branch: branch.into(),
            commit_id,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_commit_is_published_at_once_and_only_once() {
        let (feed, published) = start();
        feed.record("p", "main", 1);
        sleep(WINDOW * 10).await;
        assert_eq!(
            *published.lock().unwrap(),
            [(Duration::ZERO, vec![commit("main", 1)])]
        );

        // Quiet again, so the next one doesn't wait either.
        feed.record("p", "main", 2);
        sleep(Duration::from_millis(1)).await;
        assert_eq!(
            published.lock().unwrap().last(),
            Some(&(WINDOW * 10, vec![commit("main", 2)]))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_is_bounded_and_ends_with_the_last_commit() {
        let (feed, published) = start();
        // 3 s of 1,000 commits per second.
        for id in 1..=3_000 {
            feed.record("p", "main", id);
            sleep(Duration::from_millis(1)).await;
        }
        sleep(WINDOW * 2).await;

        let published = published.lock().unwrap();
        assert!(published.len() <= 12, "{} batches", published.len());
        assert_eq!(published[0].1, [commit("main", 1)]);
        assert_eq!(published.last().unwrap().1, [commit("main", 3_000)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_names_every_branch_once_with_its_last_commit() {
        let (feed, published) = start();
        feed.record("p", "main", 1);
        sleep(Duration::from_millis(1)).await;
        feed.record("p", "main", 3);
        feed.record("p", "main", 4);
        feed.record("p", "dev", 2);
        feed.record("q", "main", 9);
        sleep(WINDOW * 2).await;

        let mut last = published.lock().unwrap().last().unwrap().1.clone();
        last.sort_by_key(|c| c.commit_id);
        let other_project = BranchCommit {
            project_id: "q".into(),
            ..commit("main", 9)
        };
        assert_eq!(last, [commit("dev", 2), commit("main", 4), other_project]);
        assert_eq!(published.lock().unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reset_publishes_the_older_commit_the_branch_is_at() {
        let (feed, published) = start();
        feed.record("p", "main", 1);
        sleep(Duration::from_millis(1)).await;
        feed.record("p", "main", 9);
        feed.record("p", "main", 5); // reset to an earlier commit
        sleep(WINDOW * 2).await;
        assert_eq!(
            published.lock().unwrap().last().unwrap().1,
            [commit("main", 5)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commits_from_many_threads_are_never_lost() {
        let (feed, published) = start();
        let writers: Vec<_> = (0..8u64)
            .map(|writer| {
                let feed = Arc::clone(&feed);
                std::thread::spawn(move || {
                    for id in 1..=5_000 {
                        feed.record("p", &format!("b{writer}"), id);
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        sleep(WINDOW * 3).await;

        let mut newest = HashMap::new();
        for (_, batch) in published.lock().unwrap().iter() {
            for c in batch {
                newest.insert(c.branch.clone(), c.commit_id);
            }
        }
        assert_eq!(newest.len(), 8);
        assert!(newest.values().all(|id| *id == 5_000), "{newest:?}");
    }
}
