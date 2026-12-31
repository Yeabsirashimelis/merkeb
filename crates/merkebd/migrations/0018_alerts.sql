-- Where a user is told when an app or a server goes down: a webhook of
-- Slack, Discord, Telegram, ntfy, or any address that takes a POST. The
-- address is a secret (whoever has it can post there) and is kept sealed;
-- `host` is the part that may be shown. `everything` is for
-- administrators: the apps of everybody, not only their own.
CREATE TABLE alert_destinations (
    id          BLOB PRIMARY KEY,
    user_id     BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    host        TEXT NOT NULL,
    url         BLOB NOT NULL,
    everything  INTEGER NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL,
    last_ok     TEXT,
    last_error  TEXT,
    UNIQUE (user_id, name)
);

-- Messages still to be delivered. One that is refused is tried again
-- later, a few times.
CREATE TABLE alert_outbox (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    destination_id  BLOB NOT NULL REFERENCES alert_destinations(id) ON DELETE CASCADE,
    event           TEXT NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_try        TEXT NOT NULL,
    created_at      TEXT NOT NULL
);
CREATE INDEX alert_outbox_next ON alert_outbox(next_try);

-- What was last said about an app (NULL: nothing is wrong with it), and
-- how many restarts had been told of, and when.
ALTER TABLE apps ADD COLUMN alerted TEXT;
ALTER TABLE apps ADD COLUMN alerted_restarts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE apps ADD COLUMN alerted_restart_at TEXT;
-- Whether it was said that a server is offline.
ALTER TABLE agents ADD COLUMN alerted INTEGER NOT NULL DEFAULT 0;
