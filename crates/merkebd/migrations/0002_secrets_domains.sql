-- Secrets are environment variables kept out of merkeb.toml. `value` is
-- encrypted with the server's master key; the name is not secret.
CREATE TABLE secrets (
    app_id     BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    value      BLOB NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (app_id, name)
);

-- A domain routes to exactly one app, whoever owns it.
CREATE TABLE domains (
    domain     TEXT PRIMARY KEY,
    app_id     BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL
);
CREATE INDEX domains_app ON domains(app_id);

-- Whether the server's agent manages a reverse proxy, so domains can work.
ALTER TABLE agents ADD COLUMN proxy INTEGER NOT NULL DEFAULT 0;
