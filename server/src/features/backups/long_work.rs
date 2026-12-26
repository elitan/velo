//! Work on a backup that can take longer than a request: checking it, and restoring it.
//!
//! It runs in a task of its own. A caller waits for the result for a while, and is then told that
//! the work goes on. The same call again joins the work, or gets its result if it is done. The
//! result stays until a caller got it, for [`KEEP`] at most.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use northstack::{RpcError, RpcResult};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::lifecycle::spawn_work;

/// How long the result of work waits for a caller.
const KEEP: Duration = Duration::from_secs(3600);

/// The work that runs, and the results that nobody got yet. `I` says what a job is about.
pub(super) struct LongWork<K, I, T>(Arc<Mutex<Jobs<K, I, T>>>);

type Jobs<K, I, T> = HashMap<K, Entry<I, T>>;

struct Entry<I, T> {
    job: Arc<Job<I, T>>,
    /// How many requests wait for the result.
    callers: usize,
    /// Somebody was told that the work goes on.
    promised: bool,
}

pub(super) struct Job<I, T> {
    pub id: Uuid,
    pub about: I,
    pub started_at: DateTime<Utc>,
    result: watch::Sender<Option<Finished<T>>>,
}

#[derive(Clone)]
pub(super) struct Finished<T> {
    pub at: DateTime<Utc>,
    pub result: RpcResult<T>,
    kept_since: Instant,
}

impl<I, T: Clone> Job<I, T> {
    pub fn finished(&self) -> Option<Finished<T>> {
        self.result.borrow().clone()
    }
}

impl<K, I, T> Default for LongWork<K, I, T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<K, I, T> Clone for LongWork<K, I, T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<K, I, T> LongWork<K, I, T>
where
    K: Clone + Eq + Hash + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    fn jobs(&self) -> MutexGuard<'_, Jobs<K, I, T>> {
        let mut jobs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.retain(|_, entry| {
            let finished = entry.job.result.borrow();
            finished
                .as_ref()
                .is_none_or(|f| f.kept_since.elapsed() < KEEP)
        });
        jobs
    }

    /// All jobs, with their results.
    pub fn list(&self) -> Vec<Arc<Job<I, T>>> {
        self.jobs().values().map(|e| Arc::clone(&e.job)).collect()
    }

    /// Wait for the job with this key, if there is one.
    pub fn join(&self, key: &K) -> Option<Caller<K, I, T>> {
        self.join_in(&mut self.jobs(), key)
    }

    fn join_in(&self, jobs: &mut Jobs<K, I, T>, key: &K) -> Option<Caller<K, I, T>> {
        let entry = jobs.get_mut(key)?;
        entry.callers += 1;
        Some(Caller {
            all: self.clone(),
            key: key.clone(),
            job: Arc::clone(&entry.job),
        })
    }

    /// Start `work`, or join the job with the same key. Fails while a job runs whose key is one that
    /// `excludes` it. `on_end` runs when the result is there.
    pub fn start<F>(
        &self,
        key: &K,
        excludes: impl Fn(&K) -> bool,
        about: I,
        work: impl FnOnce(Arc<Job<I, T>>) -> F,
        on_end: impl FnOnce() + Send + 'static,
    ) -> Result<Caller<K, I, T>, Arc<Job<I, T>>>
    where
        F: Future<Output = RpcResult<T>> + Send + 'static,
    {
        let mut jobs = self.jobs();
        if let Some(caller) = self.join_in(&mut jobs, key) {
            return Ok(caller);
        }
        let mut others = jobs.iter().filter(|(other, _)| excludes(other));
        if let Some((_, other)) = others.find(|(_, e)| e.job.result.borrow().is_none()) {
            return Err(Arc::clone(&other.job));
        }
        let job = Arc::new(Job {
            id: Uuid::now_v7(),
            about,
            started_at: Utc::now(),
            result: watch::Sender::new(None),
        });
        let entry = Entry {
            job: Arc::clone(&job),
            callers: 1,
            promised: false,
        };
        jobs.insert(key.clone(), entry);
        let work = work(Arc::clone(&job));
        let running = Arc::clone(&job);
        spawn_work(async move {
            // A task of its own, so that a panic is a result too.
            let result = tokio::spawn(work).await.unwrap_or_else(|_| {
                let reason = "the work on this backup stopped because of a bug";
                Err(RpcError::internal(reason))
            });
            running.result.send_replace(Some(Finished {
                at: Utc::now(),
                result,
                kept_since: Instant::now(),
            }));
            on_end();
        });
        Ok(Caller {
            all: self.clone(),
            key: key.clone(),
            job,
        })
    }

    /// Forget a job that nobody waits for and nobody was told about. Returns whether it was one.
    pub fn give_up(&self, job: &Job<I, T>) -> bool {
        let mut jobs = self.jobs();
        let before = jobs.len();
        jobs.retain(|_, e| e.job.id != job.id || e.callers > 0 || e.promised);
        jobs.len() < before
    }

    /// Forget the result of a job.
    pub fn forget(&self, id: Uuid) {
        self.jobs()
            .retain(|_, e| e.job.id != id || e.job.result.borrow().is_none());
    }
}

