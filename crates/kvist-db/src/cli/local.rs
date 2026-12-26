//! Branch commands against the `kvistdb` running on a data directory.

use std::path::PathBuf;
use std::time::Duration;

use kvist_core::naming::normalize_slug;
use serde::de::DeserializeOwned;

use super::{Backend, Branch, Diff, Merged, rfc3339};
use crate::admin::{
    BranchCommand, BranchDetails, BranchEntry, DiffReply, OnConflict, send_command,
};
use crate::{
    SchemaDiffResult, SqlMergeReport, WireQueryResult, check_syntax, execute_sql_url,
    is_mutating_sql,
};

const MAIN: &str = "main";
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Local {
    data_dir: PathBuf,
}

impl From<BranchEntry> for Branch {
    fn from(b: BranchEntry) -> Self {
        Self {
            protected: b.name == MAIN,
            name: b.name,
            id: b.id.to_string(),
            parent: None,
            created_at: rfc3339(b.created_at_ms),
            expires_at: b.expires_at_ms.map(rfc3339),
            url: None,
        }
    }
}

impl From<BranchDetails> for Branch {
    fn from(b: BranchDetails) -> Self {
        Self {
            url: Some(b.url),
            ..b.entry.into()
        }
    }
}

impl Local {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    fn send<T: DeserializeOwned>(&self, cmd: &BranchCommand) -> Result<T, String> {
        let reply = send_command(&self.data_dir, cmd)?;
        serde_json::from_value(reply)
            .map_err(|e| format!("unexpected answer from kvistdb, is it another version? {e}"))
    }

    fn details(&self, name: &str) -> Result<Branch, String> {
        self.send::<BranchDetails>(&BranchCommand::Info { name: name.into() })
            .map(Into::into)
    }
}

impl Backend for Local {
    fn find(&self, name: &str) -> Result<Option<Branch>, String> {
        // The same rule as the server: an exact match, else the normal form of the name.
        let branches = self.list()?;
        let normal = normalize_slug(name).unwrap_or_default();
        let found = branches
            .iter()
            .find(|b| b.name == name)
            .or_else(|| branches.iter().find(|b| b.name == normal));
        match found {
            Some(branch) => self.details(&branch.name).map(Some),
            None => Ok(None),
        }
    }

    fn list(&self) -> Result<Vec<Branch>, String> {
        let entries: Vec<BranchEntry> = self.send(&BranchCommand::List)?;
        Ok(entries.into_iter().map(Into::into).collect())
    }

    fn create(
        &self,
        name: &str,
        from: Option<&str>,
        at: Option<&str>,
        ttl: Option<Duration>,
    ) -> Result<Branch, String> {
        let _url: String = self.send(&BranchCommand::Create {
            name: name.into(),
            from: from.unwrap_or(MAIN).into(),
            at: at.map(Into::into),
            at_commit: None,
            ttl_secs: ttl.map(|t| t.as_secs()),
        })?;
        self.details(name)
    }

    fn set_ttl(&self, name: &str, ttl: Duration) -> Result<Branch, String> {
        self.send::<()>(&BranchCommand::SetTtl {
            name: name.into(),
            ttl_secs: Some(ttl.as_secs()),
        })?;
        self.details(name)
    }

    fn url(&self, name: &str) -> Result<String, String> {
        self.send(&BranchCommand::Url { name: name.into() })
    }

    fn reset(&self, name: &str, from: Option<&str>) -> Result<Branch, String> {
        let _message: String = self.send(&BranchCommand::Reset {
            name: name.into(),
            from: from.unwrap_or(MAIN).into(),
        })?;
        self.details(name)
    }

    fn delete(&self, name: &str, id: Option<&str>) -> Result<(), String> {
        let id = id
            .map(|id| id.parse().map_err(|_| format!("invalid branch id: {id}")))
            .transpose()?;
        let _message: String = self.send(&BranchCommand::Delete {
            name: name.into(),
            id,
        })?;
        Ok(())
    }

    fn diff(&self, name: &str, base: Option<&str>) -> Result<Diff, String> {
        let reply: DiffReply = self.send(&BranchCommand::Diff {
            name: name.into(),
            base: base.unwrap_or(MAIN).into(),
        })?;
        Ok(Diff {
            name: reply.name,
            base: reply.base,
            rows: reply.rows.into_iter().map(Into::into).collect(),
            truncated: reply.truncated,
            conflicts: reply.conflicts.into_iter().map(Into::into).collect(),
        })
    }

    fn schema_diff(&self, name: &str, base: Option<&str>) -> Result<SchemaDiffResult, String> {
        self.send(&BranchCommand::SchemaDiff {
            name: name.into(),
            base: base.unwrap_or(MAIN).into(),
        })
    }

    fn merge(
        &self,
        name: &str,
        into: Option<&str>,
        strategy: OnConflict,
        _confirm_protected: bool,
    ) -> Result<Merged, String> {
        let into = into.unwrap_or(MAIN);
        let report: SqlMergeReport = self.send(&BranchCommand::Merge {
            source: name.into(),
            target: into.into(),
            on_conflict: strategy,
        })?;
        Ok(Merged {
            name: name.into(),
            into: into.into(),
            applied: report.applied as u64,
            conflicts: report.conflicts.into_iter().map(Into::into).collect(),
        })
    }

    fn query(&self, name: &str, sql: &str, read_only: bool) -> Result<WireQueryResult, String> {
        if read_only && is_mutating_sql(sql) {
            check_syntax(sql).map_err(|e| e.to_string())?;
            return Err("this SQL is not a plain read".into());
        }
        let url = self.url(name)?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(execute_sql_url(&url, sql, read_only, QUERY_TIMEOUT))
            .map_err(|e| e.to_string())
    }
}
