-- Set when the agent has been told to go ahead with the step of a restore
-- that cannot be taken back. Until then the restore can be cancelled.
ALTER TABLE restores ADD COLUMN committed INTEGER NOT NULL DEFAULT 0;
