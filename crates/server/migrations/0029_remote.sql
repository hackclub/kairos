-- Whether the devices sign in to the servers their person works on over ssh, for the agents that run there.
ALTER TABLE users ADD COLUMN remote_on BOOLEAN NOT NULL DEFAULT FALSE;
