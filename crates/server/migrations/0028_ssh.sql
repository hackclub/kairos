-- When the device last said its person uses ssh and never ran `kairos remote`.
ALTER TABLE devices ADD COLUMN ssh_at TIMESTAMPTZ;
