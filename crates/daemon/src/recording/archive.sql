PRAGMA user_version = 6;

-- One main archive stream ('main') plus optional companion streams for late
-- tracks that cannot be added in place after the main Tracks header is locked.
CREATE TABLE archive_streams (
    stream TEXT PRIMARY KEY,
    file_name TEXT NOT NULL UNIQUE,
    segment_data_offset INTEGER NOT NULL CHECK (segment_data_offset > 0),
    reserved_bytes INTEGER NOT NULL CHECK (reserved_bytes >= 512),
    tracks_offset INTEGER NOT NULL CHECK (tracks_offset >= reserved_bytes),
    timestamp_scale_ns INTEGER NOT NULL CHECK (timestamp_scale_ns > 0),
    origin_broadcast_us INTEGER NOT NULL CHECK (origin_broadcast_us >= 0),
    committed_bytes INTEGER NOT NULL CHECK (committed_bytes >= segment_data_offset + tracks_offset),
    committed_end_us INTEGER NOT NULL CHECK (committed_end_us >= origin_broadcast_us),
    tracks_ebml BLOB NOT NULL,
    track_layout TEXT NOT NULL CHECK (json_valid(track_layout)),
    audio_state TEXT NOT NULL CHECK (json_valid(audio_state)),
    finalized INTEGER NOT NULL DEFAULT 0 CHECK (finalized IN (0, 1))
) STRICT;

-- Contiguous committed encoding jobs in chronological order. Each row records
-- the committed byte range inside the MKV file and the covered source range.
CREATE TABLE archive_jobs (
    stream TEXT NOT NULL REFERENCES archive_streams(stream),
    job_index INTEGER NOT NULL CHECK (job_index >= 0),
    source_start_us INTEGER NOT NULL CHECK (source_start_us >= 0),
    source_end_us INTEGER NOT NULL CHECK (source_end_us > source_start_us),
    archive_start_ticks INTEGER NOT NULL CHECK (archive_start_ticks >= 0),
    archive_end_ticks INTEGER NOT NULL CHECK (archive_end_ticks > archive_start_ticks),
    byte_start INTEGER NOT NULL CHECK (byte_start > 0),
    byte_end INTEGER NOT NULL CHECK (byte_end > byte_start),
    cluster_count INTEGER NOT NULL CHECK (cluster_count > 0),
    source_fragments TEXT NOT NULL CHECK (json_valid(source_fragments)),
    PRIMARY KEY (stream, job_index)
) STRICT, WITHOUT ROWID;

CREATE INDEX archive_jobs_source_span ON archive_jobs(stream, source_start_us, source_end_us);

-- Keyframe random-access index persisted alongside commits. Used to build
-- Matroska Cues at finalization and to serve on-demand seeks while growing.
CREATE TABLE archive_cues (
    stream TEXT NOT NULL REFERENCES archive_streams(stream),
    cue_ticks INTEGER NOT NULL CHECK (cue_ticks >= 0),
    track_number INTEGER NOT NULL CHECK (track_number > 0),
    cluster_rel_offset INTEGER NOT NULL CHECK (cluster_rel_offset >= 0),
    relative_position INTEGER NOT NULL CHECK (relative_position >= 0),
    job_index INTEGER NOT NULL CHECK (job_index >= 0),
    PRIMARY KEY (stream, track_number, cue_ticks, cluster_rel_offset),
    FOREIGN KEY (stream, job_index) REFERENCES archive_jobs(stream, job_index)
) STRICT, WITHOUT ROWID;

-- Tracks header mutation phases separately for crash-safe finalization recovery.
CREATE TABLE archive_header_journal (
    stream TEXT PRIMARY KEY REFERENCES archive_streams(stream),
    phase TEXT NOT NULL CHECK (phase IN ('idle', 'tail_appended', 'header_patching', 'finalized')),
    tail_offset INTEGER NOT NULL CHECK (tail_offset >= 0),
    final_bytes INTEGER NOT NULL CHECK (final_bytes >= tail_offset)
) STRICT;

-- Ownership intent persisted BEFORE creating a new MKV file so a crash prior
-- to the first job commit can safely recover our own file while still refusing
-- pre-existing unrelated files.
CREATE TABLE archive_intents (
    stream TEXT PRIMARY KEY,
    file_name TEXT NOT NULL UNIQUE
) STRICT;
