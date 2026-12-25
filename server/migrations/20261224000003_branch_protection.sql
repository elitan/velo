-- Branch protection (prevents accidental delete, reset, or in-place restore on protected branches).

ALTER TABLE branches ADD COLUMN protected BOOLEAN NOT NULL DEFAULT false;
UPDATE branches SET protected = true WHERE is_root = true;
