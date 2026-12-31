-- Teams: accounts that work on the same apps. An app or a database is put
-- into one team at most by its owner, and from then on the team's members
-- can use it as far as their role goes: a viewer looks, a developer also
-- deploys and changes, an owner also deletes and says who is in the team.
CREATE TABLE teams (
    id         BLOB PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL
);

CREATE TABLE team_members (
    team_id  BLOB NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    user_id  BLOB NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role     TEXT NOT NULL,
    added_at TEXT NOT NULL,
    PRIMARY KEY (team_id, user_id)
);
CREATE INDEX team_members_user ON team_members(user_id);

ALTER TABLE apps ADD COLUMN team_id BLOB;
ALTER TABLE databases ADD COLUMN team_id BLOB;
