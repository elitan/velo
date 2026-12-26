-- Scoped API keys: optional project and branch-prefix scope, role, and expiry.
-- Existing keys keep full access ('admin', no scope, no expiry).

-- Deleting the project deletes its keys: clearing the column instead would widen them to every project.
ALTER TABLE api_keys ADD COLUMN project_id UUID REFERENCES projects(id) ON DELETE CASCADE;
ALTER TABLE api_keys ADD COLUMN branch_prefix TEXT;
ALTER TABLE api_keys
    ADD COLUMN role TEXT NOT NULL DEFAULT 'admin' CHECK (role IN ('read', 'write', 'admin')); -- @enum(ApiKeyRole)
ALTER TABLE api_keys ADD COLUMN expires_at TIMESTAMP;

CREATE INDEX idx_api_keys_project ON api_keys(project_id) WHERE project_id IS NOT NULL;
