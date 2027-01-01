PRAGMA user_version = 5;

-- Shutdown and subscription edits are not evidence that a broadcast ended.
-- Older recordings stay protected until confirmed.
ALTER TABLE recording ADD COLUMN completed_utc_us INTEGER;

-- Account for staged files without walking every completed fragment.
CREATE INDEX pending_files ON source_files(track, start_us) WHERE ready = 0;
