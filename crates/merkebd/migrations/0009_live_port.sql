-- The port an app really answers on. Behind the proxy a new release starts
-- beside the old one, on another port than the one its release names.
ALTER TABLE apps ADD COLUMN live_port INTEGER;
