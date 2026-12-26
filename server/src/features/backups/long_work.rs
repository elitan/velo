//! Work on a backup that can take longer than a request: checking it, and restoring it.
//!
//! It runs in a task of its own. A caller waits for the result for a while, and is then told that
//! the work goes on. The result stays for [`KEEP`] then, for all who ask.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use northstack::{RpcError, RpcResult};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::lifecycle::spawn_work;

/// How long the result of work is kept.
const KEEP: Duration = Duration::from_secs(3600);

/// How many results are kept. The oldest one goes first.
const MAX_RESULTS: usize = 200;

/// The work that runs, and the latest results. `K` says which work excludes each other, and `I`
/// what a job is about.
pub(super) struct LongWork<K, I, T>(Arc<Mutex<Jobs<K, I, T>>>);

/// In the order in which they started.
type Jobs<K, I, T> = Vec<Entry<K, I, T>>;

struct Entry<K, I, T> {
    key: K,
    job: Arc<Job<I, T>>,
    /// How many requests wait for the result.
    callers: usize,
    /// Somebody was told that the work goes on.
    promised: bool,
    /// Somebody got the result.
    delivered: bool,
}

impl<K, I, T> Entry<K, I, T> {
    fn is_running(&self) -> bool {
        self.job.result.borrow().is_none()
    }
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
    K: Clone + PartialEq + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    fn jobs(&self) -> MutexGuard<'_, Jobs<K, I, T>> {
        let mut jobs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let ended = |e: &Entry<K, I, T>| e.job.result.borrow().as_ref().map(|f| f.kept_since);
        let mut ends: Vec<Instant> = jobs.iter().filter_map(ended).collect();
        ends.sort_unstable_by(|a, b| b.cmp(a));
        let too_old = ends.get(MAX_RESULTS).copied();
        jobs.retain(|e| {
            ended(e).is_none_or(|at| at.elapsed() < KEEP && too_old.is_none_or(|old| at > old))
        });
        jobs
    }

    /// The jobs that somebody was told about. Newest first.
    pub fn promised(&self) -> Vec<Arc<Job<I, T>>> {
        let jobs = self.jobs();
        let promised = jobs.iter().rev().filter(|e| e.promised);
        promised.map(|e| Arc::clone(&e.job)).collect()
    }

    pub fn get(&self, id: Uuid) -> Option<Arc<Job<I, T>>> {
        let jobs = self.jobs();
        let found = jobs.iter().find(|e| e.job.id == id);
        found.map(|e| Arc::clone(&e.job))
    }

    /// Wait for the running job with this key, if there is one.
    pub fn join(&self, key: &K) -> Option<Caller<K, I, T>> {
        self.join_where(&mut self.jobs(), |e| e.key == *key && e.is_running())
    }

    /// Like [`Self::join`], but also gets a result that nobody got yet.
    pub fn join_or_result(&self, key: &K) -> Option<Caller<K, I, T>> {
        let is_open = |e: &Entry<K, I, T>| e.is_running() || !e.delivered;
        self.join_where(&mut self.jobs(), |e| e.key == *key && is_open(e))
    }

    fn join_where(
        &self,
        jobs: &mut Jobs<K, I, T>,
        wanted: impl Fn(&Entry<K, I, T>) -> bool,
    ) -> Option<Caller<K, I, T>> {
        let entry = jobs.iter_mut().rev().find(|e| wanted(e))?;
        entry.callers += 1;
        Some(Caller {
            all: self.clone(),
            job: Arc::clone(&entry.job),
        })
    }

    /// Start `work`, or join the running job with the same key. Fails while a job runs whose key is one that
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
        if let Some(caller) = self.join_where(&mut jobs, |e| e.key == *key && e.is_running()) {
            return Ok(caller);
        }
        if let Some(other) = (jobs.iter()).find(|e| excludes(&e.key) && e.is_running()) {
            return Err(Arc::clone(&other.job));
        }
        let job = Arc::new(Job {
            id: Uuid::now_v7(),
            about,
            started_at: Utc::now(),
            result: watch::Sender::new(None),
        });
        jobs.push(Entry {
            key: key.clone(),
            job: Arc::clone(&job),
            callers: 1,
            promised: false,
            delivered: false,
        });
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
            job,
        })
    }

    /// Forget a job that nobody waits for and nobody was told about. Returns whether it was one.
    pub fn give_up(&self, job: &Job<I, T>) -> bool {
        let mut jobs = self.jobs();
        let before = jobs.len();
        jobs.retain(|e| e.job.id != job.id || e.callers > 0 || e.promised);
        jobs.len() < before
    }
}

