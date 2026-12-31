-- How each run of a scheduled job ended, as the agent reported it. The
-- last runs of each job are kept.
CREATE TABLE job_runs (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    app_id           BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    job              TEXT NOT NULL,
    request          BLOB,
    started_at       TEXT NOT NULL,
    finished_at      TEXT NOT NULL,
    ok               INTEGER NOT NULL,
    outcome          TEXT NOT NULL,
    release_version  INTEGER NOT NULL,
    -- An agent that is not sure its report arrived sends it again.
    UNIQUE (app_id, job, started_at)
);
CREATE INDEX job_runs_by_job ON job_runs(app_id, job, id);

-- Runs somebody asked for that no agent has reported yet.
CREATE TABLE job_requests (
    id          BLOB PRIMARY KEY,
    app_id      BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    job         TEXT NOT NULL,
    created_at  TEXT NOT NULL
);
