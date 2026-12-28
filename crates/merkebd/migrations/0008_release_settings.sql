-- Settings of a release that came after the first columns: the install
-- step, the files kept across releases, the memory limit, how long it may
-- take to start, whether it is a worker, and whether the server chose its
-- port. Kept together as JSON, so that the next setting needs no column.
ALTER TABLE releases ADD COLUMN settings TEXT NOT NULL DEFAULT '{}';

-- The release that is answering requests, as the agent last saw it. It
-- differs from the deployed release while a deploy runs or after it failed.
ALTER TABLE apps ADD COLUMN serving INTEGER;
