//! `kvistdb branch sync`: a database branch for the current git branch.

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;

use super::env_file::EnvFile;
use super::exec::extend_ttl;
use super::git::{Head, git_branch_slug, head, named_branch};
use super::{Backend, Branch};

const BRANCH_VARIABLE: &str = "KVIST_BRANCH";

#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// Instead of the current git branch.
    pub name: Option<String>,
    pub parent: String,
    pub ttl: Option<Duration>,
    /// Replace a branch that exists with a fresh copy of the parent.
    pub reset: bool,
    /// Only look, and change nothing.
    pub status: bool,
    pub env_file: Option<PathBuf>,
    /// The variable in `env_file` for the connection string.
    pub env_var: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Synced {
    #[serde(flatten)]
    pub branch: Branch,
    pub git_branch: Option<String>,
    pub created: bool,
    pub reset: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_file: Option<PathBuf>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Status {
    pub name: String,
    pub git_branch: Option<String>,
    pub exists: bool,
    /// It exists, and it is the one for the current git branch.
    pub matches_git_branch: bool,
    /// Without the connection string.
    pub branch: Option<Branch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_file: Option<EnvStatus>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EnvStatus {
    pub path: PathBuf,
    /// `KVIST_BRANCH` in the file.
    pub branch: Option<String>,
    /// The file has the name and the connection string of the branch.
    pub up_to_date: bool,
}

/// The name of the database branch, and the current git branch.
fn names(options: &SyncOptions) -> Result<(String, Option<String>), String> {
    let head = head();
    if let Some(name) = &options.name {
        let git_branch = match head {
            Ok(Head::Branch(branch)) => Some(branch),
            _ => None,
        };
        return Ok((git_branch_slug(name)?, git_branch));
    }
    match head? {
        Head::Branch(branch) => Ok((git_branch_slug(&branch)?, Some(branch))),
        Head::Detached => {
            Err("no git branch is checked out here (detached HEAD); pass --name".into())
        }
        Head::NoGit => Err("git is not installed here; pass --name".into()),
        Head::NoRepository => Err("this is not a git repository; pass --name".into()),
    }
}

pub(super) fn sync(backend: &dyn Backend, options: &SyncOptions) -> Result<Synced, String> {
    let (name, git_branch) = names(options)?;
    let parent = named_branch(&options.parent)?;
    // Before anything changes, so a file that cannot be used leaves no branch behind.
    if let Some(path) = &options.env_file {
        EnvFile::open(path)?;
    }

    let reuse = |branch: Branch| extend_ttl(backend, branch, options.ttl);
    let (mut branch, created, reset) = match backend.find(&name)? {
        Some(branch) if options.reset => {
            if branch.name.eq_ignore_ascii_case(&parent) {
                return Err(format!(
                    "cannot reset {} to itself; check out another git branch or pass --name",
                    branch.name
                ));
            }
            // `main`, most likely. A script that runs on every checkout must not empty it.
            if branch.protected {
                return Err(format!(
                    "{} is protected, so sync does not reset it",
                    branch.name
                ));
            }
            let branch = backend.reset(&branch.name, Some(&parent))?;
            let branch = match options.ttl {
                Some(ttl) => backend.set_ttl(&branch.name, ttl)?,
                None => branch,
            };
            (branch, false, true)
        }
        Some(branch) => (reuse(branch)?, false, false),
        None => match backend.create(&name, Some(&parent), None, options.ttl) {
            Ok(branch) => (branch, true, false),
            // Another process may have created it in the meantime.
            Err(e) => match backend.find(&name) {
                Ok(Some(branch)) => (reuse(branch)?, false, false),
                _ => return Err(e),
            },
        },
    };
    let url = backend.url(&branch.name)?;
    if let Some(path) = &options.env_file {
        let variables = [
            (options.env_var.as_str(), url.as_str()),
            (BRANCH_VARIABLE, &branch.name),
        ];
        EnvFile::update(path, &variables)?;
    }
    branch.url = Some(url);
    Ok(Synced {
        branch,
        git_branch,
        created,
        reset,
        env_file: options.env_file.clone(),
    })
}

pub(super) fn status(backend: &dyn Backend, options: &SyncOptions) -> Result<Status, String> {
    let (name, git_branch) = names(options)?;
    let mut branch = backend.find(&name)?;
    let env_file = match &options.env_file {
        Some(path) => {
            let file = EnvFile::open(path)?;
            let in_file = file.get(BRANCH_VARIABLE);
            let up_to_date = match &branch {
                Some(b) if in_file == Some(b.name.as_str()) => {
                    file.get(&options.env_var) == Some(backend.url(&b.name)?.as_str())
                }
                _ => false,
            };
            Some(EnvStatus {
                path: path.clone(),
                branch: in_file.map(Into::into),
                up_to_date,
            })
        }
        None => None,
    };
    if let Some(branch) = &mut branch {
        branch.url = None;
    }
    let of_git = git_branch.as_deref().and_then(|b| git_branch_slug(b).ok());
    let found = branch.as_ref().map(|b| b.name.to_ascii_lowercase());
    Ok(Status {
        exists: branch.is_some(),
        matches_git_branch: found.is_some() && found == of_git,
        name,
        git_branch,
        branch,
        env_file,
    })
}

/// What `sync` did, for people. The connection string goes to standard output on its own.
pub(super) fn describe_sync(synced: &Synced, parent: &str) -> String {
    let name = &synced.branch.name;
    let done = match synced {
        Synced { created: true, .. } => format!("Created branch {name} from {parent}"),
        Synced { reset: true, .. } => format!("Reset branch {name} to {parent}"),
        _ => match &synced.branch.parent {
            Some(from) if from != parent => {
                format!("Using the existing branch {name}, which was created from {from}")
            }
            _ => format!("Using the existing branch {name}"),
        },
    };
    match &synced.env_file {
        Some(path) => format!("{done}, and set it in {}", path.display()),
        None => done,
    }
}

pub(super) fn describe_status(status: &Status) -> String {
    let yes = |b: bool| if b { "yes" } else { "no" };
    let mut lines = vec![
        format!(
            "Git branch:  {}",
            status.git_branch.as_deref().unwrap_or("none")
        ),
        format!("Branch:      {}", status.name),
        format!("Exists:      {}", yes(status.exists)),
        format!("Matches git: {}", yes(status.matches_git_branch)),
    ];
    if let Some(branch) = &status.branch {
        let expires = branch.expires_at.as_deref().unwrap_or("never");
        lines.push(format!("Expires:     {expires}"));
    }
    if let Some(file) = &status.env_file {
        let state = match (&file.branch, file.up_to_date) {
            (_, true) => "up to date".into(),
            (Some(branch), false) if *branch != status.name => format!("set to {branch}"),
            (Some(_), false) => "has another connection string".into(),
            (None, false) => "not set".into(),
        };
        lines.push(format!("Env file:    {} ({state})", file.path.display()));
    }
    lines.join("\n")
}
