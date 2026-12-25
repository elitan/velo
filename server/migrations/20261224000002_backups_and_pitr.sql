-- Backups vault and configurable Continuous PITR (0h to X days) + long-term retention (months/years/forever).

CREATE TABLE backup_policies ( -- Per-project backup schedule, PITR window (0h = off), and long-term retention policy.
    project_id UUID PRIMARY KEY NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    -- Continuous PITR window in hours (0 = disabled; e.g. 24 = 1d, 168 = 7d, 720 = 30d).
    pitr_retention_hours INTEGER NOT NULL DEFAULT 168,
    -- Long-term full backup retention in days (0 = keep forever; e.g. 90, 365, 1825).
    backup_retention_days INTEGER NOT NULL DEFAULT 365,
    -- Automated full backup cadence in hours (0 = manual only; e.g. 6, 12, 24, 168).
    schedule_interval_hours INTEGER NOT NULL DEFAULT 24,
    -- Local COW anchor snapshot cadence in minutes for sub-second PITR acceleration.
    snapshot_interval_minutes INTEGER NOT NULL DEFAULT 15,
    -- Optional off-site S3 / R2 / MinIO replication target.
    s3_enabled BOOLEAN NOT NULL DEFAULT false,
    s3_endpoint TEXT,
    s3_bucket TEXT,
    s3_region TEXT NOT NULL DEFAULT 'auto',
    s3_prefix TEXT NOT NULL DEFAULT 'kvist-backups',
    updated_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE TABLE backups ( -- Portable compressed full backups stored for months or years and usable as PITR base anchors.
    id UUID PRIMARY KEY NOT NULL,
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    branch_id UUID REFERENCES branches(id) ON DELETE SET NULL,
    branch_slug TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('manual', 'scheduled', 'pitr_anchor', 'pre_restore')), -- @enum(BackupKind)
    status TEXT NOT NULL CHECK (status IN ('running', 'ready', 'failed')), -- @enum(BackupStatus)
    storage_backend TEXT NOT NULL CHECK (storage_backend IN ('local', 's3')), -- @enum(BackupStorage)
    archive_path TEXT NOT NULL, -- Local archive path or S3 object key. @private
    logical_bytes INTEGER NOT NULL DEFAULT 0,
    compressed_bytes INTEGER NOT NULL DEFAULT 0,
    wal_lsn TEXT,
    duration_ms REAL NOT NULL DEFAULT 0.0,
    pinned BOOLEAN NOT NULL DEFAULT false,
    error_message TEXT,
    expires_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX idx_backups_project_created ON backups(project_id, created_at DESC);
CREATE INDEX idx_backups_expires ON backups(expires_at) WHERE expires_at IS NOT NULL AND pinned = false;
