-- What an audit log entry is about, to filter by project. No foreign keys: entries outlive their
-- project and branch. Entries from before this migration have neither.
ALTER TABLE audit_logs ADD COLUMN project_id UUID;
ALTER TABLE audit_logs ADD COLUMN branch_id UUID;

CREATE INDEX idx_audit_logs_project_created ON audit_logs(project_id, created_at DESC);
