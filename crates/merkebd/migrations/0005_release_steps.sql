-- A command run before a release first starts (migrations), and a
-- directory to serve as files instead of running a command.
ALTER TABLE releases ADD COLUMN release_command TEXT;
ALTER TABLE releases ADD COLUMN static_dir TEXT;
