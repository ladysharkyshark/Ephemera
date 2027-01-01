PRAGMA user_version = 4;

-- Remember the public subscription slug after the live worker goes away.
-- Older recordings keep a null label until rediscovered.
ALTER TABLE recording ADD COLUMN channel TEXT;

-- A live refresh reads recent files, including audio that straddles the
-- start of the window. Older history stays pinned in the session.
CREATE INDEX playback_tail ON source_files(end_us) WHERE ready = 1;
