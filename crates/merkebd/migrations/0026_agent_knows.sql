-- What an agent says it can do, beyond what it could when abilities were
-- first written down: names separated by commas, such as `timezones`.
-- A release that needs one is refused for a server that does not say it,
-- with the upgrade named, instead of running differently there.
ALTER TABLE agents ADD COLUMN knows TEXT NOT NULL DEFAULT '';
