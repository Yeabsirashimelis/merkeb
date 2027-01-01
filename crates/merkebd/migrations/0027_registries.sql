-- Logins at container registries, for the images an app's Dockerfile
-- starts from. `password` is encrypted with the server's master key.
CREATE TABLE registries (
    app_id     BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    host       TEXT NOT NULL,
    username   TEXT NOT NULL,
    password   BLOB NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (app_id, host)
);
