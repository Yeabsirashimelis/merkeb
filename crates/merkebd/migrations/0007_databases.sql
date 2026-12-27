-- A database created on a server for the user's apps. The password is
-- encrypted like a secret. `status` is what the agent last reported:
-- CREATING, READY, FAILED or DELETING.
CREATE TABLE databases (
    id         BLOB PRIMARY KEY,
    user_id    BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    agent_id   BLOB NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    name       TEXT NOT NULL UNIQUE,
    engine     TEXT NOT NULL,
    password   BLOB NOT NULL,
    port       INTEGER,
    status     TEXT NOT NULL,
    message    TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX databases_agent ON databases(agent_id);

-- Apps that are given the address of a database in DATABASE_URL. Deleting
-- an app never deletes the database it used.
CREATE TABLE database_apps (
    app_id      BLOB PRIMARY KEY REFERENCES apps(id) ON DELETE CASCADE,
    database_id BLOB NOT NULL REFERENCES databases(id) ON DELETE CASCADE
);
CREATE INDEX database_apps_database ON database_apps(database_id);

-- A copy of a database's contents, stored by merkebd. `reason` is manual,
-- automatic, uploaded or before-restore. `status` is PENDING until the agent
-- has made and uploaded the copy, then READY or FAILED.
CREATE TABLE backups (
    id          BLOB PRIMARY KEY,
    database_id BLOB NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
    reason      TEXT NOT NULL,
    status      TEXT NOT NULL,
    message     TEXT,
    size        INTEGER NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL,
    finished_at TEXT
);
CREATE INDEX backups_database ON backups(database_id, created_at);

-- A request to replace a database's contents with those of a backup. The
-- agent first saves the current contents as `safety_backup_id`.
CREATE TABLE restores (
    id               BLOB PRIMARY KEY,
    database_id      BLOB NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
    backup_id        BLOB NOT NULL REFERENCES backups(id) ON DELETE CASCADE,
    safety_backup_id BLOB NOT NULL,
    status           TEXT NOT NULL,
    message          TEXT,
    created_at       TEXT NOT NULL,
    finished_at      TEXT
);
