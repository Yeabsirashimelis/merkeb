-- Initial schema. Ids are UUIDs stored as BLOBs, timestamps are RFC 3339
-- text written by the server, and JSON documents are stored as text.

CREATE TABLE users (
    id            BLOB PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    is_admin      INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL
);

-- A server is a machine running the agent. The agent authenticates with an
-- API key; only its SHA-256 digest is stored.
CREATE TABLE agents (
    id             BLOB PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    api_key_hash   TEXT NOT NULL UNIQUE,
    status         TEXT NOT NULL DEFAULT 'OFFLINE',
    last_heartbeat TEXT,
    hostname       TEXT,
    os             TEXT,
    arch           TEXT,
    version        TEXT,
    created_at     TEXT NOT NULL
);

-- `desired` and `generation` are what the user asked for. `status`, `pid`,
-- `restarts`, `health` and `message` are what the agent last reported, and
-- `reported_generation` says which generation that report was about.
CREATE TABLE apps (
    id                  BLOB PRIMARY KEY,
    user_id             BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    agent_id            BLOB REFERENCES agents(id) ON DELETE SET NULL,
    name                TEXT NOT NULL,
    desired             TEXT NOT NULL DEFAULT 'STOPPED',
    generation          INTEGER NOT NULL DEFAULT 0,
    current_release_id  BLOB,
    status              TEXT NOT NULL DEFAULT 'STOPPED',
    pid                 INTEGER,
    restarts            INTEGER NOT NULL DEFAULT 0,
    health              TEXT,
    message             TEXT,
    reported_generation INTEGER NOT NULL DEFAULT -1,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    UNIQUE (user_id, name)
);

CREATE INDEX idx_apps_agent_id ON apps(agent_id);

-- An immutable snapshot of the code (an uploaded archive) and how to run it.
CREATE TABLE releases (
    id           BLOB PRIMARY KEY,
    app_id       BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    version      INTEGER NOT NULL,
    command      TEXT NOT NULL,
    build        TEXT,
    port         INTEGER NOT NULL,
    env          TEXT NOT NULL DEFAULT '{}',
    health_path  TEXT,
    stop_timeout INTEGER,
    size         INTEGER NOT NULL DEFAULT 0,
    ready        INTEGER NOT NULL DEFAULT 0,
    created_at   TEXT NOT NULL,
    UNIQUE (app_id, version)
);

CREATE TABLE logs (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    app_id     BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    stream     TEXT NOT NULL,
    message    TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_logs_app_id ON logs(app_id, id);
CREATE INDEX idx_logs_created_at ON logs(created_at);
