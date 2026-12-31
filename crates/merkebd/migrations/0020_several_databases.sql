-- An app may use a database of each engine: a PostgreSQL and a MySQL
-- one, say. The link used to allow one database for an app.
CREATE TABLE database_links (
    app_id      BLOB NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    database_id BLOB NOT NULL REFERENCES databases(id) ON DELETE CASCADE,
    PRIMARY KEY (app_id, database_id)
);
INSERT INTO database_links (app_id, database_id) SELECT app_id, database_id FROM database_apps;
DROP TABLE database_apps;
ALTER TABLE database_links RENAME TO database_apps;
CREATE INDEX database_apps_database ON database_apps(database_id);
