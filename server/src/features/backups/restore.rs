//! Restores a backup, as a new branch or in place, in a job that can take longer than a request:
//!
//! 1. The archive is checked, or downloaded from S3 if it is missing or damaged.
//! 2. Its content is written to a hidden branch of the store.
//! 3. While nothing else changes the branches of the project, that becomes the new branch, or the
//!    content of the branch to restore. This is the first step that anybody can see.
//!
//! If the process ends before that, the next start removes the hidden branch.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use kvist_core::{BranchLifecycleState, ComputeHandle, PhaseTimings};
use kvist_db::{KvistDbBranchCreated, KvistDbManager};
use northstack::{Ctx, RpcError, RpcResult, ensure};
use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

use super::long_work::{Job, LongWork};
use super::procedures::{
    capture_pre_restore_snapshot, ensure_unprotected, finalize_in_place_restore,
    finalize_new_recovered_branch, load_backup, local_archive, resolve_target_branch,
};
use super::types::{
    BackupRestore, RecoverFromBackupInput, RecoverFromBackupOutput, RecoveryMode, RecoveryOutput,
    RestoreStatus,
};
use crate::AppState;
use crate::alerts::{AlertSeverity, send_alert};
use crate::db::{Backup, BackupStatus, Branch, Project};
use crate::errors::map_kvist_err;
use crate::features::branches::{branch_slug, list_branches_inner};
use crate::lifecycle::load_branch;
use crate::ops::ensure_branch_running;
use crate::security::audit;
use crate::security::require_auth;

/// What a restore writes to. Only one restore at a time may write to the same.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Target {
    Branch(Uuid),
    /// A project, and the name of a branch in it that does not exist yet.
    NewBranch(Uuid, String),
    /// A new branch whose name the caller left to us.
    Unnamed,
}

/// The same backup to the same target is the same restore.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    target: Target,
    backup_id: Uuid,
}

pub(super) type Restores = LongWork<Key, Restore, RecoveryOutput>;
type RestoreJob = Job<Restore, RecoveryOutput>;

/// What one restore does.
pub(super) struct Restore {
    backup: Backup,
    actor: String,
    /// The slug of the branch to restore, or of the new one.
    slug: String,
    to: Destination,
}

enum Destination {
    InPlace(Uuid),
    /// The name of the new branch.
    New(String),
}

impl Restore {
    fn mode(&self) -> RecoveryMode {
        match self.to {
            Destination::InPlace(_) => RecoveryMode::RestoreInPlace,
            Destination::New(_) => RecoveryMode::NewBranch,
        }
    }
}

/// The restores of a project that run, or whose end nobody was told.
pub(super) fn state_of_restores(state: &AppState, project_id: Uuid) -> Vec<BackupRestore> {
    let mut jobs = state.backups.restores.list();
    jobs.retain(|job| job.about.backup.project_id == project_id);
    jobs.sort_by_key(|job| std::cmp::Reverse(job.id));
    jobs.iter().map(|job| describe(job)).collect()
}

fn describe(job: &RestoreJob) -> BackupRestore {
    let finished = job.finished();
    let (status, branch_id, error) = match finished.as_ref().map(|f| &f.result) {
        None => (RestoreStatus::Running, None, None),
        Some(Ok(out)) => (RestoreStatus::Done, Some(out.branch.branch.id), None),
        Some(Err(err)) => (RestoreStatus::Failed, None, Some(err.message.clone())),
    };
    let target = match job.about.to {
        Destination::InPlace(id) => Some(id),
        Destination::New(_) => None,
    };
    BackupRestore {
        id: job.id,
        backup_id: job.about.backup.id,
        status,
        mode: job.about.mode(),
        branch_slug: job.about.slug.clone(),
        branch_id: branch_id.or(target),
        started_at: job.started_at,
        finished_at: finished.map(|f| f.at),
        error,
    }
}

