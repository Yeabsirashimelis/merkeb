-- Settings of the server itself. Values that are secret are sealed.
CREATE TABLE settings (
    name  TEXT PRIMARY KEY,
    value BLOB NOT NULL
);

-- When a backup was copied to the storage outside this server, or why
-- the last try failed.
ALTER TABLE backups ADD COLUMN offsite_at DATETIME;
ALTER TABLE backups ADD COLUMN offsite_error TEXT;

-- Copies that have to be removed from that storage, because the backup
-- they are of is gone.
CREATE TABLE offsite_removals (
    key TEXT PRIMARY KEY
);

-- However a backup goes (deleted, pruned, or with its database), its copy
-- is noted for removal.
CREATE TRIGGER backups_offsite_removed AFTER DELETE ON backups
WHEN OLD.offsite_at IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO offsite_removals (key)
    VALUES ('databases/' || lower(hex(OLD.database_id)) || '/' || lower(hex(OLD.id)) || '.dump');
END;
