use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use kvist_core::BranchLifecycleState;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// In-memory route entry for a branch served by Kvist's single-port Postgres proxy.
#[derive(Debug, Clone)]
pub struct BranchRoute {
    pub branch_id: String,
    pub project_slug: String,
    pub branch_slug: String,
    /// Canonical route keys that map to this branch (e.g. `project/branch`, `project.branch`,
    /// and if it belongs to the default project, also bare `branch`).
    pub route_keys: Vec<String>,
    pub state: BranchLifecycleState,
    pub is_root: bool,
    pub auto_scale_to_zero: bool,
    pub last_active_at: DateTime<Utc>,
    pub last_wake_ms: Option<f64>,
}

struct BranchRuntimeSlot {
    route: std::sync::RwLock<BranchRoute>,
    active_connections: AtomicU32,
    total_connections: AtomicU64,
    wake_count: AtomicU64,
    wake_lock: Arc<Mutex<()>>,
}

impl BranchRuntimeSlot {
    fn route_snapshot(&self) -> BranchRoute {
        self.route.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyStats {
    pub branch_id: String,
    pub active_connections: u32,
    pub total_connections: u64,
    pub wake_count: u64,
    pub last_wake_ms: Option<f64>,
    pub last_active_at: DateTime<Utc>,
    pub state: BranchLifecycleState,
}

/// Lock-free in-memory branch routing table shared directly between the control plane
/// and the Tokio Postgres proxy listener (zero HTTP polling!).
#[derive(Default)]
pub struct BranchRouteTable {
    /// `branch_id -> slot`
    slots: DashMap<String, Arc<BranchRuntimeSlot>>,
    /// `route_key -> branch_id` (multiple aliases point to the same branch slot)
    keys: DashMap<String, String>,
    /// Optional default branch ID when client connects without a routing token
    default_branch_id: parking_lot_or_std::DefaultSlot,
}

mod parking_lot_or_std {
    use std::sync::RwLock;

    #[derive(Default)]
    pub struct DefaultSlot(RwLock<Option<String>>);

    impl DefaultSlot {
        pub fn get(&self) -> Option<String> {
            self.0.read().ok().and_then(|g| g.clone())
        }

        pub fn set(&self, val: Option<String>) {
            if let Ok(mut g) = self.0.write() {
                *g = val;
            }
        }
    }
}

impl BranchRouteTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_default_branch(&self, branch_id: Option<String>) {
        self.default_branch_id.set(branch_id);
    }

    pub fn default_branch(&self) -> Option<String> {
        self.default_branch_id.get()
    }

    /// Insert or atomically update a branch route in-place (preserving atomic connection counters).
    pub fn upsert(&self, route: BranchRoute) {
        let branch_id = route.branch_id.clone();
        let route_keys = route.route_keys.clone();
        let mut old_keys = Vec::new();

        if let Some(existing) = self.slots.get(&branch_id) {
            if let Ok(mut w) = existing.route.write() {
                old_keys = std::mem::replace(&mut *w, route).route_keys;
            }
        } else {
            let slot = Arc::new(BranchRuntimeSlot {
                route: std::sync::RwLock::new(route),
                active_connections: AtomicU32::new(0),
                total_connections: AtomicU64::new(0),
                wake_count: AtomicU64::new(0),
                wake_lock: Arc::new(Mutex::new(())),
            });
            self.slots.insert(branch_id.clone(), slot);
        }

        self.move_keys(&branch_id, old_keys, route_keys);
    }

    /// Change which names lead to a branch, and nothing else about its route.
    pub fn set_route_keys(&self, branch_id: &str, route_keys: Vec<String>) {
        let mut old_keys = Vec::new();
        {
            let Some(slot) = self.slots.get(branch_id) else {
                return;
            };
            if let Ok(mut w) = slot.route.write() {
                old_keys = std::mem::replace(&mut w.route_keys, route_keys.clone());
            }
        }
        self.move_keys(branch_id, old_keys, route_keys);
    }

    fn move_keys(&self, branch_id: &str, old: Vec<String>, new: Vec<String>) {
        for k in old.iter().filter(|k| !new.contains(k)) {
            self.keys
                .remove_if(&k.to_ascii_lowercase(), |_, v| v == branch_id);
        }
        for k in new {
            self.keys
                .insert(k.to_ascii_lowercase(), branch_id.to_string());
        }
    }

    /// Mark a branch as running. `wake_ms` is how long it took to start, if it was not already.
    pub fn mark_running(&self, branch_id: &str, wake_ms: Option<f64>) {
        if let Some(existing) = self.slots.get(branch_id) {
            if let Ok(mut w) = existing.route.write() {
                w.state = BranchLifecycleState::Running;
                w.last_active_at = Utc::now();
                if let Some(ms) = wake_ms {
                    w.last_wake_ms = Some(ms);
                }
            }
            if wake_ms.is_some() {
                existing.wake_count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn update_state(&self, branch_id: &str, state: BranchLifecycleState) {
        if let Some(existing) = self.slots.get(branch_id)
            && let Ok(mut w) = existing.route.write()
        {
            w.state = state;
        }
    }

    pub fn remove(&self, branch_id: &str) {
        if let Some((_, slot)) = self.slots.remove(branch_id) {
            let route = slot.route_snapshot();
            for k in &route.route_keys {
                let key = k.to_ascii_lowercase();
                self.keys.remove_if(&key, |_, v| v == branch_id);
            }
        }
        if self.default_branch_id.get().as_deref() == Some(branch_id) {
            self.default_branch_id.set(None);
        }
    }

    /// Resolve a route token (`acme/pr-42`, `acme.pr-42`, `pr-42`) or default branch.
    pub fn resolve(&self, token: Option<&str>) -> Option<BranchRoute> {
        let branch_id = match token {
            Some(raw) => {
                let norm = raw.trim().to_ascii_lowercase();
                if let Some(id) = self.keys.get(&norm) {
                    id.value().clone()
                } else {
                    // Also normalize `.` <-> `/` transparently
                    let alt = if norm.contains('.') {
                        norm.replacen('.', "/", 1)
                    } else {
                        norm.replacen('/', ".", 1)
                    };
                    self.keys.get(&alt).map(|v| v.value().clone())?
                }
            }
            None => self.default_branch_id.get()?,
        };
        self.slots.get(&branch_id).map(|s| s.route_snapshot())
    }

    pub fn get_by_id(&self, branch_id: &str) -> Option<BranchRoute> {
        self.slots.get(branch_id).map(|s| s.route_snapshot())
    }

    pub fn active_connections(&self, branch_id: &str) -> u32 {
        self.slots
            .get(branch_id)
            .map(|s| s.active_connections.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    pub fn wake_lock(&self, branch_id: &str) -> Option<Arc<Mutex<()>>> {
        self.slots.get(branch_id).map(|s| Arc::clone(&s.wake_lock))
    }

    /// Count a new connection, unless the branch has `limit` of them already.
    pub fn try_conn_start(&self, branch_id: &str, limit: usize) -> bool {
        if let Some(slot) = self.slots.get(branch_id) {
            // Checked and counted in one step: connections arrive at the same time.
            let counted =
                slot.active_connections
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                        ((n as usize) < limit).then_some(n + 1)
                    });
            if counted.is_err() {
                return false;
            }
            slot.total_connections.fetch_add(1, Ordering::Relaxed);
        }
        self.touch(branch_id);
        true
    }

    pub fn mark_conn_end(&self, branch_id: &str) {
        if let Some(slot) = self.slots.get(branch_id) {
            let _ = slot
                .active_connections
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    Some(v.saturating_sub(1))
                });
        }
        self.touch(branch_id);
    }

    pub fn touch(&self, branch_id: &str) {
        if let Some(existing) = self.slots.get(branch_id)
            && let Ok(mut w) = existing.route.write()
        {
            w.last_active_at = Utc::now();
        }
    }

    pub fn all_stats(&self) -> Vec<ProxyStats> {
        self.slots
            .iter()
            .map(|entry| {
                let s = entry.value();
                let route = s.route_snapshot();
                ProxyStats {
                    branch_id: route.branch_id,
                    active_connections: s.active_connections.load(Ordering::Relaxed),
                    total_connections: s.total_connections.load(Ordering::Relaxed),
                    wake_count: s.wake_count.load(Ordering::Relaxed),
                    last_wake_ms: route.last_wake_ms,
                    last_active_at: route.last_active_at,
                    state: route.state,
                }
            })
            .collect()
    }

    pub fn idle_candidates(&self) -> Vec<(BranchRoute, u32)> {
        self.slots
            .iter()
            .map(|entry| {
                let s = entry.value();
                (
                    s.route_snapshot(),
                    s.active_connections.load(Ordering::SeqCst),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, keys: &[&str]) -> BranchRoute {
        BranchRoute {
            branch_id: id.into(),
            project_slug: "p".into(),
            branch_slug: "b".into(),
            route_keys: keys.iter().map(|k| k.to_string()).collect(),
            state: BranchLifecycleState::Running,
            is_root: false,
            auto_scale_to_zero: false,
            last_active_at: Utc::now(),
            last_wake_ms: None,
        }
    }

    #[test]
    fn names_that_a_branch_loses_do_not_lead_to_it() {
        let table = BranchRouteTable::new();
        let owner = |name: &str| table.resolve(Some(name)).map(|r| r.branch_id);
        table.upsert(route("1", &["p/b", "b"]));
        table.upsert(route("1", &["p/b"]));
        assert_eq!((owner("p/b"), owner("b")), (Some("1".into()), None));
        table.set_route_keys("1", vec!["p/b".into(), "b".into()]);
        assert_eq!(owner("B"), Some("1".into()));

        // A name that another branch took over stays with that one.
        table.upsert(route("2", &["b"]));
        table.set_route_keys("1", vec!["p/b".into()]);
        assert_eq!(owner("b"), Some("2".into()));
        table.remove("1");
        table.set_route_keys("1", vec!["p/b".into()]);
        assert_eq!((owner("p/b"), owner("b")), (None, Some("2".into())));
        table.remove("2");
        assert!(table.keys.is_empty() && table.slots.is_empty());
    }

    #[test]
    fn a_burst_of_connections_stays_below_the_limit() {
        let table = BranchRouteTable::new();
        table.upsert(route("1", &["b"]));
        for _ in 0..50 {
            let barrier = std::sync::Barrier::new(4);
            let started: usize = std::thread::scope(|s| {
                let burst: Vec<_> = (0..4)
                    .map(|_| {
                        s.spawn(|| {
                            barrier.wait();
                            (0..5).filter(|_| table.try_conn_start("1", 7)).count()
                        })
                    })
                    .collect();
                burst.into_iter().map(|t| t.join().unwrap()).sum()
            });
            assert_eq!(started, 7);
            assert_eq!(table.active_connections("1"), 7);
            (0..7).for_each(|_| table.mark_conn_end("1"));
        }
        assert_eq!(table.active_connections("1"), 0);
    }
}
