-- V22: Unify registry table and column names around `package` (ADR-0091).
-- Historical migrations 001..021 remain immutable; existing v21 databases
-- migrate losslessly in place inside a single transaction after VACUUM INTO.

ALTER TABLE parts RENAME TO packages;
ALTER TABLE packages RENAME COLUMN part_hash TO package_hash;
ALTER TABLE packages RENAME COLUMN part_source TO package_source;

DROP INDEX IF EXISTS idx_parts_plan_id;
DROP INDEX IF EXISTS idx_parts_name;
CREATE INDEX idx_packages_plan_id ON packages(plan_id);
CREATE INDEX idx_packages_name ON packages(name);

ALTER TABLE files RENAME COLUMN part_id TO package_id;
DROP INDEX IF EXISTS idx_files_part;
CREATE INDEX IF NOT EXISTS idx_files_package ON files(package_id);

ALTER TABLE dependencies RENAME COLUMN part_id TO package_id;

ALTER TABLE conflicts RENAME COLUMN part_id TO package_id;
DROP INDEX IF EXISTS idx_conflicts_part;
CREATE INDEX IF NOT EXISTS idx_conflicts_package ON conflicts(package_id);

ALTER TABLE replaces RENAME COLUMN part_id TO package_id;
DROP INDEX IF EXISTS idx_replaces_part;
CREATE INDEX IF NOT EXISTS idx_replaces_package ON replaces(package_id);

ALTER TABLE history RENAME COLUMN part_name TO package_name;
DROP INDEX IF EXISTS idx_history_part_name;
CREATE INDEX idx_history_package_name ON history(package_name);

ALTER TABLE transaction_ops RENAME COLUMN part_name TO package_name;
ALTER TABLE transaction_ops RENAME COLUMN part_hash TO package_hash;
