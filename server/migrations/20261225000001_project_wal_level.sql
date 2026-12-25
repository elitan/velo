-- Per-project PostgreSQL wal_level ('replica' default, or 'logical' for logical decoding / CDC).

ALTER TABLE projects
    ADD COLUMN wal_level TEXT NOT NULL DEFAULT 'replica' CHECK (wal_level IN ('replica', 'logical')); -- @enum(ProjectWalLevel)
