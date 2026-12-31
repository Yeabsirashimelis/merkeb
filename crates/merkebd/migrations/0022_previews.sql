-- A preview is an app of its own that stands for another one in a state
-- that is being looked at: a pull request. It names the app it is a
-- preview of, and what the preview is called there ("pr-12").
ALTER TABLE apps ADD COLUMN preview_of BLOB;
ALTER TABLE apps ADD COLUMN preview TEXT;
CREATE UNIQUE INDEX apps_preview ON apps(preview_of, preview) WHERE preview_of IS NOT NULL;
