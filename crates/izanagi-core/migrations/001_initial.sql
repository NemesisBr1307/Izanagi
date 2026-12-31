PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;

BEGIN IMMEDIATE;

CREATE TABLE IF NOT EXISTS games (
  game_id INTEGER PRIMARY KEY,
  exe_key TEXT NOT NULL UNIQUE,
  display_name TEXT NOT NULL,
  color_rgb INTEGER NOT NULL CHECK(color_rgb BETWEEN 0 AND 16777215)
);

CREATE TABLE IF NOT EXISTS sessions (
  session_id INTEGER PRIMARY KEY AUTOINCREMENT,
  game_id INTEGER NOT NULL REFERENCES games(game_id),
  root_path TEXT NOT NULL,
  init_path TEXT NOT NULL,
  init_bytes INTEGER NOT NULL DEFAULT 0 CHECK(init_bytes >= 0),
  started_utc_ms INTEGER NOT NULL,
  ended_utc_ms INTEGER,
  qpc_origin INTEGER NOT NULL,
  qpc_frequency INTEGER NOT NULL CHECK(qpc_frequency > 0),
  state TEXT NOT NULL CHECK(state IN ('recording','paused','closed','interrupted')),
  end_reason TEXT,
  codec TEXT NOT NULL CHECK(codec = 'avc1'),
  width INTEGER NOT NULL CHECK(width > 0 AND width % 2 = 0),
  height INTEGER NOT NULL CHECK(height > 0 AND height % 2 = 0),
  config_hash TEXT NOT NULL,
  UNIQUE(root_path, init_path)
);

CREATE UNIQUE INDEX IF NOT EXISTS one_active ON sessions((1))
  WHERE state IN ('recording','paused');
CREATE INDEX IF NOT EXISTS sessions_time ON sessions(started_utc_ms, session_id);
CREATE INDEX IF NOT EXISTS sessions_game ON sessions(game_id, started_utc_ms);

CREATE TABLE IF NOT EXISTS segments (
  segment_id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL REFERENCES sessions ON DELETE CASCADE,
  seq INTEGER NOT NULL CHECK(seq >= 0),
  run_no INTEGER NOT NULL CHECK(run_no >= 0),
  break_reason TEXT NOT NULL DEFAULT 'initial' CHECK(break_reason IN ('initial','focus','loss','device')),
  start_ms INTEGER NOT NULL CHECK(start_ms >= 0),
  end_ms INTEGER NOT NULL CHECK(end_ms > start_ms),
  start_utc_ms INTEGER NOT NULL,
  end_utc_ms INTEGER NOT NULL CHECK(end_utc_ms > start_utc_ms),
  rel_path TEXT NOT NULL,
  size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
  checksum TEXT,
  source_mask INTEGER NOT NULL CHECK(source_mask BETWEEN 0 AND 7),
  audio_trim_json TEXT,
  metadata_version INTEGER NOT NULL DEFAULT 0,
  voice_status TEXT NOT NULL DEFAULT 'off' CHECK(voice_status IN ('off','ok','gap')),
  state TEXT NOT NULL CHECK(state IN ('writing','ready','deleting','lost')),
  CHECK(state <> 'ready' OR (size_bytes > 0 AND checksum IS NOT NULL
    AND metadata_version = 1 AND audio_trim_json IS NOT NULL AND audio_trim_json <> '{}')),
  UNIQUE(session_id, seq),
  UNIQUE(session_id, rel_path),
  UNIQUE(session_id, segment_id)
);

CREATE INDEX IF NOT EXISTS seg_range ON segments(session_id, start_ms, end_ms);
CREATE INDEX IF NOT EXISTS seg_fifo ON segments(state, end_utc_ms, segment_id);
CREATE INDEX IF NOT EXISTS seg_utc ON segments(state, start_utc_ms, segment_id, end_utc_ms);

