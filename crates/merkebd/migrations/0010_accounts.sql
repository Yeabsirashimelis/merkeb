-- Logins that can be taken back, access tokens, and who may use which server.

-- Raised whenever a user's logins should stop working: a changed password,
-- "log out everywhere". A login token names the value it was issued under.
ALTER TABLE users ADD COLUMN token_epoch INTEGER NOT NULL DEFAULT 0;

-- Long-lived tokens for scripts and CI. Only the SHA-256 digest is stored.
CREATE TABLE api_tokens (
    id           BLOB PRIMARY KEY,
    user_id      BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    created_at   TEXT NOT NULL,
    last_used_at TEXT,
    UNIQUE (user_id, name)
);

-- The servers a user who is not an administrator may deploy to.
CREATE TABLE server_access (
    agent_id BLOB NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    user_id  BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (agent_id, user_id)
);

-- Until now every user could use every server. Nobody loses what they had.
INSERT INTO server_access (agent_id, user_id)
SELECT a.id, u.id FROM agents a, users u WHERE u.is_admin = 0;

-- A key issued to replace a server's key. The old one keeps working until
-- the new one is first used, so that an installation that fails halfway
-- does not lock the running agent out.
ALTER TABLE agents ADD COLUMN pending_key_hash TEXT;
