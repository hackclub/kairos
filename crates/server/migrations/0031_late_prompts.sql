-- Which `late_prompt` events were approved to add time or turned down. One with no row here waits and adds nothing.
-- The background job counts the device again for each decision and sets `counted`.
CREATE TABLE late_prompts (
    device_id BIGINT NOT NULL,
    seq BIGINT NOT NULL,
    approved BOOLEAN NOT NULL,
    decided_by BIGINT REFERENCES users ON DELETE SET NULL,
    decided_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    counted BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (device_id, seq),
    FOREIGN KEY (device_id, seq) REFERENCES events ON DELETE CASCADE
);
CREATE INDEX late_prompts_to_count ON late_prompts (device_id) WHERE NOT counted;
