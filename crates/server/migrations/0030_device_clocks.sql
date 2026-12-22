-- How far a device's clock was behind the server's in each hour of that clock (credit_v17 compares two devices' times). An
-- hour that is over never changes, so credit rebuilt later comes out the same.
CREATE TABLE device_clocks (
    device_id BIGINT NOT NULL REFERENCES devices ON DELETE CASCADE,
    since DOUBLE PRECISION NOT NULL,
    skew DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (device_id, since)
);
