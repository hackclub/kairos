-- The project a Hackatime sign-in turns on once it's done, and the page to come back to.
ALTER TABLE hackatime_flows ADD COLUMN project TEXT, ADD COLUMN next TEXT;
