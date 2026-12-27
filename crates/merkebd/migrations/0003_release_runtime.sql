-- Language runtimes a release needs installed, e.g. "node@22".
ALTER TABLE releases ADD COLUMN runtime TEXT;
