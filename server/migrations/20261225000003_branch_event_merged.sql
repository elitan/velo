-- Add 'merged' event type to branch_events for native KvistDB 3-way branch merges.

CREATE TABLE branch_events_new ( -- Latency and lifecycle timeline for every branch operation.
    id UUID PRIMARY KEY NOT NULL,
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    branch_id UUID REFERENCES branches(id) ON DELETE SET NULL,
    branch_slug TEXT NOT NULL,
    event_type TEXT NOT NULL CHECK (event_type IN ('created', 'warm_promoted', 'frozen', 'thawed', 'stopped', 'cold_woken', 'snapshotted', 'rolled_back', 'reset', 'merged', 'deleted')), -- @enum(BranchEventType)
    strategy TEXT,
    duration_ms REAL,
    detail TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

INSERT INTO branch_events_new SELECT * FROM branch_events;
DROP TABLE branch_events;
ALTER TABLE branch_events_new RENAME TO branch_events;

CREATE INDEX idx_branch_events_project_created ON branch_events(project_id, created_at DESC);
