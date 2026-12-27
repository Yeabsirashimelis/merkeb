-- Public IPv4 address of the server, used for the automatic app addresses.
ALTER TABLE agents ADD COLUMN address TEXT;
