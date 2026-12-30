-- What each app used, minute by minute: the share of one processor it
-- kept busy (100 is one processor) and its memory in bytes. Of the
-- readings of a minute the highest is kept. A week is kept.
CREATE TABLE metrics (
    app_id  BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    minute  INTEGER NOT NULL,
    cpu     REAL,
    memory  INTEGER NOT NULL,
    PRIMARY KEY (app_id, minute)
) WITHOUT ROWID;
