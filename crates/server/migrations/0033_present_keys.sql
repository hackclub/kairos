-- The few presents that say which seconds had a key press or injected input, found without reading the rest.
CREATE INDEX events_present_keys
    ON events (device_id, ts)
    WHERE kind = 'present' AND (body ? 'keys' OR body ? 'injected');
