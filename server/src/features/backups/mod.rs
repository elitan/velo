//! Backups vault, configurable Continuous PITR (0h to X days), long-term retention (months/years/forever),
//! and safe recovery (new branch OR atomic in-place restore with automatic pre-restore safety snapshot).

mod jobs;
mod leftovers;
mod long_work;
mod procedures;
mod restore;
mod run;
pub mod s3;
pub mod types;

pub use jobs::RunBackupMaintenance;
pub use leftovers::{delete_s3_objects_now, queue_s3_deletes};
pub use procedures::{check_pitr_window, ensure_backup_policy};
pub use run::{BackupRuns, reconcile_interrupted_backups};

use northstack::{Cron, Jobs, Rpc};

use crate::AppState;

pub fn rpc() -> Rpc<AppState> {
    Rpc::new()
        .query("backups.getPolicy", procedures::get_policy)
        .query("backups.status", procedures::status)
        .query("backups.list", procedures::list)
        .query("backups.getRestore", procedures::get_restore)
        .mutation("backups.updatePolicy", procedures::update_policy)
        .mutation("backups.create", procedures::create)
        .mutation("backups.pin", procedures::pin)
        .mutation("backups.delete", procedures::delete)
        .mutation("backups.verify", procedures::verify)
        .mutation("backups.testS3", procedures::test_s3)
        .mutation("backups.recoverFromBackup", restore::recover_from_backup)
        .mutation("backups.recoverPitr", procedures::recover_pitr)
}

pub fn jobs() -> Jobs<AppState> {
    Jobs::new()
        .register(jobs::run_backup_maintenance)
        .register(leftovers::delete_s3_object)
}

pub fn cron() -> Cron {
    // Run every 15 minutes: scheduled backups, fast PITR anchor snapshots, and retention pruning.
    Cron::new().add("backups.maintenance", "0 */15 * * * *", |_| {
        jobs::RunBackupMaintenance
    })
}
