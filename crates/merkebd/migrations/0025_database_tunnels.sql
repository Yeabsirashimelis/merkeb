-- An app on several servers that uses a database: the database stays on
-- the app's first server, and every other server of the app reaches it
-- through a port of its own on 127.0.0.1, which leads there. The port is
-- kept, so the address the app is given does not change between starts.
CREATE TABLE database_tunnels (
    database_id BLOB NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
    agent_id    BLOB NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    port        INTEGER NOT NULL,
    PRIMARY KEY (database_id, agent_id),
    UNIQUE (agent_id, port)
) WITHOUT ROWID;