/// A request that waits for a job.
pub(super) struct Caller<K, I, T>
where
    K: Clone + Eq + Hash + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    all: LongWork<K, I, T>,
    key: K,
    pub job: Arc<Job<I, T>>,
}

impl<K, I, T> Caller<K, I, T>
where
    K: Clone + Eq + Hash + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    /// The result, or `None` if there is none at `deadline`. The job knows then that somebody
    /// counts on it.
    pub async fn wait(self, deadline: Instant) -> Option<RpcResult<T>> {
        let mut result = self.job.result.subscribe();
        let _ = timeout_at(deadline, result.wait_for(Option::is_some)).await;
        let mut jobs = self.all.jobs();
        let finished = self.job.finished();
        let entry = jobs.get_mut(&self.key).filter(|e| e.job.id == self.job.id);
        match (&finished, entry) {
            (Some(_), Some(_)) => {
                jobs.remove(&self.key);
            }
            (None, Some(entry)) => entry.promised = true,
            _ => {}
        }
        drop(jobs);
        finished.map(|f| f.result)
    }
}

impl<K, I, T> Drop for Caller<K, I, T>
where
    K: Clone + Eq + Hash + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        let mut jobs = self.all.jobs();
        if let Some(entry) = jobs.get_mut(&self.key).filter(|e| e.job.id == self.job.id) {
            entry.callers -= 1;
        }
    }
}

/// Backups that are checked or restored, and those that are deleted. Never both at once.
#[derive(Clone, Default)]
pub(super) struct BackupUses(Arc<Mutex<HashMap<Uuid, Use>>>);

enum Use {
    Read(usize),
    Deleted,
}

/// A backup can't be deleted while this exists, or not be read if it is for a deletion.
pub(super) struct BackupUse {
    uses: BackupUses,
    id: Uuid,
}

impl BackupUses {
    fn get(&self) -> MutexGuard<'_, HashMap<Uuid, Use>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn held(&self, id: Uuid) -> BackupUse {
        BackupUse {
            uses: self.clone(),
            id,
        }
    }

    /// To check or restore a backup.
    pub fn read(&self, id: Uuid) -> RpcResult<BackupUse> {
        match self.get().entry(id).or_insert(Use::Read(0)) {
            Use::Deleted => return Err(RpcError::conflict("the backup is being deleted")),
            Use::Read(readers) => *readers += 1,
        }
        Ok(self.held(id))
    }

    /// To delete a backup.
    pub fn delete(&self, id: Uuid) -> RpcResult<BackupUse> {
        let mut uses = self.get();
        if uses.contains_key(&id) {
            return Err(RpcError::conflict(
                "the backup is being checked or restored, so it can't be deleted now. Try again \
                 when that is done",
            ));
        }
        uses.insert(id, Use::Deleted);
        Ok(self.held(id))
    }
}

