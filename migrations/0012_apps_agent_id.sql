-- Add agent reference to apps table
ALTER TABLE apps ADD COLUMN agent_id UUID REFERENCES agents(id) ON DELETE SET NULL;

-- Index for faster agent lookups
CREATE INDEX idx_apps_agent_id ON apps(agent_id);
