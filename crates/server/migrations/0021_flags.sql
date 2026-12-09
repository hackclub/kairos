ALTER TABLE users DROP CONSTRAINT users_role_check;
ALTER TABLE users ADD CONSTRAINT users_role_check CHECK (role IN ('user', 'reviewer', 'admin', 'superadmin'));

CREATE TABLE flags (
    name TEXT PRIMARY KEY,
    audience TEXT NOT NULL CHECK (audience IN ('off', 'admins', 'everyone')),
    updated_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
