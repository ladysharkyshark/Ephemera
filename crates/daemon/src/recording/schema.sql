PRAGMA user_version = 1;

CREATE TABLE recording (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    platform TEXT NOT NULL,
    broadcast_id TEXT NOT NULL,
    platform_start_utc_us INTEGER NOT NULL,
    capture_start_utc_us INTEGER NOT NULL,
    earliest_chat_utc_us INTEGER,
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0)
) STRICT;

CREATE TABLE intervals (
    start_us INTEGER PRIMARY KEY CHECK (start_us >= 0),
    end_us INTEGER NOT NULL CHECK (end_us > start_us),
    recovery TEXT NOT NULL CHECK (recovery IN
        ('pending', 'verified', 'corrupt', 'repaired', 'irrecoverable')),
    -- The v1 fragment and its nested ID use the same compact serde encoding.
    -- Keep the whole ID as text so sequence numbers retain all 64 bits.
    fragment TEXT CHECK (fragment IS NULL OR json_valid(fragment)),
    fragment_id TEXT GENERATED ALWAYS AS (json_extract(fragment, '$.id')) UNIQUE,
    CHECK ((fragment IS NULL AND recovery = 'irrecoverable') OR fragment_id IS NOT NULL)
) STRICT;

CREATE TRIGGER interval_added AFTER INSERT ON intervals BEGIN
    UPDATE recording SET revision = revision + 1;
END;
CREATE TRIGGER recovery_changed AFTER UPDATE OF recovery ON intervals BEGIN
    UPDATE recording SET revision = revision + 1;
END;
