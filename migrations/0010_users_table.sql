-- Users table for authentication
CREATE TABLE users (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    username TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Add owner relationship to apps
ALTER TABLE apps ADD COLUMN user_id UUID REFERENCES users(id) ON DELETE CASCADE;

-- Index for faster lookups
CREATE INDEX idx_apps_user_id ON apps(user_id);
