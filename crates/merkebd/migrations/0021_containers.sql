-- Whether the agent on a server can build a Dockerfile and run what it
-- makes. An agent from before this, or one started by hand, cannot.
ALTER TABLE agents ADD COLUMN containers INTEGER NOT NULL DEFAULT 0;
