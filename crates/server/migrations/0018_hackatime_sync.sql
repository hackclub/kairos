-- A person's Hackatime sign-in, so Kairos can send their credited time into their own Hackatime account.
-- The access token is sealed with a key derived from the server key; the plaintext is never stored.
CREATE TABLE hackatime_links (
    user_id BIGINT PRIMARY KEY REFERENCES users ON DELETE CASCADE,
    token_enc BYTEA NOT NULL,
    hackatime_user_id BIGINT,
    linked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    broken_at TIMESTAMPTZ,
    last_error TEXT,
    checked_at TIMESTAMPTZ
);

-- Kept apart from auth_flows: a row there with a user_id signs that user in.
CREATE TABLE hackatime_flows (
    state_hash TEXT PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users ON DELETE CASCADE,
    verifier TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);

-- project is the Kairos project id when sync was first turned on, name the Hackatime project it is sent to.
-- caught_up once one pass got through all of its past time.
CREATE TABLE hackatime_sync (
    user_id BIGINT NOT NULL REFERENCES users ON DELETE CASCADE,
    project TEXT NOT NULL,
    name TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    enabled_at TIMESTAMPTZ NOT NULL,
    caught_up BOOLEAN NOT NULL DEFAULT FALSE,
    reported_seconds DOUBLE PRECISION,
    reported_at TIMESTAMPTZ,
    PRIMARY KEY (user_id, project)
);

-- Every beat sent, by unix second.
CREATE TABLE hackatime_beats (
    user_id BIGINT NOT NULL REFERENCES users ON DELETE CASCADE,
    project TEXT NOT NULL,
    ts BIGINT NOT NULL,
    sent_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, project, ts)
);
