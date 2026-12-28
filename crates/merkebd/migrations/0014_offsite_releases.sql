-- The release archives that have a copy in the storage outside this
-- server: the one each app runs, so that a server brought back from a
-- snapshot can start its apps again.
CREATE TABLE offsite_releases (
    app_id     BLOB NOT NULL,
    release_id BLOB NOT NULL,
    PRIMARY KEY (app_id, release_id)
);
