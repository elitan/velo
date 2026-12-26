//! The `kvistdb` command: branch commands for people, scripts and AI agents, against a local
//! `kvistdb` or a remote Kvist server.

mod args;
mod exec;
mod local;
pub mod mcp;
mod remote;

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

pub use args::{Action, Command, ServeOptions, USAGE, parse_args, parse_ttl};
pub use exec::ExecOptions;
pub use local::Local;
pub use remote::Remote;

use crate::admin::OnConflict;
use crate::{SchemaDiffResult, SqlDiffRow, SqlMergeConflict, WireQueryResult};

/// Which server to manage.
#[derive(Clone)]
pub enum Target {
    /// The `kvistdb` running on this data directory.
    Local { data_dir: PathBuf },
    /// A Kvist server's REST API.
    Remote {
        url: String,
        api_key: Option<String>,
        project: Option<String>,
    },
}

// Written by hand to keep the key out of logs.
impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local { data_dir } => f.debug_tuple("Local").field(data_dir).finish(),
            Self::Remote { url, project, .. } => f
                .debug_struct("Remote")
                .field("url", &without_secrets(url))
                .field("project", project)
                .finish_non_exhaustive(),
        }
    }
}

impl Target {
    pub fn open(&self) -> Result<Box<dyn Backend>, String> {
        Ok(match self {
            Self::Local { data_dir } => Box::new(Local::new(data_dir.clone())),
            Self::Remote {
                url,
                api_key,
                project,
            } => Box::new(Remote::new(url, api_key.clone(), project.clone())?),
        })
    }
}

/// A URL for an error message. People mix up the address of the server with a connection string or a
/// key, so only the parts are shown that can not be a secret.
fn without_secrets(url: &str) -> String {
    let parts = url.split_once("://");
    let Some((scheme, rest)) = parts.filter(|(s, _)| s.bytes().all(|b| b.is_ascii_alphabetic()))
    else {
        return "***".into();
    };
    // A password may contain any character, also those that end a password in a proper URL.
    let (user, rest) = match rest.rsplit_once('@') {
        Some((user, _)) if user.contains(['?', '#']) => return format!("{scheme}://***"),
        Some((_, rest)) => ("***@", rest),
        None => ("", rest),
    };
    let (rest, cut) = match rest.find(['?', '#']) {
        Some(end) => (&rest[..end], "..."),
        None => (rest, ""),
    };
    // `user:password` without a host looks like a host with a strange port.
    let host = rest.split('/').next().unwrap_or_default();
    let port = host.rsplit(']').next().and_then(|h| h.split_once(':'));
    if port.is_some_and(|(_, port)| port.parse::<u16>().is_err()) {
        return format!("{scheme}://***");
    }
    format!("{scheme}://{user}{rest}{cut}")
}

