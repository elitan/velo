-- Production readiness: per-branch durability, backup integrity checksums & S3 object keys,
-- and a control-plane audit log for high-impact operations.

ALTER TABLE branches ADD COLUMN durable BOOLEAN NOT NULL DEFAULT false;

ALTER TABLE backups ADD COLUMN sha256 TEXT;
ALTER TABLE backups ADD COLUMN s3_key TEXT;
ALTER TABLE backups ADD COLUMN verified_at TIMESTAMP;

CREATE TABLE audit_logs ( -- Audit log of high-impact control-plane actions.
    id         UUID      PRIMARY KEY NOT NULL,
    actor      TEXT      NOT NULL,
    action     TEXT      NOT NULL,
    target     TEXT      NOT NULL,
    detail     TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX idx_audit_logs_created ON audit_logs(created_at DESC);