/// Restore a backup as a new branch, or in place. See [`RecoverFromBackupOutput`] for the answer if
/// it takes long.
pub async fn recover_from_backup(
    ctx: Ctx<AppState>,
    input: RecoverFromBackupInput,
) -> RpcResult<RecoverFromBackupOutput> {
    let actor = require_auth(&ctx).await?;
    let state = &ctx.state;
    let deadline = Instant::now() + state.config.backup_wait;
    let backup = load_backup(state, input.backup_id).await?;
    ensure!(
        backup.status == BackupStatus::Ready,
        "backup is not ready for recovery"
    );
    let (target, restore) = plan(state, &input, backup, actor).await?;
    let key = Key {
        target,
        backup_id: input.backup_id,
    };
    let restores = &state.backups.restores;
    for id in input.seen.unwrap_or_default() {
        let of_this_backup = |job: &Arc<RestoreJob>| job.about.backup.id == key.backup_id;
        if (restores.list().iter()).any(|job| job.id == id && of_this_backup(job)) {
            restores.forget(id);
        }
    }

    if let Some(caller) = restores.join(&key) {
        let job = Arc::clone(&caller.job);
        let late = job.finished().is_some();
        let answer = caller.wait(deadline).await;
        // Either it is promised now, or its result is gone from the list.
        state.realtime.invalidate("backups");
        match answer {
            None => return Ok(goes_on(&job)),
            Some(Err(err)) if late => {
                let reason = format!(
                    "the last restore of this backup failed: {}. Try again to start a new one",
                    err.message.trim_end_matches('.')
                );
                return Err(RpcError::new(err.code, reason));
            }
            Some(Err(err)) => return Err(err),
            Some(Ok(mut out)) => {
                if refresh(state, &mut out).await? {
                    return Ok(RecoverFromBackupOutput::Done(Box::new(out)));
                }
                // Somebody deleted the restored branch already, so this is a new wish.
            }
        }
    }

    check_target(state, &restore).await?;
    let using = state.backups.uses.read(key.backup_id)?;
    let same_target = |other: &Key| other.target == key.target && key.target != Target::Unnamed;
    let owned = state.clone();
    let work = |job: Arc<RestoreJob>| async move {
        let res = run(&owned, &job).await;
        drop(using);
        if let Err(err) = &res {
            tracing::warn!(backup = %job.about.backup.name, error = %err, "a restore failed");
        }
        res
    };
    let realtime = state.realtime.clone();
    let on_end = move || {
        realtime.invalidate_many(["branches", "snapshots", "backups", "projects", "system"]);
    };
    let started = restores.start(&key, same_target, restore, work, on_end);
    let caller = started.map_err(|other| {
        RpcError::conflict(format!(
            "'{}' is already being restored from the backup '{}'. Try again when that is done",
            other.about.slug, other.about.backup.name
        ))
    })?;
    let job = Arc::clone(&caller.job);
    let answer = caller.wait(deadline).await;
    state.realtime.invalidate("backups");
    match answer {
        None => Ok(goes_on(&job)),
        Some(res) => res.map(|out| RecoverFromBackupOutput::Done(Box::new(out))),
    }
}

fn goes_on(job: &RestoreJob) -> RecoverFromBackupOutput {
    RecoverFromBackupOutput::Running {
        restore: describe(job),
    }
}

/// Load the branch as it is now. Returns false if it is gone.
async fn refresh(state: &AppState, out: &mut RecoveryOutput) -> RpcResult<bool> {
    let branch = &out.branch.branch;
    let mut views = list_branches_inner(state, Some(branch.project_id)).await?;
    let Some(at) = views.iter().position(|v| v.branch.id == branch.id) else {
        return Ok(false);
    };
    out.branch = views.swap_remove(at);
    Ok(true)
}

async fn plan(
    state: &AppState,
    input: &RecoverFromBackupInput,
    backup: Backup,
    actor: String,
) -> RpcResult<(Target, Restore)> {
    let project_id = backup.project_id;
    let (target, slug, to) = match input.mode {
        RecoveryMode::RestoreInPlace => {
            let target =
                resolve_target_branch(&state.db, project_id, input.target_branch_id).await?;
            let to = Destination::InPlace(target.id);
            (Target::Branch(target.id), target.slug, to)
        }
        RecoveryMode::NewBranch => {
            let wanted = input.new_branch_name.as_deref().map(str::trim);
            let wanted = wanted.filter(|s| !s.is_empty()).map(ToString::to_string);
            let is_named = wanted.is_some();
            let name =
                wanted.unwrap_or_else(|| format!("recover-{}", Utc::now().format("%m%d-%H%M%S")));
            let slug = branch_slug(&name)?;
            let target = match is_named {
                true => Target::NewBranch(project_id, slug.clone()),
                false => Target::Unnamed,
            };
            (target, slug, Destination::New(name))
        }
    };
    let restore = Restore {
        backup,
        actor,
        slug,
        to,
    };
    Ok((target, restore))
}

/// Whether the restore is allowed. This can change while it runs, so it is checked again at the end.
async fn check_target(state: &AppState, restore: &Restore) -> RpcResult<()> {
    match &restore.to {
        Destination::InPlace(id) => ensure_unprotected(&load_branch(state, *id).await?),
        Destination::New(_) => {
            let taken = sqlx::query_scalar!(
                r#"SELECT id FROM branches WHERE project_id = $1 AND slug = $2"#,
                restore.backup.project_id,
                restore.slug
            )
            .fetch_optional(&state.db)
            .await?;
            if taken.is_some() {
                let slug = &restore.slug;
                return Err(RpcError::conflict(format!(
                    "branch '{slug}' already exists"
                )));
            }
            Ok(())
        }
    }
}