/// A request that waits for a job.
pub(super) struct Caller<K, I, T>
where
    K: Clone + PartialEq + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    all: LongWork<K, I, T>,
    pub job: Arc<Job<I, T>>,
}

impl<K, I, T> Caller<K, I, T>
where
    K: Clone + PartialEq + Send + 'static,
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
        if let Some(at) = jobs.iter().position(|e| e.job.id == self.job.id) {
            match finished {
                None => jobs[at].promised = true,
                Some(_) if jobs[at].promised => jobs[at].delivered = true,
                // Nobody else knows about it.
                Some(_) => {
                    jobs.remove(at);
                }
            }
        }
        drop(jobs);
        finished.map(|f| f.result)
    }
}

impl<K, I, T> Drop for Caller<K, I, T>
where
    K: Clone + PartialEq + Send + 'static,
    I: Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        let mut jobs = self.all.jobs();
        if let Some(entry) = jobs.iter_mut().find(|e| e.job.id == self.job.id) {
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

    pub fn contains(&self, id: Uuid) -> bool {
        self.get().contains_key(&id)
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
    async fn a_result_is_kept_for_all_who_ask() {
        let all = Work::default();
        let (first, end) = start(&all, "a");
        let id = first.job.id;
        assert!(first.wait(soon()).await.is_none());
        let second = all.join(&"a").unwrap();
        end.send(7).unwrap();
        assert_eq!(second.wait(soon()).await.unwrap().unwrap(), 7);
        for _ in 0..2 {
            let result = all.get(id).unwrap().finished().unwrap().result;
            assert_eq!(result.unwrap(), 7);
        }
        assert!(all.join(&"a").is_none(), "it does not run");
        assert!(all.join_or_result(&"a").is_none(), "somebody got it");

        // An error is a result too, and so is a panic.
        let (caller, end) = start(&all, "a");
        assert!(caller.wait(soon()).await.is_none());
        drop(end);
        tokio::time::sleep(KEEP / 2).await;
        let caller = all.join_or_result(&"a").unwrap();
        assert!(caller.wait(soon()).await.unwrap().is_err());
        let panics = |_| std::future::poll_fn(|_| -> Poll<RpcResult<u32>> { panic!("on purpose") });
        let caller = all.start(&"a", |_| false, (), panics, || ()).ok().unwrap();
        assert!(caller.wait(soon()).await.unwrap().is_err());

        // But not forever, and only if somebody was told about it.
        assert_eq!(all.jobs().len(), 2);
        tokio::time::sleep(KEEP + Duration::from_secs(1)).await;
        assert!(all.jobs().is_empty());
    }

    #[tokio::test]
    async fn there_is_a_limit_on_results_but_not_on_running_work() {
        let all = Work::default();
        let (old, end_old) = start(&all, "runs");
        let mut ids = Vec::new();
        for _ in 0..MAX_RESULTS + 5 {
            let (caller, end) = start(&all, "a");
            let job = Arc::clone(&caller.job);
            ids.push(job.id);
            assert!(caller.wait(Instant::now()).await.is_none());
            end.send(1).unwrap();
            let mut result = job.result.subscribe();
            result.wait_for(Option::is_some).await.unwrap();
        }
        assert_eq!(all.jobs().len(), MAX_RESULTS + 1);
        assert!(all.get(ids[4]).is_none() && all.get(ids[5]).is_some());
        // The work that started first ends last.
        let id = old.job.id;
        assert!(old.wait(Instant::now()).await.is_none());
        end_old.send(1).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(all.get(id).unwrap().finished().is_some());
        assert!(all.get(ids[5]).is_none() && all.get(ids[6]).is_some());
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
        assert_eq!(all.promised().len(), 1);

        let (caller, _end) = start(&all, "b");
        let job = Arc::clone(&caller.job);
        assert_eq!(all.promised().len(), 1, "nobody was told about this one");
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
        assert!(caller.wait(soon()).await.is_none());
        end.send(1).unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        // Whoever looks at the list when told that it changed must see the end.
        let (tx, rx) = oneshot::channel();
        let seen = all.clone();
        let on_end = move || {
            let all_ended = seen.jobs().iter().all(|e| e.job.finished().is_some());
            tx.send(all_ended).unwrap();
        };
        let started = all.start(&"b", |k| *k == "a", (), other, on_end);
        assert!(started.is_ok());
        assert!(rx.await.unwrap());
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
