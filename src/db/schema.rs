pub const CREATE_SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;

CREATE TABLE IF NOT EXISTS series (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title TEXT NOT NULL,
    sort_title TEXT,
    cover_path TEXT,
    status TEXT,
    fetch_url TEXT,
    metadata_json TEXT,
    reading_mode TEXT DEFAULT 'webtoon',
    is_hidden INTEGER NOT NULL DEFAULT 0,
    category TEXT,
    chapters_checked_at TEXT
);

CREATE TABLE IF NOT EXISTS chapters (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    series_id INTEGER NOT NULL REFERENCES series(id) ON DELETE CASCADE,
    chapter_number REAL NOT NULL,
    file_path TEXT,
    page_count INTEGER,
    fetch_url TEXT,
    is_bookmarked INTEGER NOT NULL DEFAULT 0,
    title TEXT,
    UNIQUE(series_id, chapter_number)
);

CREATE TABLE IF NOT EXISTS progress (
    chapter_id INTEGER PRIMARY KEY REFERENCES chapters(id) ON DELETE CASCADE,
    last_page_read INTEGER NOT NULL DEFAULT 0,
    is_completed INTEGER NOT NULL DEFAULT 0,
    last_read_at TEXT
);

CREATE TABLE IF NOT EXISTS app_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chapters_series_id ON chapters(series_id);
CREATE INDEX IF NOT EXISTS idx_chapters_file_path ON chapters(file_path);
CREATE INDEX IF NOT EXISTS idx_progress_last_read ON progress(last_read_at);
"#;
