-- What an audit log entry is about, to filter by project. No foreign keys: entries outlive their
-- project and branch. Entries from before this migration have neither.
ALTER TABLE audit_logs ADD COLUMN project_id UUID;
ALTER TABLE audit_logs ADD COLUMN branch_id UUID;

-- Older versions stored the SQL with its values. `redact_old_audit_logs` takes them out on the next
-- start, and then gives these entries their name back.
UPDATE audit_logs SET action = 'explorer.sql_protected_raw'
WHERE action = 'explorer.sql_protected' AND detail IS NOT NULL;