async fn run(state: &AppState, job: &RestoreJob) -> RpcResult<RecoveryOutput> {
    let restore = &job.about;
    let archive = local_archive(state, &restore.backup).await?;
    // The check can take minutes, and the project can be gone by now.
    let backup = load_backup(state, restore.backup.id).await?;
    let project_id = backup.project_id.to_string();
    let new_slug = match restore.to {
        Destination::InPlace(_) => None,
        Destination::New(_) => Some(restore.slug.clone()),
    };
    let prepared = in_store(state, {
        let project_id = project_id.clone();
        move |db| {
            db.prepare_restore(
                &project_id,
                &backup.id.to_string(),
                &archive,
                &backup.branch_slug,
                new_slug.as_deref(),
            )
        }
    })
    .await?;
    let prepared = Arc::new(prepared);

    let lock = state.project_locks.lock(restore.backup.project_id).await;
    if state.kvistdb.is_closing() {
        return Err(RpcError::conflict("the server is shutting down"));
    }
    let project = sqlx::query_as!(
        Project,
        r#"SELECT * FROM projects WHERE id = $1"#,
        restore.backup.project_id
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| RpcError::not_found("project not found"))?;
    check_target(state, restore).await?;

    let anchor_kind = format!("kvistdb_backup:{}", restore.backup.name);
    let out = match &restore.to {
        Destination::New(name) => {
            let branch_id = Uuid::now_v7();
            let slug = restore.slug.as_str();
            let created = in_store(state, {
                let (prepared, slug) = (Arc::clone(&prepared), slug.to_string());
                move |db| {
                    let id = branch_id.to_string();
                    db.publish_restore_as_branch(&prepared, &project_id, &id, &slug)
                }
            })
            .await?;
            finalize_new_recovered_branch(
                state,
                &project,
                branch_id,
                slug,
                name,
                created,
                anchor_kind,
            )
            .await?
        }
        Destination::InPlace(id) => {
            // Whoever gave up waiting goes on writing, and must not lose that.
            if state.backups.restores.give_up(job) {
                return Err(RpcError::conflict("nobody waits for this restore any more"));
            }
            let target = load_branch(state, *id).await?;
            let snapshot = capture_pre_restore_snapshot(state, &target).await?;
            let restore_ms = in_store(state, {
                let (prepared, slug) = (Arc::clone(&prepared), target.slug.clone());
                let store_id = target.store_branch_id.and_then(|v| u64::try_from(v).ok());
                move |db| db.publish_restore_in_place(&prepared, &slug, store_id)
            })
            .await?;
            ensure_branch_running(state, target.id)
                .await
                .map_err(map_kvist_err)?;
            let created = restored(state, &target, restore_ms);
            finalize_in_place_restore(state, &project, &target, created, snapshot, anchor_kind)
                .await?
        }
    };
    // Only now, see `interrupted_restore`.
    let _ = in_store(state, move |_| {
        drop(prepared);
        Ok(())
    })
    .await;
    drop(lock);

    let slug = &out.branch.branch.slug;
    if let RecoveryMode::RestoreInPlace = restore.mode() {
        let (config, name) = (state.config.clone(), restore.backup.name.clone());
        let message = format!("Restored branch '{slug}' in-place from backup '{name}'");
        let details = json!({ "project": project.slug, "branch": slug, "backup": name, "actor": restore.actor });
        // Nobody has to wait for the webhook.
        tokio::spawn(async move {
            let event = "backup.restore_in_place";
            send_alert(&config, AlertSeverity::Info, event, &message, details).await;
        });
    }
    audit(
        state,
        &out.branch.branch,
        &restore.actor,
        "backups.recover_from_backup",
        slug,
        Some(&format!(
            "mode={:?}, backup={}",
            restore.mode(),
            restore.backup.name
        )),
    )
    .await;
    Ok(out)
}

/// Run something that blocks.
async fn in_store<T: Send + 'static>(
    state: &AppState,
    work: impl FnOnce(&KvistDbManager) -> kvist_core::Result<T> + Send + 'static,
) -> RpcResult<T> {
    let kvistdb = Arc::clone(&state.kvistdb);
    tokio::task::spawn_blocking(move || work(&kvistdb))
        .await
        .map_err(|e| RpcError::internal(format!("backup restore task failed: {e}")))?
        .map_err(map_kvist_err)
}

fn restored(state: &AppState, target: &Branch, restore_ms: f64) -> KvistDbBranchCreated {
    let id = target.id.to_string();
    let handle = state.kvistdb.get_handle(&id).unwrap_or(ComputeHandle {
        branch_id: id,
        pid: std::process::id(),
        state: BranchLifecycleState::Running,
        pgdata_dir: PathBuf::new(),
        socket_dir: PathBuf::new(),
        started_at: Utc::now(),
    });
    KvistDbBranchCreated {
        slot_id: target.slot_id.clone(),
        handle,
        timings: PhaseTimings {
            storage_driver: state.kvistdb.driver_name().into(),
            strategy: "kvistdb_backup_restore".into(),
            quiesce_ms: 0.0,
            clone_ms: restore_ms,
            prepare_ms: 0.0,
            spawn_ms: 0.0,
            ready_ms: 0.0,
            total_ms: restore_ms,
        },
        password: None,
        store_branch_id: target.store_branch_id.unwrap_or(0) as u64,
    }
}
