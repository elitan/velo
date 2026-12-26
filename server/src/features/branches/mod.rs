//! Copy-on-Write PostgreSQL branch lifecycle, tree views, TTL cleanup cron, and latency events.

mod jobs;
mod procedures;
pub mod types;

pub use procedures::{
    BranchPatch, Merge, branch_slug, create_branch_inner, data_diff_inner, delete_branch_if,
    delete_branch_inner, expiry_from_ttl_hours, get_branch_inner, list_branches_inner,
    merge_branch_inner, reset_branch_inner, rotate_branch_password_inner, update_branch_inner,
};

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("branches.list", procedures::list)
        .query("branches.overview", procedures::overview)
        .query("branches.get", procedures::get)
        .query("branches.events", procedures::events)
        .query("branches.commitDag", procedures::commit_dag)
        .query("branches.dataDiff", procedures::data_diff)
        .query("branches.diffCommits", procedures::diff_commits)
        .mutation("branches.create", procedures::create)
        .mutation("branches.delete", procedures::delete)
        .mutation("branches.freeze", procedures::freeze)
        .mutation("branches.wake", procedures::wake)
        .mutation("branches.stop", procedures::stop)
        .mutation("branches.reset", procedures::reset)
        .mutation("branches.merge", procedures::merge)
        .mutation("branches.updateExpiry", procedures::update_expiry)
        .mutation("branches.setProtected", procedures::set_protected)
        .mutation("branches.setDurable", procedures::set_durable)
        .mutation("branches.rotatePassword", procedures::rotate_password)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new().register(jobs::cleanup_expired_branches)
}

pub fn cron() -> Cron {
    // Check for TTL-expired branches once per minute (UTC).
    Cron::new().add("branches.cleanup_expired", "0 * * * * *", |_| {
        jobs::CleanupExpiredBranches
    })
}
