-- Whether a release has run: its release command (migrations and the
-- like) finished and the app came up. A release that is built again,
-- after a rollback to one that was cleaned up or on a server brought
-- back from a snapshot, does not run that command a second time.
ALTER TABLE releases ADD COLUMN released INTEGER NOT NULL DEFAULT 0;
UPDATE releases SET released = 1
 WHERE ready = 1
   AND version <= COALESCE(
        (SELECT a.serving FROM apps a WHERE a.id = releases.app_id), 0);

-- The copy of the database made before the release command of a
-- release runs, and what a backup was made for.
ALTER TABLE releases ADD COLUMN backup_id BLOB;
ALTER TABLE backups ADD COLUMN note TEXT;
