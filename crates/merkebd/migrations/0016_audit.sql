-- Who did what on this server, and from where.
CREATE TABLE audit (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    at      TEXT NOT NULL,
    actor   TEXT,
    action  TEXT NOT NULL,
    request TEXT NOT NULL,
    status  INTEGER NOT NULL,
    address TEXT
);
CREATE INDEX audit_at ON audit(at);