impl Drop for BackupUse {
    fn drop(&mut self) {
        let mut uses = self.uses.get();
        match uses.get_mut(&self.id) {
            Some(Use::Read(readers)) if *readers > 1 => *readers -= 1,
            _ => {
                uses.remove(&self.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;
    use tokio::sync::oneshot;

    type Work = LongWork<&'static str, (), u32>;

    fn start(
        all: &Work,
        key: &'static str,
    ) -> (Caller<&'static str, (), u32>, oneshot::Sender<u32>) {
        let (tx, rx) = oneshot::channel();
        let work = |_| async move { rx.await.map_err(RpcError::internal) };
        let started = all.start(&key, |_| false, (), work, || ());
        (started.ok().unwrap(), tx)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(20)
    }

    #[tokio::test(start_paused = true)]
    async fn a_result_is_kept_until_somebody_got_it() {
        let all = Work::default();
        let (first, end) = start(&all, "a");
        assert!(first.wait(soon()).await.is_none());
        let second = all.join(&"a").unwrap();
        end.send(7).unwrap();
        assert_eq!(second.wait(soon()).await.unwrap().unwrap(), 7);
        assert!(all.join(&"a").is_none(), "it was delivered");

        // An error is a result too, and so is a panic.
        let (caller, end) = start(&all, "a");
        assert!(caller.wait(soon()).await.is_none());
        drop(end);
        tokio::time::sleep(KEEP / 2).await;
        assert!(all.join(&"a").unwrap().wait(soon()).await.unwrap().is_err());
        let panics = |_| std::future::poll_fn(|_| -> Poll<RpcResult<u32>> { panic!("on purpose") });
        let caller = all.start(&"a", |_| false, (), panics, || ()).ok().unwrap();
        assert!(caller.wait(soon()).await.unwrap().is_err());

        // But not forever.
        let (caller, end) = start(&all, "a");
        assert!(caller.wait(soon()).await.is_none());
        end.send(1).unwrap();
        tokio::time::sleep(KEEP + Duration::from_secs(1)).await;
        assert!(all.list().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn only_work_that_nobody_counts_on_is_given_up() {
        let all = Work::default();
        let (caller, _end) = start(&all, "a");
        let job = Arc::clone(&caller.job);
        assert!(!all.give_up(&job), "somebody waits");
        drop(caller);
        let again = all.join(&"a").unwrap();
        assert!(!all.give_up(&job), "somebody waits again");
        assert!(again.wait(soon()).await.is_none());
        assert!(!all.give_up(&job), "it was promised");

        let (caller, _end) = start(&all, "b");
        let job = Arc::clone(&caller.job);
        drop(caller);
        assert!(all.give_up(&job));
        assert!(all.join(&"b").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn running_work_excludes_other_work_but_a_result_does_not() {
        let all = Work::default();
        let (caller, end) = start(&all, "a");
        let other = |_| async { Ok(2) };
        assert!(all.start(&"b", |k| *k == "a", (), other, || ()).is_err());
        all.forget(caller.job.id);
        assert!(all.join(&"a").is_some(), "it still runs");
        assert!(caller.wait(soon()).await.is_none());
        end.send(1).unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        // Whoever looks at the list when told that it changed must see the end.
        let (tx, rx) = oneshot::channel();
        let seen = all.clone();
        let on_end = move || {
            let all_ended = seen.list().iter().all(|job| job.finished().is_some());
            tx.send(all_ended).unwrap();
        };
        let started = all.start(&"b", |k| *k == "a", (), other, on_end);
        assert!(started.is_ok());
        assert!(rx.await.unwrap());
        let id = all.join(&"a").unwrap().job.id;
        all.forget(id);
        assert!(all.join(&"a").is_none());
    }

    #[test]
    fn a_backup_is_read_or_deleted() {
        let uses = BackupUses::default();
        let id = Uuid::now_v7();
        let (one, two) = (uses.read(id).unwrap(), uses.read(id).unwrap());
        drop(one);
        assert!(uses.delete(id).is_err());
        drop(two);
        let deleting = uses.delete(id).unwrap();
        assert!(uses.read(id).is_err());
        assert!(uses.delete(id).is_err());
        drop(deleting);
        assert!(uses.get().is_empty());
        uses.read(id).unwrap();
    }
}
