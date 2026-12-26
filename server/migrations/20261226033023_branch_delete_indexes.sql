-- Index every column that `DELETE FROM branches` / `DELETE FROM projects` must search to
-- apply ON DELETE actions, and the dashboard's newest-first event list. Without these,
-- each delete scanned the whole table while holding SQLite's single write lock.

-- Partial: rows of deleted branches have a NULL branch_id and are never looked up by it,
-- so the index stays as small as the set of live branches' events.
CREATE INDEX idx_branch_events_branch_created ON branch_events(branch_id, created_at DESC) WHERE branch_id IS NOT NULL;
CREATE INDEX idx_branch_events_created ON branch_events(created_at DESC);
CREATE INDEX idx_backups_branch ON backups(branch_id) WHERE branch_id IS NOT NULL;
CREATE INDEX idx_snapshots_project_created ON snapshots(project_id, created_at DESC);

-- Refresh planner statistics: with old ones from when the table was small, SQLite keeps
-- scanning and sorting via idx_branch_events_project_created instead of the new index.
ANALYZE branch_events;
