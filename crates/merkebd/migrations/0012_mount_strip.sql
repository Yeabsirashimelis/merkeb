-- A mounted app can be sent requests without the path it is mounted
-- under: /api/users arrives as /users. That is what a development proxy
-- that rewrites the path does.
ALTER TABLE mounts ADD COLUMN strip INTEGER NOT NULL DEFAULT 0;
