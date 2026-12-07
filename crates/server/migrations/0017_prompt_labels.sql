-- Prompt labels are experimental and opt-in: devices label prompts and send the labels only while labels_on is set.
ALTER TABLE users ADD COLUMN labels_on BOOLEAN NOT NULL DEFAULT FALSE;

-- One row per labeled prompt, keyed by the hash of its event. The prompt's text never leaves the device.
CREATE TABLE prompt_labels (
    user_id BIGINT NOT NULL REFERENCES users ON DELETE CASCADE,
    device_id BIGINT NOT NULL REFERENCES devices ON DELETE CASCADE,
    hash TEXT NOT NULL,
    ts DOUBLE PRECISION NOT NULL,
    harness TEXT NOT NULL DEFAULT '',
    project TEXT NOT NULL DEFAULT '',
    v SMALLINT NOT NULL,
    go BOOLEAN NOT NULL,
    question BOOLEAN NOT NULL,
    PRIMARY KEY (device_id, hash)
);
CREATE INDEX prompt_labels_user ON prompt_labels (user_id, ts);
