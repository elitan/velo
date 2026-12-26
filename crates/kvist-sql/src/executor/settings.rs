//! What a connection starts with, and going back to it.

use std::time::Duration;

use super::*;

impl Session {
    /// Set what `RESET` goes back to, as clients can when they connect.
    pub fn set_at_startup(&mut self, name: &str, value: &str) -> SqlResult<()> {
        self.exec_set(name, value, false)?;
        (self.startup_settings).insert(name.to_ascii_lowercase(), value.to_string());
        Ok(())
    }

    /// The value of a setting unless someone sets it.
    pub(super) fn initial_setting(&self, name: &str) -> Option<String> {
        (self.startup_settings.get(name).cloned())
            .or_else(|| default_setting(name).map(str::to_string))
    }

    /// How long an open transaction may wait for its client.
    pub fn idle_in_transaction_timeout(&self) -> Option<Duration> {
        let name = "idle_in_transaction_session_timeout";
        let ms = parse_duration_ms(name, self.setting(name)?.trim().trim_matches('\'')).ok()?;
        (ms > 0).then(|| Duration::from_millis(ms))
    }

    /// `RESET ALL`
    pub(super) fn reset_settings(&mut self) -> SqlResult<()> {
        let mut names: Vec<String> = self.settings.keys().cloned().collect();
        names.sort();
        for name in names {
            // `latest` has more than one name, and a transaction may be unable to change it.
            let is_latest = name == "kvist.as_of_commit"
                && self.as_of_commit.is_none()
                && !self.is_as_of_pinned();
            let is_local =
                (self.tx.as_ref()).is_some_and(|tx| tx.local_settings.iter().any(|s| s.0 == name));
            let is_initial = self.settings.get(&name) == self.initial_setting(&name).as_ref();
            if !is_latest && (is_local || !is_initial) {
                self.exec_set(&name, "default", false)?;
            }
        }
        Ok(())
    }

    /// `DISCARD ALL`, except for what only the connection knows about.
    pub(super) fn discard_all(&mut self) -> SqlResult<QueryResult> {
        if self.tx.is_some() {
            return Err(SqlError::Pg {
                code: "25001",
                message: "DISCARD ALL cannot run inside a transaction block".into(),
            });
        }
        self.reset_settings()?;
        self.store.advisory_unlock_all(self.lock_owner);
        self.add_channel_action(ChannelAction::Unlisten(None))?;
        Ok(QueryResult::empty("DISCARD ALL"))
    }
}
