PRAGMA user_version = 3;

-- Last confirmed contact, including heartbeats on a quiet channel. A restart
-- cannot assume the socket was still delivering up to the time of a crash.
ALTER TABLE recording ADD COLUMN chat_contact_us INTEGER CHECK (chat_contact_us >= 0);

CREATE TABLE chat_events (
    sequence INTEGER PRIMARY KEY,
    broadcast_us INTEGER NOT NULL CHECK (broadcast_us >= 0),
    platform_utc_us INTEGER,
    received_utc_us INTEGER NOT NULL,
    payload TEXT NOT NULL CHECK (json_valid(payload)),
    message_id TEXT GENERATED ALWAYS AS (json_extract(payload, '$.id')) UNIQUE,
    deleted_id TEXT GENERATED ALWAYS AS (json_extract(payload, '$.message_id')) UNIQUE
) STRICT;
CREATE INDEX chat_time ON chat_events (broadcast_us, sequence);

CREATE TABLE chat_gaps (
    start_us INTEGER PRIMARY KEY CHECK (start_us >= 0),
    end_us INTEGER CHECK (end_us > start_us),
    reason TEXT NOT NULL CHECK (reason IN ('late_start', 'restart', 'disconnect'))
) STRICT;
CREATE UNIQUE INDEX chat_gap_open ON chat_gaps ((1)) WHERE end_us IS NULL;
