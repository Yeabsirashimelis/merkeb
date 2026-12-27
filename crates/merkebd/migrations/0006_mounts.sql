-- A mount serves one app under a path of another app's addresses, so that
-- a front end and its API share one origin: `/api` on the site goes to the API.
CREATE TABLE mounts (
    host_app_id BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,
    app_id      BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (host_app_id, path)
);
CREATE INDEX mounts_app ON mounts(app_id);
