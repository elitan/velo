-- Kvist v3 core schema: multi-project Copy-on-Write PostgreSQL branching control plane.

CREATE TABLE projects ( -- A PostgreSQL database project containing a tree of COW branches.
    id UUID PRIMARY KEY NOT NULL,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    pg_version TEXT NOT NULL,
    default_database TEXT NOT NULL DEFAULT 'postgres',
    warm_pool_enabled BOOLEAN NOT NULL DEFAULT true,
    auto_scale_to_zero BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
    updated_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE TABLE branches ( -- A Copy-on-Write PostgreSQL branch served through Kvist's single-port proxy.
    id UUID PRIMARY KEY NOT NULL,
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    parent_branch_id UUID REFERENCES branches(id) ON DELETE RESTRICT,
    slug TEXT NOT NULL,
    name TEXT NOT NULL,
    is_root BOOLEAN NOT NULL DEFAULT false,
    slot_id TEXT NOT NULL, -- Physical storage slot UUID under data/kvist/slots/. @private
    status TEXT NOT NULL CHECK (status IN ('creating', 'running', 'frozen', 'stopped', 'error')), -- @enum(BranchStatus)
    clone_strategy TEXT NOT NULL CHECK (clone_strategy IN ('warm_standby', 'clean_snapshot', 'checkpoint_cow', 'crash_cow')), -- @enum(BranchCloneStrategy)
    backend_port INTEGER,
    last_create_ms REAL,
    last_wake_ms REAL,
    logical_bytes INTEGER NOT NULL DEFAULT 0,
    auto_scale_to_zero BOOLEAN NOT NULL DEFAULT true,
    expires_at TIMESTAMP,
    last_active_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
    updated_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
    UNIQUE (project_id, slug)
);

CREATE INDEX idx_branches_project ON branches(project_id);
CREATE INDEX idx_branches_parent ON branches(parent_branch_id);
CREATE INDEX idx_branches_expires ON branches(expires_at) WHERE expires_at IS NOT NULL;

CREATE TABLE snapshots ( -- Immutable Copy-on-Write snapshot of a branch for instant rollback or time-travel branching.
    id UUID PRIMARY KEY NOT NULL,
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    branch_id UUID NOT NULL REFERENCES branches(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    slot_id TEXT NOT NULL, -- Physical snapshot slot UUID under data/kvist/snapshots/. @private
    capture_ms REAL NOT NULL DEFAULT 0.0,
    logical_bytes INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX idx_snapshots_branch ON snapshots(branch_id);

CREATE TABLE branch_events ( -- Latency and lifecycle timeline for every branch operation.
    id UUID PRIMARY KEY NOT NULL,
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    branch_id UUID REFERENCES branches(id) ON DELETE SET NULL,
    branch_slug TEXT NOT NULL,
    event_type TEXT NOT NULL CHECK (event_type IN ('created', 'warm_promoted', 'frozen', 'thawed', 'stopped', 'cold_woken', 'snapshotted', 'rolled_back', 'reset', 'deleted')), -- @enum(BranchEventType)
    strategy TEXT,
    duration_ms REAL,
    detail TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX idx_branch_events_project_created ON branch_events(project_id, created_at DESC);

CREATE TABLE api_keys ( -- Bearer API tokens for Kvist's public /api/v1 REST API.
    id UUID PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    key_prefix TEXT NOT NULL,
    key_hash TEXT NOT NULL UNIQUE, -- SHA-256 hex digest of token. @private
    last_used_at TIMESTAMP,
    revoked_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);
