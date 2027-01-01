-- Additive migration from v1. Keep the original recording and all its clocks.
PRAGMA user_version = 2;

ALTER TABLE recording ADD COLUMN peak_height INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recording ADD COLUMN peak_width INTEGER NOT NULL DEFAULT 0;
ALTER TABLE recording ADD COLUMN peak_millifps INTEGER NOT NULL DEFAULT 0;

-- Observed bounds include even the first and last missed segments. There is
-- no presumption that separate audio uses the video's sequence numbers.
CREATE TABLE source_windows (
    track TEXT PRIMARY KEY,
    first_us INTEGER,
    last_us INTEGER,
    language TEXT,
    role TEXT NOT NULL,
    unavailable INTEGER NOT NULL CHECK (unavailable IN (0, 1)),
    fragments INTEGER NOT NULL DEFAULT 0,
    stored_bytes INTEGER NOT NULL DEFAULT 0,
    captured_us INTEGER NOT NULL DEFAULT 0,
    CHECK ((first_us IS NULL AND last_us IS NULL) OR
           (first_us >= 0 AND last_us > first_us))
) STRICT;

-- A row is committed before the first write to the staging file. Video
-- timestamps and muxed audio live in intervals. Sidecars carry their own.
CREATE TABLE source_files (
    track TEXT NOT NULL REFERENCES source_windows(track),
    start_us INTEGER NOT NULL CHECK (start_us >= 0),
    end_us INTEGER NOT NULL CHECK (end_us > start_us),
    bytes INTEGER NOT NULL CHECK (bytes > 0),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    audio TEXT CHECK (audio IS NULL OR json_valid(audio)),
    ready INTEGER NOT NULL DEFAULT 0 CHECK (ready IN (0, 1)),
    PRIMARY KEY (track, start_us),
    CHECK ((track = 'video') = (audio IS NULL))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX audio_fragment_ids ON source_files(json_extract(audio, '$.id'))
WHERE audio IS NOT NULL;

CREATE TRIGGER video_recovered AFTER UPDATE OF recovery ON intervals BEGIN
    UPDATE source_files SET ready = NEW.recovery IN ('verified', 'repaired')
    WHERE track = 'video' AND start_us = NEW.start_us;
END;

-- Maintain live totals without scanning hours of fragments on each poll.
CREATE TRIGGER source_changed AFTER UPDATE OF ready ON source_files
WHEN NEW.ready != OLD.ready BEGIN
    UPDATE source_windows SET
        fragments = fragments + NEW.ready - OLD.ready,
        stored_bytes = stored_bytes + (NEW.ready - OLD.ready) * NEW.bytes,
        captured_us = captured_us + (NEW.ready - OLD.ready) * (NEW.end_us - NEW.start_us)
    WHERE track = NEW.track;
    UPDATE recording SET revision = revision + 1 WHERE NEW.track != 'video';
END;

-- A following program timestamp is a more precise boundary than the
-- rounded duration we had at the live edge. Keep both clocks in sync.
CREATE TRIGGER source_boundary AFTER UPDATE OF end_us ON source_files
WHEN NEW.end_us != OLD.end_us BEGIN
    UPDATE intervals SET end_us = NEW.end_us
    WHERE NEW.track = 'video' AND start_us = NEW.start_us;
    UPDATE source_windows SET captured_us = captured_us + NEW.end_us - OLD.end_us
    WHERE track = NEW.track AND NEW.ready = 1;
    UPDATE recording SET revision = revision + 1;
END;

CREATE INDEX degraded_intervals ON intervals(start_us)
WHERE json_extract(fragment, '$.quality') = 'degraded'
  AND recovery IN ('verified', 'repaired');

-- Compute exact repair ranges on demand. The last boundary includes tails
-- lost when a broadcast ends, even if a track never yielded a single file.
CREATE VIEW source_gaps AS
WITH boundaries AS (
    SELECT track, start_us, end_us FROM source_files WHERE ready = 1
    UNION ALL
    SELECT track, last_us, last_us FROM source_windows WHERE last_us IS NOT NULL
), holes AS (
    SELECT track,
        lag(end_us, 1, first_us) OVER (PARTITION BY track ORDER BY start_us) AS gap_start,
        start_us AS gap_end
    FROM boundaries JOIN source_windows USING (track)
)
SELECT track, gap_start AS start_us, gap_end AS end_us FROM holes WHERE gap_start < gap_end;
