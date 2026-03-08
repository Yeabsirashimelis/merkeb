-- Agent status enum
CREATE TYPE agent_status AS ENUM ('ONLINE', 'OFFLINE', 'UNHEALTHY');

-- Agents table for remote agent management
CREATE TABLE agents (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL UNIQUE,
    host TEXT NOT NULL,
    port INTEGER NOT NULL DEFAULT 8001,
    status agent_status NOT NULL DEFAULT 'OFFLINE',
    api_key_hash TEXT NOT NULL,
    last_heartbeat TIMESTAMPTZ,
    capabilities JSONB DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Index for faster name lookups
CREATE INDEX idx_agents_name ON agents(name);

-- Index for status queries
CREATE INDEX idx_agents_status ON agents(status);