/// A branch as printed by `--json` and returned by the MCP tools.
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Branch {
    pub name: String,
    /// Tells a branch apart from a later one with the same name.
    pub id: String,
    /// Only known on a remote server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    /// Cannot be deleted. `main` of a local server counts as protected.
    pub protected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

// Written by hand to keep the password out of logs.
impl std::fmt::Debug for Branch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Branch")
            .field("name", &self.name)
            .field("id", &self.id)
            .field("parent", &self.parent)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .field("protected", &self.protected)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffRow {
    pub kind: String,
    pub table_name: String,
    pub change: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

impl From<SqlDiffRow> for DiffRow {
    fn from(r: SqlDiffRow) -> Self {
        Self {
            kind: r.kind,
            table_name: r.table_name,
            change: r.change,
            old_value: r.old_value,
            new_value: r.new_value,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub kind: String,
    pub table_name: String,
    pub key_desc: String,
    pub base_value: Option<String>,
    pub target_value: Option<String>,
    pub source_value: Option<String>,
}

impl From<SqlMergeConflict> for Conflict {
    fn from(c: SqlMergeConflict) -> Self {
        Self {
            kind: c.kind,
            table_name: c.table_name,
            key_desc: c.key_desc,
            base_value: c.base_value,
            target_value: c.target_value,
            source_value: c.source_value,
        }
    }
}

/// What `name` changed compared to `base`.
#[derive(Debug, Clone, Serialize)]
pub struct Diff {
    pub name: String,
    pub base: String,
    pub rows: Vec<DiffRow>,
    /// There are more changes than `rows` lists.
    pub truncated: bool,
    /// What merging `name` into `base` would conflict on.
    pub conflicts: Vec<Conflict>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Merged {
    pub name: String,
    pub into: String,
    /// Number of changes.
    pub applied: u64,
    /// Conflicts that the chosen side won.
    pub conflicts: Vec<Conflict>,
}

/// The operations that work the same on a local and a remote server. `None` for a branch to copy,
/// compare with or merge into means the server's default: `main`, or the parent on a remote server.
pub trait Backend: Send {
    /// The branch, or `None` if it does not exist.
    fn find(&self, name: &str) -> Result<Option<Branch>, String>;
    fn list(&self) -> Result<Vec<Branch>, String>;
    fn create(
        &self,
        name: &str,
        from: Option<&str>,
        at: Option<&str>,
        ttl: Option<Duration>,
    ) -> Result<Branch, String>;
    /// Delete the branch `ttl` from now.
    fn set_ttl(&self, name: &str, ttl: Duration) -> Result<Branch, String>;
    /// Connection string with password.
    fn url(&self, name: &str) -> Result<String, String>;
    fn reset(&self, name: &str, from: Option<&str>) -> Result<Branch, String>;
    /// With `id`, only delete the branch if it is still that one.
    fn delete(&self, name: &str, id: Option<&str>) -> Result<(), String>;
    fn diff(&self, name: &str, base: Option<&str>) -> Result<Diff, String>;
    fn schema_diff(&self, name: &str, base: Option<&str>) -> Result<SchemaDiffResult, String>;
    fn merge(
        &self,
        name: &str,
        into: Option<&str>,
        strategy: OnConflict,
        confirm_protected: bool,
    ) -> Result<Merged, String>;
    /// Run SQL. With `read_only`, refuse anything but plain reads.
    fn query(&self, name: &str, sql: &str, read_only: bool) -> Result<WireQueryResult, String>;

    fn info(&self, name: &str) -> Result<Branch, String> {
        self.find(name)?
            .ok_or_else(|| format!("branch not found: {name}"))
    }
}

/// Run a branch command. Returns the exit code: that of the child for `exec`, else 0.
pub fn run_branch(
    target: &Target,
    json: bool,
    action: &Action,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let backend = target.open()?;
    let backend = backend.as_ref();
    let (value, text) = match action {
        Action::Create {
            name,
            from,
            at,
            ttl,
        } => {
            let branch = backend.create(name, from.as_deref(), at.as_deref(), *ttl)?;
            let url = branch.url.clone().unwrap_or_default();
            (json!(branch), url)
        }
        Action::List => {
            let branches = backend.list()?;
            let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
            let names = names.join("\n");
            (json!({ "branches": branches }), names)
        }
        Action::Info { name } => {
            let branch = backend.info(name)?;
            let text = describe(&branch);
            (json!(branch), text)
        }
        Action::Url { name } => {
            let url = backend.url(name)?;
            (json!({ "name": name, "url": url }), url)
        }
        Action::Diff { name, base } => {
            let diff = backend.diff(name, base.as_deref())?;
            let text = describe_diff(&diff);
            (json!(diff), text)
        }
        Action::Merge {
            name,
            into,
            strategy,
            confirm_protected,
        } => {
            let merged = backend.merge(name, into.as_deref(), *strategy, *confirm_protected)?;
            let text = format!(
                "Merged {} into {} ({} changes)",
                merged.name, merged.into, merged.applied
            );
            (json!(merged), text)
        }
        Action::Reset { name, from } => {
            let branch = backend.reset(name, from.as_deref())?;
            let from = from.as_deref().or(branch.parent.as_deref());
            let text = format!("Reset {} to {}", branch.name, from.unwrap_or("main"));
            (json!(branch), text)
        }
        Action::Delete { name } => {
            backend.delete(name, None)?;
            let text = format!("Deleted {name}");
            (json!({ "name": name, "deleted": true }), text)
        }
        Action::Exec(options) => {
            let report = exec::exec(backend, options, json)?;
            if json {
                writeln!(out, "{}", json!(report)).map_err(|e| e.to_string())?;
            }
            return Ok(report.exit_code);
        }
    };
    if json {
        writeln!(out, "{value}")
    } else {
        writeln!(out, "{text}")
    }
    .map_err(|e| e.to_string())?;
    Ok(0)
}

fn describe(b: &Branch) -> String {
    let mut lines = vec![format!("Name:     {}", b.name)];
    if let Some(parent) = &b.parent {
        lines.push(format!("Parent:   {parent}"));
    }
    lines.push(format!("Created:  {}", b.created_at));
    lines.push(format!(
        "Expires:  {}",
        b.expires_at.as_deref().unwrap_or("never")
    ));
    if let Some(url) = &b.url {
        lines.push(format!("URL:      {url}"));
    }
    lines.join("\n")
}

fn describe_diff(diff: &Diff) -> String {
    if diff.rows.is_empty() {
        return format!("No differences between {} and {}", diff.name, diff.base);
    }
    let mut lines: Vec<String> = diff
        .rows
        .iter()
        .map(|r| {
            let value = match (&r.old_value, &r.new_value) {
                (Some(old), Some(new)) => format!("{old} -> {new}"),
                (Some(v), None) | (None, Some(v)) => v.clone(),
                (None, None) => String::new(),
            };
            format!("{} {} {}: {value}", r.change, r.kind, r.table_name)
        })
        .collect();
    if diff.truncated {
        lines.push("... and more".into());
    }
    if !diff.conflicts.is_empty() {
        lines.push(format!(
            "{} conflicts if merged into {}",
            diff.conflicts.len(),
            diff.base
        ));
    }
    lines.join("\n")
}

/// `ms` since 1970 as an RFC 3339 time.
fn rfc3339(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
