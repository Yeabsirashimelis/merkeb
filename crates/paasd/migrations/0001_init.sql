-- Initial schema. Ids are UUIDs stored as BLOBs, timestamps are RFC 3339
-- text written by the server, and JSON documents are stored as text.

CREATE TABLE users (
    id            BLOB PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    is_admin      INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL
);

CREATE TABLE agents (
    id             BLOB PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    host           TEXT NOT NULL,
    port           INTEGER NOT NULL DEFAULT 8001,
    status         TEXT NOT NULL DEFAULT 'OFFLINE',
    api_key_hash   TEXT NOT NULL,
    last_heartbeat TEXT,
    capabilities   TEXT NOT NULL DEFAULT '{}',
    created_at     TEXT NOT NULL
);

CREATE TABLE apps (
    id          BLOB PRIMARY KEY,
    name        TEXT NOT NULL,
    command     TEXT NOT NULL,
    status      TEXT NOT NULL,
    port        INTEGER NOT NULL,
    working_dir TEXT NOT NULL DEFAULT '',
    pid         INTEGER,
    env_vars    TEXT NOT NULL DEFAULT '{}',
    user_id     BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    agent_id    BLOB REFERENCES agents(id) ON DELETE SET NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE INDEX idx_apps_user_id ON apps(user_id);
CREATE INDEX idx_apps_agent_id ON apps(agent_id);

CREATE TABLE logs (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    app_id     BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    stream     TEXT NOT NULL,
    message    TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_logs_app_id ON logs(app_id, id);
CREATE INDEX idx_logs_created_at ON logs(created_at);
