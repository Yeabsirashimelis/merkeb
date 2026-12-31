-- An app on several servers. Its first server is the one in apps.agent_id:
-- its address, databases and jobs are there. Every other server it runs on
-- has a row here, with what that server said about it last.
CREATE TABLE app_instances (
    app_id     BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    agent_id   BLOB NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    -- The release it runs: the app's, once that one has run on the first
    -- server. A release that fails there never comes here.
    release_id BLOB,
    -- Counted here and not on the app: it moves when this instance has
    -- to start again, which is later than the app's own.
    generation INTEGER NOT NULL DEFAULT 0,
    -- The generation of the app this instance last caught up with.
    follows    INTEGER NOT NULL DEFAULT -1,
    desired    TEXT NOT NULL DEFAULT 'RUNNING',
    status     TEXT NOT NULL DEFAULT 'PENDING',
    message    TEXT,
    pid        INTEGER,
    restarts   INTEGER NOT NULL DEFAULT 0,
    health     TEXT,
    serving    INTEGER,
    live_port  INTEGER,
    added_at   TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (app_id, agent_id)
) WITHOUT ROWID;
CREATE INDEX app_instances_agent ON app_instances(agent_id);

-- Where the control server last saw the agent connect from, whatever kind
-- of address that is: on a private network it is how the other servers
-- reach this one.
ALTER TABLE agents ADD COLUMN seen_from TEXT;
-- Whether the agent there can run an app that is on other servers too.
ALTER TABLE agents ADD COLUMN shares INTEGER NOT NULL DEFAULT 0;
-- What a server shows the others to prove it is one of them.
ALTER TABLE agents ADD COLUMN mesh_cert TEXT;
ALTER TABLE agents ADD COLUMN mesh_key BLOB;

-- What an app uses is read on each of its servers: a reading says which.
CREATE TABLE metrics_by_server (
    app_id   BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    agent_id BLOB NOT NULL,
    minute   INTEGER NOT NULL,
    cpu      REAL,
    memory   INTEGER NOT NULL,
    PRIMARY KEY (app_id, minute, agent_id)
) WITHOUT ROWID;
INSERT INTO metrics_by_server (app_id, agent_id, minute, cpu, memory)
SELECT m.app_id, COALESCE(a.agent_id, x''), m.minute, m.cpu, m.memory
  FROM metrics m JOIN apps a ON a.id = m.app_id;
DROP TABLE metrics;
ALTER TABLE metrics_by_server RENAME TO metrics;

-- And so does a line of its output, once the app is on several.
ALTER TABLE logs ADD COLUMN server TEXT;

-- What was said about the app on that server, as on the app for its first.
ALTER TABLE app_instances ADD COLUMN alerted TEXT;
ALTER TABLE app_instances ADD COLUMN alerted_restarts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE app_instances ADD COLUMN alerted_restart_at TEXT;