CREATE TABLE IF NOT EXISTS discord_voice_events (
  event_id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL REFERENCES sessions ON DELETE CASCADE,
  segment_id INTEGER NOT NULL,
  channel_id TEXT NOT NULL,
  user_id TEXT NOT NULL,
  username TEXT,
  avatar_ref TEXT,
  timestamp_ms INTEGER NOT NULL CHECK(timestamp_ms >= 0),
  kind TEXT NOT NULL CHECK(kind IN ('start','stop')),
  synthetic INTEGER NOT NULL DEFAULT 0 CHECK(synthetic IN (0,1)),
  FOREIGN KEY(session_id, segment_id)
    REFERENCES segments(session_id, segment_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS voice_time ON discord_voice_events(session_id, timestamp_ms, event_id);
CREATE INDEX IF NOT EXISTS voice_user ON discord_voice_events(session_id, user_id, timestamp_ms);
CREATE INDEX IF NOT EXISTS voice_seg ON discord_voice_events(segment_id);

CREATE TABLE IF NOT EXISTS thumbnails (
  thumbnail_id INTEGER PRIMARY KEY,
  segment_id INTEGER NOT NULL REFERENCES segments ON DELETE CASCADE,
  timestamp_ms INTEGER NOT NULL CHECK(timestamp_ms >= 0),
  rel_path TEXT NOT NULL,
  size_bytes INTEGER NOT NULL CHECK(size_bytes > 0),
  width INTEGER NOT NULL DEFAULT 160 CHECK(width > 0),
  height INTEGER NOT NULL DEFAULT 90 CHECK(height > 0),
  UNIQUE(segment_id, timestamp_ms)
);

CREATE TABLE IF NOT EXISTS exports (
  export_id INTEGER PRIMARY KEY AUTOINCREMENT,
  request_key TEXT NOT NULL UNIQUE,
  session_id INTEGER REFERENCES sessions ON DELETE SET NULL,
  game_name TEXT NOT NULL,
  in_ms INTEGER NOT NULL CHECK(in_ms >= 0),
  out_ms INTEGER NOT NULL CHECK(out_ms > in_ms),
  actual_in_ms INTEGER,
  actual_out_ms INTEGER,
  mode TEXT NOT NULL CHECK(mode IN ('mixed','editing')),
  local_path TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL CHECK(state IN
    ('planning','awaiting_tail','queued','remuxing','local_ready','failed','cancelled')),
  plan_id TEXT UNIQUE,
  expires_utc_ms INTEGER,
  tail_snapshot_path TEXT,
  upload_state TEXT NOT NULL DEFAULT 'off' CHECK(upload_state IN
    ('off','pending','uploading','sharing','shared','private','retry','auth','cancelled')),
  account_key TEXT,
  folder_id TEXT,
  drive_file_id TEXT,
  web_view_link TEXT,
  local_size_bytes INTEGER CHECK(local_size_bytes > 0),
  local_checksum TEXT,
  uploaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK(uploaded_bytes >= 0),
  attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
  retry_utc_ms INTEGER,
  error_code TEXT,
  created_utc_ms INTEGER NOT NULL,
  updated_utc_ms INTEGER NOT NULL,
  CHECK((actual_in_ms IS NULL AND actual_out_ms IS NULL) OR
    (actual_in_ms IS NOT NULL AND actual_out_ms IS NOT NULL AND
     actual_in_ms >= 0 AND actual_out_ms > actual_in_ms)),
  CHECK(state <> 'planning' OR (plan_id IS NOT NULL AND expires_utc_ms IS NOT NULL)),
  CHECK(upload_state <> 'shared' OR
    (drive_file_id IS NOT NULL AND web_view_link IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS export_queue ON exports(upload_state, retry_utc_ms);
CREATE INDEX IF NOT EXISTS exports_session ON exports(session_id);
CREATE INDEX IF NOT EXISTS plans_expiry ON exports(state, expires_utc_ms);

CREATE TABLE IF NOT EXISTS export_segments (
  export_id INTEGER NOT NULL REFERENCES exports ON DELETE CASCADE,
  segment_id INTEGER NOT NULL REFERENCES segments ON DELETE RESTRICT,
  PRIMARY KEY(export_id, segment_id)
);

CREATE INDEX IF NOT EXISTS pinned ON export_segments(segment_id);

CREATE TRIGGER IF NOT EXISTS release_terminal_pins AFTER UPDATE OF state ON exports
WHEN NEW.state IN ('local_ready','failed','cancelled')
BEGIN
  DELETE FROM export_segments WHERE export_id = NEW.export_id;
END;

CREATE TRIGGER IF NOT EXISTS validate_pin BEFORE INSERT ON export_segments
WHEN NOT EXISTS (
  SELECT 1 FROM exports e JOIN segments s ON e.session_id = s.session_id
  WHERE e.export_id = NEW.export_id AND s.segment_id = NEW.segment_id
    AND e.state IN ('planning','awaiting_tail','queued','remuxing') AND s.state = 'ready'
)
BEGIN
  SELECT RAISE(ABORT, 'invalid pin');
END;

CREATE TRIGGER IF NOT EXISTS immutable_pin BEFORE UPDATE ON export_segments
BEGIN
  SELECT RAISE(ABORT, 'replace pin transactionally');
END;

CREATE TABLE IF NOT EXISTS drive_folders (
  account_key TEXT NOT NULL,
  parent_id TEXT NOT NULL,
  folder_name TEXT NOT NULL,
  folder_id TEXT NOT NULL,
  checked_utc_ms INTEGER NOT NULL,
  PRIMARY KEY(account_key, parent_id, folder_name)
);

PRAGMA user_version = 1;

COMMIT;
