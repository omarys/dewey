#![allow(dead_code)]

pub mod models;
pub mod schema;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use models::{Chapter, ChapterWithProgress, Progress, Series, SeriesStats, SeriesWithStats};
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// What a shelf holds: prose (light novels) or comics (manga, manhwa, comicbooks).
///
/// Two series may share a title as long as they sit on different kinds of shelf —
/// a webtoon and its light novel are separate library entries — while two comics
/// with the same title stay one entry, however their sub-shelves are named. An
/// unshelved row counts as a comic, which is what library rows looked like before
/// shelves existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Comic,
    Prose,
}

pub fn media_kind(category: Option<&str>) -> MediaKind {
    let shelf = category
        .and_then(|c| c.split('/').next())
        .map(str::trim)
        .unwrap_or_default();
    if shelf.eq_ignore_ascii_case(crate::scanner::LIGHT_NOVEL_CATEGORY) {
        MediaKind::Prose
    } else {
        MediaKind::Comic
    }
}

/// Normalizes a series title for identity matching: lowercase, with punctuation
/// and runs of whitespace collapsed to single spaces.
///
/// Ensures filesystem-sanitized folder names (e.g. `Foo_ Bar` scanned as
/// `Foo  Bar`) still match the canonical title (`Foo: Bar`).
pub fn normalize_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut pending_space = false;
    for ch in title.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        } else {
            pending_space = true;
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct ChapterScanEntry {
    pub chapter_number: f64,
    pub file_path: String,
    pub page_count: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ExistingChapterInfo {
    pub id: i64,
    pub chapter_number: f64,
    pub page_count: Option<i64>,
}

pub type ExistingChaptersMap = HashMap<String, ExistingChapterInfo>;

#[derive(Debug, Clone, PartialEq)]
pub struct RecentReadRecord {
    pub series_title: String,
    pub chapter_number: f64,
    pub file_path: String,
    pub last_page_read: i64,
    pub last_read_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteChapterInfo {
    pub chapter_number: f64,
    pub title: Option<String>,
    pub fetch_url: Option<String>,
}

/// Reading state for one chapter, as recovered from an external backup.
#[derive(Debug, Clone)]
pub struct ImportChapterState {
    pub chapter_id: i64,
    pub last_page_read: i64,
    pub completed: bool,
    pub bookmarked: bool,
    /// RFC 3339 timestamp of the last read, when the backup recorded one.
    pub last_read_at: Option<String>,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_profile(path, crate::config::StorageProfile::Fast)
    }

    pub fn open_with_profile(path: &Path, profile: crate::config::StorageProfile) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create DB directory: {:?}", parent))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite database at {:?}", path))?;

        // Configure high-performance SQLite pragmas tailored to the storage medium
        let pragmas = match profile {
            crate::config::StorageProfile::Fast => {
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA cache_size = -64000;
                 PRAGMA mmap_size = 268435456;
                 PRAGMA temp_store = MEMORY;"
            }
            crate::config::StorageProfile::Usb => {
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA cache_size = -32000;
                 PRAGMA mmap_size = 0;
                 PRAGMA temp_store = MEMORY;"
            }
        };

        conn.execute_batch(pragmas)?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };

        db.init_schema()?;
        Ok(db)
    }

    pub fn in_memory() -> Result<Self> {
        let conn =
            Connection::open_in_memory().context("Failed to open in-memory SQLite database")?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(schema::CREATE_SCHEMA)
            .context("Failed to initialize database schema")?;

        // Run non-destructive column migrations if existing database is missing columns
        let _ = conn.execute("ALTER TABLE series ADD COLUMN fetch_url TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE series ADD COLUMN reading_mode TEXT DEFAULT 'webtoon'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE series ADD COLUMN is_hidden INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE series ADD COLUMN category TEXT", []);
        let _ = conn.execute("ALTER TABLE series ADD COLUMN chapters_checked_at TEXT", []);
        let _ = conn.execute("ALTER TABLE chapters ADD COLUMN fetch_url TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE chapters ADD COLUMN is_bookmarked INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // Chapter titles arrive with Komikku imports; older rows stay NULL and
        // fall back to "Chapter N" when exported.
        let _ = conn.execute("ALTER TABLE chapters ADD COLUMN title TEXT", []);
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_chapters_file_path ON chapters(file_path)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_chapters_bookmarked ON chapters(is_bookmarked)",
            [],
        );

        // Repair corrupted progress: clamp last_page_read to the chapter's
        // page count where one is known (e.g. a reader once reported a global
        // page number far beyond a single chapter). Idempotent.
        let _ = conn.execute_batch(
            "UPDATE progress SET last_page_read = c.page_count
             FROM chapters c
             WHERE c.id = progress.chapter_id
               AND c.page_count IS NOT NULL AND c.page_count > 0
               AND progress.last_page_read > c.page_count;",
        );
        Ok(())
    }

    /// Single grouped SQL query retrieving all series and their computed statistics in ONE roundtrip
    pub fn get_all_series(&self) -> Result<Vec<SeriesWithStats>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT
                s.id, s.title, s.sort_title, s.cover_path, s.status, s.fetch_url, s.metadata_json, s.reading_mode, s.is_hidden, s.category, s.chapters_checked_at,
                COUNT(c.id) AS total_count,
                SUM(CASE WHEN c.file_path IS NOT NULL AND c.file_path != '' THEN 1 ELSE 0 END) AS downloaded_count,
                SUM(CASE WHEN p.is_completed = 1 THEN 1 ELSE 0 END) AS completed_count,
                MAX(CASE WHEN p.last_read_at IS NOT NULL THEN c.chapter_number ELSE NULL END) AS latest_read_chap,
                MAX(p.last_read_at) AS latest_read_time
             FROM series s
             LEFT JOIN chapters c ON s.id = c.series_id
             LEFT JOIN progress p ON c.id = p.chapter_id
             GROUP BY s.id
             ORDER BY COALESCE(s.sort_title, s.title) ASC",
        )?;

        let series_list = stmt
            .query_map([], |row| {
                let is_hidden_int: i64 = row.get(8).unwrap_or(0);
                let chapters_checked_at_str: Option<String> = row.get(10)?;
                let chapters_checked_at = chapters_checked_at_str.and_then(|s| {
                    DateTime::parse_from_rfc3339(&s)
                        .map(|dt| dt.with_timezone(&Utc))
                        .ok()
                });

                let series = Series {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    sort_title: row.get(2)?,
                    cover_path: row.get(3)?,
                    status: row.get(4)?,
                    fetch_url: row.get(5)?,
                    metadata_json: row.get(6)?,
                    reading_mode: row.get(7)?,
                    is_hidden: is_hidden_int != 0,
                    category: row.get(9)?,
                    chapters_checked_at,
                };

                let total_count: i64 = row.get(11).unwrap_or(0);
                let downloaded_count: i64 = row.get(12).unwrap_or(0);
                let completed_count: i64 = row.get(13).unwrap_or(0);
                let latest_read_chap: Option<f64> = row.get(14)?;
                let latest_read_time_str: Option<String> = row.get(15)?;

                let last_read_at = latest_read_time_str.and_then(|s| {
                    DateTime::parse_from_rfc3339(&s)
                        .map(|dt| dt.with_timezone(&Utc))
                        .ok()
                });

                let stats = SeriesStats {
                    total_chapters: total_count as usize,
                    downloaded_chapters: downloaded_count as usize,
                    completed_chapters: completed_count as usize,
                    latest_read_chapter: latest_read_chap,
                    last_read_at,
                };

                Ok(SeriesWithStats { series, stats })
            })?
            .collect::<Result<Vec<SeriesWithStats>, _>>()?;

        Ok(series_list)
    }

    pub fn get_chapters_for_series(&self, series_id: i64) -> Result<Vec<ChapterWithProgress>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT
                c.id, c.series_id, c.chapter_number, c.file_path, c.page_count, c.fetch_url, c.is_bookmarked,
                p.last_page_read, p.is_completed, p.last_read_at, c.title
             FROM chapters c
             LEFT JOIN progress p ON c.id = p.chapter_id
             WHERE c.series_id = ?1
             ORDER BY c.chapter_number ASC, c.file_path ASC",
        )?;

        let chapters = stmt
            .query_map(params![series_id], |row| {
                let is_bookmarked_int: i64 = row.get(6).unwrap_or(0);
                let chapter = Chapter {
                    id: row.get(0)?,
                    series_id: row.get(1)?,
                    chapter_number: row.get(2)?,
                    file_path: row.get(3)?,
                    page_count: row.get(4)?,
                    fetch_url: row.get(5)?,
                    is_bookmarked: is_bookmarked_int != 0,
                    title: row.get(10)?,
                };

                let last_page_read: Option<i64> = row.get(7)?;
                let progress = if let Some(last_page) = last_page_read {
                    let is_completed_int: i64 = row.get(8).unwrap_or(0);
                    let last_read_at_str: Option<String> = row.get(9)?;
                    let last_read_at = last_read_at_str.and_then(|s| {
                        DateTime::parse_from_rfc3339(&s)
                            .map(|dt| dt.with_timezone(&Utc))
                            .ok()
                    });

                    Some(Progress {
                        chapter_id: chapter.id,
                        last_page_read: last_page,
                        is_completed: is_completed_int != 0,
                        last_read_at,
                    })
                } else {
                    None
                };

                Ok(ChapterWithProgress { chapter, progress })
            })?
            .collect::<Result<Vec<ChapterWithProgress>, _>>()?;

        Ok(chapters)
    }

    pub fn upsert_progress(&self, chapter_id: i64, last_page: i64, completed: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();

        // Enforce bounds: progress beyond a known page count is data
        // corruption (e.g. a reader report spanning several chapters).
        let page_count: Option<i64> = conn
            .query_row(
                "SELECT page_count FROM chapters WHERE id = ?1",
                params![chapter_id],
                |row| row.get(0),
            )
            .ok();
        let bounded = match page_count {
            Some(n) if n > 0 => last_page.clamp(0, n),
            _ => last_page.max(0),
        };

        let now_str = Utc::now().to_rfc3339();

        conn.execute(
            "INSERT INTO progress (chapter_id, last_page_read, is_completed, last_read_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chapter_id) DO UPDATE SET
                last_page_read = ?2,
                is_completed = ?3,
                last_read_at = ?4",
            params![chapter_id, bounded, if completed { 1 } else { 0 }, now_str],
        )?;

        Ok(())
    }

    /// Records that a chapter was opened, without touching its completion state.
    ///
    /// Used for plain-text chapters: the editor owns the reading position, so all
    /// Dewey can honestly record is "opened just now" (an in-progress row for an
    /// unread chapter, and never an un-completion of one already finished).
    pub fn mark_chapter_opened(&self, chapter_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now_str = Utc::now().to_rfc3339();

        conn.execute(
            "INSERT INTO progress (chapter_id, last_page_read, is_completed, last_read_at)
             VALUES (?1, 0, 0, ?2)
             ON CONFLICT(chapter_id) DO UPDATE SET last_read_at = ?2",
            params![chapter_id, now_str],
        )?;

        Ok(())
    }

    /// Removes any progress row for the chapter, making it read as unread
    /// (page 0, not completed).
    pub fn delete_progress(&self, chapter_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM progress WHERE chapter_id = ?1",
            params![chapter_id],
        )?;
        Ok(())
    }

    /// Marks all chapters of a series as completed.
    pub fn mark_series_completed(&self, series_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now_str = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO progress (chapter_id, last_page_read, is_completed, last_read_at)
             SELECT id, COALESCE(page_count, 1), 1, ?2
             FROM chapters WHERE series_id = ?1
             ON CONFLICT(chapter_id) DO UPDATE SET
                last_page_read = excluded.last_page_read,
                is_completed = 1,
                last_read_at = ?2",
            params![series_id, now_str],
        )?;
        Ok(())
    }

    /// Marks all chapters of a series as unread (deletes progress records).
    pub fn mark_series_unread(&self, series_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM progress WHERE chapter_id IN (SELECT id FROM chapters WHERE series_id = ?1)",
            params![series_id],
        )?;
        Ok(())
    }

    /// Removes a series and, via FK ON DELETE CASCADE, all of its chapters
    /// and progress records.
    pub fn delete_series(&self, series_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM series WHERE id = ?1", params![series_id])?;
        Ok(())
    }

    /// Removes a single chapter and its progress record.
    pub fn delete_chapter(&self, chapter_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM chapters WHERE id = ?1", params![chapter_id])?;
        Ok(())
    }

    /// Clears the file_path of a chapter (marking it as not downloaded) without removing
    /// the chapter record, reading progress, or bookmarks.
    pub fn clear_chapter_file_path(&self, chapter_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chapters SET file_path = NULL WHERE id = ?1",
            params![chapter_id],
        )?;
        Ok(())
    }

    /// Wipes the on-disk SQLite database so the next open starts fresh.
    /// Also removes the WAL and SHM sidecar files SQLite creates alongside it.
    pub fn reset(path: &Path) -> Result<()> {
        let path_str = path.to_string_lossy().to_string();
        for file in [
            path_str.clone(),
            format!("{}-wal", path_str),
            format!("{}-shm", path_str),
        ] {
            if Path::new(&file).exists() {
                std::fs::remove_file(&file)?;
            }
        }
        Ok(())
    }

    pub fn toggle_completed(&self, chapter_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let current_completed: Option<i64> = conn
            .query_row(
                "SELECT is_completed FROM progress WHERE chapter_id = ?1",
                params![chapter_id],
                |r| r.get(0),
            )
            .ok();

        let new_completed = !matches!(current_completed, Some(1));

        let now_str = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO progress (chapter_id, last_page_read, is_completed, last_read_at)
             VALUES (?1, 0, ?2, ?3)
             ON CONFLICT(chapter_id) DO UPDATE SET
                is_completed = ?2,
                last_read_at = ?3",
            params![chapter_id, if new_completed { 1 } else { 0 }, now_str],
        )?;

        Ok(new_completed)
    }

    pub fn toggle_chapter_bookmark(&self, chapter_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let current: i64 = conn.query_row(
            "SELECT is_bookmarked FROM chapters WHERE id = ?1",
            params![chapter_id],
            |row| row.get(0),
        )?;
        let new_val = if current == 0 { 1 } else { 0 };
        conn.execute(
            "UPDATE chapters SET is_bookmarked = ?1 WHERE id = ?2",
            params![new_val, chapter_id],
        )?;
        Ok(new_val != 0)
    }

    pub fn set_chapter_bookmark(&self, chapter_id: i64, is_bookmarked: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let val = if is_bookmarked { 1 } else { 0 };
        conn.execute(
            "UPDATE chapters SET is_bookmarked = ?1 WHERE id = ?2",
            params![val, chapter_id],
        )?;
        Ok(())
    }

    /// Applies externally recovered reading state to chapters that already
    /// exist.
    ///
    /// Without `replace` each field is unioned into what is stored (a chapter
    /// never goes from completed back to unread, a page position never moves
    /// backwards, timestamps keep the newer value). With `replace` the supplied
    /// values win outright.
    pub fn import_chapter_states(
        &self,
        entries: &[ImportChapterState],
        replace: bool,
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut written = 0;

        {
            let sql = if replace {
                "INSERT INTO progress (chapter_id, last_page_read, is_completed, last_read_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(chapter_id) DO UPDATE SET
                    last_page_read = excluded.last_page_read,
                    is_completed = excluded.is_completed,
                    last_read_at = COALESCE(excluded.last_read_at, progress.last_read_at)"
            } else {
                "INSERT INTO progress (chapter_id, last_page_read, is_completed, last_read_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(chapter_id) DO UPDATE SET
                    last_page_read = MAX(progress.last_page_read, excluded.last_page_read),
                    is_completed = MAX(progress.is_completed, excluded.is_completed),
                    last_read_at = CASE
                        WHEN excluded.last_read_at IS NULL THEN progress.last_read_at
                        WHEN progress.last_read_at IS NULL THEN excluded.last_read_at
                        WHEN excluded.last_read_at > progress.last_read_at THEN excluded.last_read_at
                        ELSE progress.last_read_at
                    END"
            };
            let mut progress_stmt = tx.prepare_cached(sql)?;
            let mut bookmark_stmt =
                tx.prepare_cached("UPDATE chapters SET is_bookmarked = 1 WHERE id = ?1")?;

            for entry in entries {
                let has_progress =
                    entry.completed || entry.last_page_read > 0 || entry.last_read_at.is_some();
                if has_progress {
                    progress_stmt.execute(params![
                        entry.chapter_id,
                        entry.last_page_read.max(0),
                        if entry.completed { 1 } else { 0 },
                        entry.last_read_at
                    ])?;
                    written += 1;
                }
                if entry.bookmarked {
                    bookmark_stmt.execute(params![entry.chapter_id])?;
                }
            }
        }

        tx.commit()?;
        Ok(written)
    }

    pub fn record_chapter_download(
        &self,
        series_id: i64,
        chapter_number: f64,
        file_path: &str,
        page_count: Option<i64>,
        fetch_url: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chapters (series_id, chapter_number, file_path, page_count, fetch_url)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(series_id, chapter_number) DO UPDATE SET
                file_path = ?3,
                page_count = COALESCE(?4, page_count),
                fetch_url = COALESCE(?5, fetch_url)",
            params![series_id, chapter_number, file_path, page_count, fetch_url],
        )?;

        let chapter_id: i64 = conn.query_row(
            "SELECT id FROM chapters WHERE series_id = ?1 AND chapter_number = ?2",
            params![series_id, chapter_number],
            |r| r.get(0),
        )?;

        Ok(chapter_id)
    }

    /// Fast indexed lookup of known chapters for diffing during scans
    /// `(title, chapter_number)` for every titled chapter of a series.
    ///
    /// Lets a scan link an already-downloaded file to its row by title, which is
    /// the only link available for prose chapters: their file names carry the
    /// title, not the number.
    /// Whether any chapter of this series is a text file rather than an archive.
    ///
    /// Suffices to classify a series as prose: a downloaded light novel is all
    /// text, and a comic is not.
    pub fn has_text_chapters(&self, series_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let exists: i64 = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM chapters
                 WHERE series_id = ?1 AND file_path IS NOT NULL
                   AND (file_path LIKE '%.md' OR file_path LIKE '%.txt')
             )",
            params![series_id],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    pub fn get_chapter_titles(&self, series_id: i64) -> Result<Vec<(String, f64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT title, chapter_number FROM chapters
             WHERE series_id = ?1 AND title IS NOT NULL AND trim(title) != ''",
        )?;
        let rows = stmt.query_map(params![series_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        })?;

        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn get_existing_chapters_by_path(&self, series_id: i64) -> Result<ExistingChaptersMap> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chapter_number, file_path, page_count FROM chapters WHERE series_id = ?1 AND file_path IS NOT NULL",
        )?;

        let mut map = HashMap::new();
        let rows = stmt.query_map(params![series_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;

        for row in rows.flatten() {
            map.insert(
                row.2,
                ExistingChapterInfo {
                    id: row.0,
                    chapter_number: row.1,
                    page_count: row.3,
                },
            );
        }

        Ok(map)
    }

    pub fn update_chapter_number(&self, chapter_id: i64, chapter_number: f64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chapters SET chapter_number = ?1 WHERE id = ?2",
            params![chapter_number, chapter_id],
        )?;
        Ok(())
    }

    /// Batch insert or update scanned chapters in a single atomic transaction.
    /// Reduces 1,000 separate disk syncs to 1 single transaction on slow storage.
    pub fn batch_record_chapters(
        &self,
        series_id: i64,
        chapters: &[ChapterScanEntry],
    ) -> Result<usize> {
        if chapters.is_empty() {
            return Ok(0);
        }

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut count = 0;

        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO chapters (series_id, chapter_number, file_path, page_count, fetch_url)
                 VALUES (?1, ?2, ?3, ?4, NULL)
                 ON CONFLICT(series_id, chapter_number) DO UPDATE SET
                    file_path = ?3,
                    page_count = COALESCE(?4, page_count)",
            )?;

            for entry in chapters {
                stmt.execute(params![
                    series_id,
                    entry.chapter_number,
                    entry.file_path,
                    entry.page_count,
                ])?;
                count += 1;
            }
        }

        tx.commit()?;
        Ok(count)
    }

    pub fn batch_insert_placeholder_chapters(
        &self,
        series_id: i64,
        chapters: &[RemoteChapterInfo],
    ) -> Result<usize> {
        if chapters.is_empty() {
            return Ok(0);
        }

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut count = 0;

        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO chapters (series_id, chapter_number, file_path, page_count, fetch_url, title)
                 VALUES (?1, ?2, NULL, NULL, ?3, ?4)
                 ON CONFLICT(series_id, chapter_number) DO UPDATE SET
                    fetch_url = COALESCE(?3, fetch_url),
                    title = COALESCE(?4, title)",
            )?;

            for entry in chapters {
                stmt.execute(params![
                    series_id,
                    entry.chapter_number,
                    entry.fetch_url,
                    entry.title
                ])?;
                count += 1;
            }
        }

        tx.commit()?;
        Ok(count)
    }

    pub fn update_series_fetch_url(&self, series_id: i64, fetch_url: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET fetch_url = ?1 WHERE id = ?2",
            params![fetch_url, series_id],
        )?;
        Ok(())
    }

    pub fn update_series_chapters_checked_at(
        &self,
        series_id: i64,
        checked_at: DateTime<Utc>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET chapters_checked_at = ?1 WHERE id = ?2",
            params![checked_at.to_rfc3339(), series_id],
        )?;
        Ok(())
    }

    pub fn update_chapter_fetch_url(&self, chapter_id: i64, fetch_url: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chapters SET fetch_url = ?1 WHERE id = ?2",
            params![fetch_url, chapter_id],
        )?;
        Ok(())
    }

    pub fn update_series_cover(&self, series_id: i64, cover_path: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET cover_path = ?1 WHERE id = ?2",
            params![cover_path, series_id],
        )?;
        Ok(())
    }

    pub fn get_labrador_providers(&self) -> Result<Option<Vec<String>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT value FROM app_state WHERE key = 'labrador.providers'")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let parsed: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
            Ok(Some(parsed))
        } else {
            Ok(None)
        }
    }

    pub fn set_labrador_providers(&self, providers: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let raw = serde_json::to_string(providers)?;
        conn.execute(
            "INSERT INTO app_state (key, value) VALUES ('labrador.providers', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![raw],
        )?;
        Ok(())
    }

    pub fn update_series_reading_mode(&self, series_id: i64, reading_mode: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET reading_mode = ?1 WHERE id = ?2",
            params![reading_mode, series_id],
        )?;
        Ok(())
    }

    pub fn update_series_hidden(&self, series_id: i64, is_hidden: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET is_hidden = ?1 WHERE id = ?2",
            params![if is_hidden { 1 } else { 0 }, series_id],
        )?;
        Ok(())
    }

    pub fn update_series_category(&self, series_id: i64, category: Option<&str>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET category = ?1 WHERE id = ?2",
            params![category, series_id],
        )?;
        Ok(())
    }

    pub fn get_all_categories(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT category FROM series WHERE category IS NOT NULL AND category != '' ORDER BY category ASC",
        )?;
        let categories = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(categories)
    }

    pub fn rename_series_directory(
        &self,
        series_id: i64,
        old_dir: &Path,
        new_dir: &Path,
        is_hidden: bool,
    ) -> Result<()> {
        self.rename_series_directory_with_category(series_id, old_dir, new_dir, is_hidden, None)
    }

    pub fn rename_series_directory_with_category(
        &self,
        series_id: i64,
        old_dir: &Path,
        new_dir: &Path,
        is_hidden: bool,
        new_category: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let old_dir_str = old_dir.to_string_lossy().to_string();
        let new_dir_str = new_dir.to_string_lossy().to_string();

        // 1. Update series cover_path if it begins with old_dir_str
        let existing_cover: Option<String> = conn
            .query_row(
                "SELECT cover_path FROM series WHERE id = ?1",
                params![series_id],
                |r| r.get(0),
            )
            .ok()
            .flatten();

        if let Some(cover) = existing_cover {
            if cover.starts_with(&old_dir_str) {
                let updated_cover = cover.replacen(&old_dir_str, &new_dir_str, 1);
                let _ = conn.execute(
                    "UPDATE series SET cover_path = ?1 WHERE id = ?2",
                    params![updated_cover, series_id],
                );
            }
        }

        // 2. Update all chapter file_paths for this series that begin with old_dir_str
        let mut stmt = conn.prepare("SELECT id, file_path FROM chapters WHERE series_id = ?1")?;
        let rows = stmt
            .query_map(params![series_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        for (ch_id, file_path_opt) in rows {
            if let Some(fp) = file_path_opt {
                if fp.starts_with(&old_dir_str) {
                    let updated_fp = fp.replacen(&old_dir_str, &new_dir_str, 1);
                    let _ = conn.execute(
                        "UPDATE chapters SET file_path = ?1 WHERE id = ?2",
                        params![updated_fp, ch_id],
                    );
                }
            }
        }

        // 3. Update is_hidden flag and optionally category
        if let Some(cat) = new_category {
            conn.execute(
                "UPDATE series SET is_hidden = ?1, category = ?2 WHERE id = ?3",
                params![if is_hidden { 1 } else { 0 }, cat, series_id],
            )?;
        } else {
            conn.execute(
                "UPDATE series SET is_hidden = ?1 WHERE id = ?2",
                params![if is_hidden { 1 } else { 0 }, series_id],
            )?;
        }

        Ok(())
    }

    pub fn insert_or_get_series(&self, title: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        self.insert_or_get_series_inner(&conn, title, None, false, None)
    }

    pub fn insert_or_get_series_with_cover(
        &self,
        title: &str,
        cover_path: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        self.insert_or_get_series_inner(&conn, title, cover_path, false, None)
    }

    pub fn insert_or_get_series_with_cover_and_hidden(
        &self,
        title: &str,
        cover_path: Option<&str>,
        is_hidden: bool,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        self.insert_or_get_series_inner(&conn, title, cover_path, is_hidden, None)
    }

    pub fn insert_or_get_series_full(
        &self,
        title: &str,
        cover_path: Option<&str>,
        is_hidden: bool,
        category: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        self.insert_or_get_series_inner(&conn, title, cover_path, is_hidden, category)
    }

    fn insert_or_get_series_inner(
        &self,
        conn: &Connection,
        title: &str,
        cover_path: Option<&str>,
        is_hidden: bool,
        category: Option<&str>,
    ) -> Result<i64> {
        // A series is identified by its title *and* by what kind of shelf it sits
        // on: the same story may be in the library twice, once as a manhwa and once
        // as a light novel, so one must not block the other. Two comics with the
        // same title stay one series, even if they were filed under different
        // sub-shelves.
        let wanted = media_kind(category);
        let existing: Option<(i64, Option<String>, Option<String>, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT s.id, s.cover_path, s.category,
                        (SELECT COUNT(*) FROM chapters c WHERE c.series_id = s.id)
                   FROM series s
                  WHERE s.title = ?1
                  ORDER BY (s.category IS NULL) ASC, s.id ASC",
            )?;
            let rows: Vec<(i64, Option<String>, Option<String>, i64)> = stmt
                .query_map(params![title], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .filter_map(Result::ok)
                .collect();
            let exact = rows
                .into_iter()
                .find(|(_, _, existing_cat, _)| media_kind(existing_cat.as_deref()) == wanted);

            if exact.is_some() {
                exact
            } else {
                // Fall back to normalized-title matching on the same shelf so
                // filesystem-sanitized directory names (e.g. `Foo_ Bar` scanned
                // as `Foo  Bar`) resolve to the canonical title (`Foo: Bar`).
                let wanted_norm = normalize_title(title);
                if wanted_norm.is_empty() {
                    None
                } else {
                    struct SeriesCandidate {
                        id: i64,
                        title: String,
                        cover_path: Option<String>,
                        category: Option<String>,
                        chapter_count: i64,
                    }

                    let mut norm_stmt = conn.prepare(
                        "SELECT s.id, s.title, s.cover_path, s.category,
                                (SELECT COUNT(*) FROM chapters c WHERE c.series_id = s.id)
                           FROM series s
                          ORDER BY (s.category IS NULL) ASC, s.id ASC",
                    )?;
                    let all_rows: Vec<SeriesCandidate> = norm_stmt
                        .query_map([], |r| {
                            Ok(SeriesCandidate {
                                id: r.get(0)?,
                                title: r.get(1)?,
                                cover_path: r.get(2)?,
                                category: r.get(3)?,
                                chapter_count: r.get(4)?,
                            })
                        })?
                        .filter_map(Result::ok)
                        .collect();
                    all_rows.into_iter().find_map(|row| {
                        (media_kind(row.category.as_deref()) == wanted
                            && normalize_title(&row.title) == wanted_norm)
                            .then_some((row.id, row.cover_path, row.category, row.chapter_count))
                    })
                }
            }
        };

        if let Some((id, existing_cover, existing_cat, chapter_count)) = existing {
            if existing_cover.is_none() && cover_path.is_some() {
                let _ = conn.execute(
                    "UPDATE series SET cover_path = ?1 WHERE id = ?2",
                    params![cover_path, id],
                );
            }
            if existing_cat.is_none() && category.is_some() && chapter_count == 0 {
                let _ = conn.execute(
                    "UPDATE series SET category = ?1 WHERE id = ?2",
                    params![category, id],
                );
            }
            if is_hidden {
                let _ = conn.execute("UPDATE series SET is_hidden = 1 WHERE id = ?1", params![id]);
            }
            Ok(id)
        } else {
            conn.execute(
                "INSERT INTO series (title, sort_title, status, cover_path, is_hidden, category) VALUES (?1, ?1, 'Ongoing', ?2, ?3, ?4)",
                params![title, cover_path, if is_hidden { 1 } else { 0 }, category],
            )?;
            Ok(conn.last_insert_rowid())
        }
    }

    /// Inserts a series row directly without deduplicating by normalized title,
    /// used in tests that exercise legacy databases containing duplicate rows.
    #[cfg(test)]
    pub fn insert_raw_series_for_test(&self, title: &str, category: Option<&str>) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO series (title, sort_title, status, is_hidden, category) VALUES (?1, ?1, 'Ongoing', 0, ?2)",
            params![title, category],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn seed_sample_data_if_empty(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM series", [], |r| r.get(0))?;

        if count == 0 {
            let series_id = self.insert_or_get_series_inner(
                &conn,
                "Solo Leveling",
                None,
                false,
                Some("Manhwa/Action"),
            )?;
            conn.execute(
                "UPDATE series SET
                    sort_title = 'Solo Leveling',
                    status = 'Completed',
                    fetch_url = 'https://example.com/manga/solo-leveling',
                    metadata_json = '{\"author\": \"Chugong\", \"artist\": \"DUBU\", \"genre\": [\"Action\", \"Fantasy\", \"Supernatural\"]}'
                 WHERE id = ?1",
                params![series_id],
            )?;

            for chap in 100..=108 {
                let chap_num = chap as f64;
                let file_path = if chap == 100 || chap == 101 {
                    Some(format!("/tmp/manga/solo_leveling_c{:03}.cbz", chap))
                } else {
                    None
                };
                let page_count = if file_path.is_some() { Some(48) } else { None };
                let fetch_url = if chap > 101 {
                    Some(format!(
                        "https://example.com/manga/solo-leveling/chapter-{}",
                        chap
                    ))
                } else {
                    None
                };

                conn.execute(
                    "INSERT INTO chapters (series_id, chapter_number, file_path, page_count, fetch_url)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![series_id, chap_num, file_path, page_count, fetch_url],
                )?;
            }

            let s2_id = self.insert_or_get_series_inner(
                &conn,
                "Chainsaw Man",
                None,
                false,
                Some("Manga/Action"),
            )?;
            conn.execute(
                "UPDATE series SET
                    sort_title = 'Chainsaw Man',
                    status = 'Ongoing',
                    fetch_url = NULL,
                    metadata_json = '{\"author\": \"Tatsuki Fujimoto\", \"genre\": [\"Action\", \"Horror\", \"Comedy\"]}'
                 WHERE id = ?1",
                params![s2_id],
            )?;

            for chap in 1..=6 {
                let chap_num = chap as f64;
                conn.execute(
                    "INSERT INTO chapters (series_id, chapter_number, file_path, page_count, fetch_url)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![s2_id, chap_num, None::<String>, None::<i64>, None::<String>],
                )?;
            }
        }

        Ok(())
    }

    pub fn update_series_status(&self, series_id: i64, status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET status = ?1 WHERE id = ?2",
            params![status, series_id],
        )?;
        Ok(())
    }

    pub fn update_series_title(&self, series_id: i64, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET title = ?1, sort_title = ?1 WHERE id = ?2",
            params![title, series_id],
        )?;
        Ok(())
    }

    pub fn update_series_metadata(&self, series_id: i64, metadata_json: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE series SET metadata_json = ?1 WHERE id = ?2",
            params![metadata_json, series_id],
        )?;
        Ok(())
    }

    /// Retrieves chapter ID and reading progress for a given file path if present
    pub fn get_progress_for_file(&self, file_path: &Path) -> Result<Option<(i64, Progress)>> {
        let conn = self.conn.lock().unwrap();
        let path_str = file_path.to_string_lossy();
        let mut stmt = conn.prepare(
            "SELECT c.id, p.last_page_read, p.is_completed, p.last_read_at
             FROM chapters c
             LEFT JOIN progress p ON c.id = p.chapter_id
             WHERE c.file_path = ?1",
        )?;

        let result = stmt
            .query_row(params![path_str.as_ref()], |row| {
                let chapter_id: i64 = row.get(0)?;
                let last_page: Option<i64> = row.get(1)?;
                let is_completed_int: Option<i64> = row.get(2)?;
                let last_read_at_str: Option<String> = row.get(3)?;

                let last_read_at = last_read_at_str.and_then(|s| {
                    DateTime::parse_from_rfc3339(&s)
                        .map(|dt| dt.with_timezone(&Utc))
                        .ok()
                });

                let progress = Progress {
                    chapter_id,
                    last_page_read: last_page.unwrap_or(0),
                    is_completed: is_completed_int.unwrap_or(0) != 0,
                    last_read_at,
                };

                Ok((chapter_id, progress))
            })
            .ok();

        Ok(result)
    }

    /// Gets or creates a chapter record for a standalone file path
    pub fn get_or_create_chapter_for_file(&self, file_path: &Path) -> Result<i64> {
        if let Ok(Some((chapter_id, _))) = self.get_progress_for_file(file_path) {
            return Ok(chapter_id);
        }

        let series_title = file_path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().replace('_', " "))
            .unwrap_or_else(|| "Unknown Series".to_string());

        let chapter_number =
            crate::scanner::LibraryScanner::parse_chapter_number(file_path).unwrap_or(1.0);
        let page_count = crate::scanner::LibraryScanner::detect_page_count(file_path);

        let series_id = self.insert_or_get_series(&series_title)?;
        let path_str = file_path.to_string_lossy().to_string();

        self.record_chapter_download(series_id, chapter_number, &path_str, page_count, None)
    }

    /// Applies the reader's reported progress for one chapter file: resolves
    /// the chapter record (creating one if the library hasn't scanned it yet),
    /// persists the clamped progress, and returns its chapter id.
    pub fn apply_chapter_progress(
        &self,
        file_path: &Path,
        last_page: i64,
        completed: bool,
    ) -> Result<i64> {
        let chapter_id = match self.get_progress_for_file(file_path)? {
            Some((id, _)) => id,
            None => self.get_or_create_chapter_for_file(file_path)?,
        };
        self.upsert_progress(chapter_id, last_page, completed)?;
        Ok(chapter_id)
    }

    pub fn get_series_id_for_chapter(&self, chapter_id: i64) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        let sid = conn
            .query_row(
                "SELECT series_id FROM chapters WHERE id = ?1",
                params![chapter_id],
                |r| r.get(0),
            )
            .ok();
        Ok(sid)
    }

    pub fn get_series_reading_mode_for_chapter(&self, chapter_id: i64) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let mode: Option<String> = conn
            .query_row(
                "SELECT s.reading_mode FROM series s JOIN chapters c ON s.id = c.series_id WHERE c.id = ?1",
                params![chapter_id],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        Ok(mode.unwrap_or_else(|| "webtoon".to_string()))
    }

    pub fn get_series_title_for_chapter(&self, chapter_id: i64) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let title: Option<String> = conn
            .query_row(
                "SELECT s.title FROM series s JOIN chapters c ON s.id = c.series_id WHERE c.id = ?1",
                params![chapter_id],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        Ok(title.unwrap_or_else(|| "Unknown Series".to_string()))
    }

    pub fn get_recent_read_history(&self, limit: usize) -> Result<Vec<RecentReadRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT s.title, c.chapter_number, COALESCE(c.file_path, ''), p.last_page_read, p.last_read_at
             FROM progress p
             JOIN chapters c ON p.chapter_id = c.id
             JOIN series s ON c.series_id = s.id
             WHERE p.last_read_at IS NOT NULL
             ORDER BY p.last_read_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(RecentReadRecord {
                series_title: row.get(0)?,
                chapter_number: row.get(1)?,
                file_path: row.get(2)?,
                last_page_read: row.get(3)?,
                last_read_at: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opening a text chapter records "opened now" without forcing completion.
    #[test]
    fn mark_chapter_opened_sets_reading_without_completing() {
        let db = Database::in_memory().unwrap();
        db.seed_sample_data_if_empty().unwrap();
        let series_id = db.get_all_series().unwrap()[0].series.id;
        let chapter_id = db.get_chapters_for_series(series_id).unwrap()[0].chapter.id;

        db.mark_chapter_opened(chapter_id).unwrap();

        let chapters = db.get_chapters_for_series(series_id).unwrap();
        let chapter = chapters
            .iter()
            .find(|c| c.chapter.id == chapter_id)
            .unwrap();
        let progress = chapter.progress.as_ref().expect("progress row");
        assert!(!progress.is_completed, "opening must not mark it read");
        assert!(
            progress.last_read_at.is_some(),
            "open should be timestamped"
        );
    }

    /// Re-opening a finished chapter must not un-complete it.
    #[test]
    fn mark_chapter_opened_never_uncompletes() {
        let db = Database::in_memory().unwrap();
        db.seed_sample_data_if_empty().unwrap();
        let series_id = db.get_all_series().unwrap()[0].series.id;
        let chapter_id = db.get_chapters_for_series(series_id).unwrap()[0].chapter.id;

        db.upsert_progress(chapter_id, 5, true).unwrap();
        db.mark_chapter_opened(chapter_id).unwrap();

        let chapters = db.get_chapters_for_series(series_id).unwrap();
        let progress = chapters
            .iter()
            .find(|c| c.chapter.id == chapter_id)
            .unwrap()
            .progress
            .as_ref()
            .expect("progress row");
        assert!(progress.is_completed, "completion must survive a re-open");
        assert_eq!(
            progress.last_page_read, 5,
            "page progress must be preserved"
        );
    }

    #[test]
    fn test_in_memory_db_and_schema() {
        let db = Database::in_memory().unwrap();
        db.seed_sample_data_if_empty().unwrap();

        let series = db.get_all_series().unwrap();
        assert_eq!(series.len(), 2);

        let solo = series
            .iter()
            .find(|s| s.series.title == "Solo Leveling")
            .unwrap();
        assert_eq!(solo.stats.total_chapters, 9);
        assert_eq!(solo.stats.downloaded_chapters, 2);
        assert_eq!(
            solo.series.fetch_url,
            Some("https://example.com/manga/solo-leveling".to_string())
        );

        let chapters = db.get_chapters_for_series(solo.series.id).unwrap();
        assert_eq!(chapters.len(), 9);

        // Update progress
        let first_chap_id = chapters[0].chapter.id;
        db.upsert_progress(first_chap_id, 25, false).unwrap();

        let updated_chapters = db.get_chapters_for_series(solo.series.id).unwrap();
        let prog = updated_chapters[0].progress.as_ref().unwrap();
        assert_eq!(prog.last_page_read, 25);
        assert!(!prog.is_completed);

        // Toggle completed
        let is_completed = db.toggle_completed(first_chap_id).unwrap();
        assert!(is_completed);

        let reloaded_series = db.get_all_series().unwrap();
        let solo_updated = reloaded_series
            .iter()
            .find(|s| s.series.title == "Solo Leveling")
            .unwrap();
        assert_eq!(solo_updated.stats.completed_chapters, 1);

        // Test updating fetch url on series & chapter
        db.update_series_fetch_url(solo.series.id, "https://solo.example.com")
            .unwrap();
        db.update_chapter_fetch_url(first_chap_id, "https://solo.example.com/c100")
            .unwrap();

        let reloaded_series2 = db.get_all_series().unwrap();
        let solo_updated2 = reloaded_series2
            .iter()
            .find(|s| s.series.title == "Solo Leveling")
            .unwrap();
        assert_eq!(
            solo_updated2.series.fetch_url,
            Some("https://solo.example.com".to_string())
        );

        // Test updating reading mode
        assert_eq!(solo.series.reading_mode(), "webtoon");
        db.update_series_reading_mode(solo.series.id, "manga")
            .unwrap();

        let reloaded_series3 = db.get_all_series().unwrap();
        let solo_updated3 = reloaded_series3
            .iter()
            .find(|s| s.series.title == "Solo Leveling")
            .unwrap();
        assert_eq!(solo_updated3.series.reading_mode(), "manga");
    }

    #[test]
    fn test_file_progress_lookup_and_update() {
        let db = Database::in_memory().unwrap();
        let test_file = Path::new("/storage/manga/test_ch01.cbz");

        // First lookup on unregistered file -> returns None
        assert!(db.get_progress_for_file(test_file).unwrap().is_none());

        // Register chapter
        let chapter_id = db.get_or_create_chapter_for_file(test_file).unwrap();

        // Check progress before reading -> page 0, not completed
        let (id, prog) = db.get_progress_for_file(test_file).unwrap().unwrap();
        assert_eq!(id, chapter_id);
        assert_eq!(prog.last_page_read, 0);
        assert!(!prog.is_completed);

        // Update progress (e.g. read up to page 35)
        db.upsert_progress(chapter_id, 35, false).unwrap();

        // Query again -> returns page 35
        let (_, prog2) = db.get_progress_for_file(test_file).unwrap().unwrap();
        assert_eq!(prog2.last_page_read, 35);
        assert!(!prog2.is_completed);
    }

    #[test]
    fn test_progress_bounds_are_enforced() {
        let db = Database::in_memory().unwrap();
        let series_id = db.insert_or_get_series("Bounds Test").unwrap();
        db.record_chapter_download(series_id, 1.0, "/manga/c01.cbz", Some(15), None)
            .unwrap();
        let chapter_id = db
            .get_chapters_for_series(series_id)
            .unwrap()
            .remove(0)
            .chapter
            .id;

        // Absurd payload (global page across chapters) -> clamped to page count
        db.upsert_progress(chapter_id, 1446, false).unwrap();
        let (_, prog) = db
            .get_progress_for_file(Path::new("/manga/c01.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog.last_page_read, 15);

        // Negative -> clamped to 0
        db.upsert_progress(chapter_id, -5, false).unwrap();
        let (_, prog) = db
            .get_progress_for_file(Path::new("/manga/c01.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog.last_page_read, 0);

        // In-range value passes through untouched
        db.upsert_progress(chapter_id, 7, false).unwrap();
        let (_, prog) = db
            .get_progress_for_file(Path::new("/manga/c01.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog.last_page_read, 7);

        // Mark unread: progress row deleted -> reads as page 0, uncompleted
        db.delete_progress(chapter_id).unwrap();
        let (_, prog) = db
            .get_progress_for_file(Path::new("/manga/c01.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog.last_page_read, 0);
        assert!(!prog.is_completed);
    }

    #[test]
    fn test_init_schema_repairs_out_of_bounds_progress() {
        let db = Database::in_memory().unwrap();
        let series_id = db.insert_or_get_series("Repair Test").unwrap();
        db.record_chapter_download(series_id, 1.0, "/manga/r01.cbz", Some(15), None)
            .unwrap();
        let chapter_id = db
            .get_chapters_for_series(series_id)
            .unwrap()
            .remove(0)
            .chapter
            .id;

        // Simulate the corrupted row the old global-page payload produced.
        db.upsert_progress(chapter_id, 0, false).unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE progress SET last_page_read = 1446 WHERE chapter_id = ?1",
            params![chapter_id],
        )
        .unwrap();
        drop(conn);

        // Re-running schema init (as on next launch) clamps it.
        db.init_schema().unwrap();
        let (_, prog) = db
            .get_progress_for_file(Path::new("/manga/r01.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog.last_page_read, 15);
    }

    #[test]
    fn test_apply_chapter_progress() {
        let db = Database::in_memory().unwrap();
        db.seed_sample_data_if_empty().unwrap();

        // Known seeded chapter (page_count 48): large page is clamped.
        db.apply_chapter_progress(Path::new("/tmp/manga/solo_leveling_c100.cbz"), 500, false)
            .unwrap();
        let (_, prog) = db
            .get_progress_for_file(Path::new("/tmp/manga/solo_leveling_c100.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog.last_page_read, 48);
        assert!(!prog.is_completed);

        // Unknown path: chapter (and series) are created and progress set.
        let id = db
            .apply_chapter_progress(Path::new("/tmp/manga/never_seen.cbz"), 5, true)
            .unwrap();
        assert!(id > 0);
        let (_, prog2) = db
            .get_progress_for_file(Path::new("/tmp/manga/never_seen.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(prog2.last_page_read, 5);
        assert!(prog2.is_completed);
        let _ = id;
    }

    #[test]
    fn test_delete_series_cascades() {
        let db = Database::in_memory().unwrap();
        db.seed_sample_data_if_empty().unwrap();

        let series = db.get_all_series().unwrap();
        let solo = series
            .iter()
            .find(|s| s.series.title == "Solo Leveling")
            .unwrap();

        db.delete_series(solo.series.id).unwrap();

        let after = db.get_all_series().unwrap();
        assert_eq!(after.len(), 1);
        assert!(db
            .get_chapters_for_series(solo.series.id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_reset_removes_db_and_sidecar_files() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("dewey_reset_test_{}.db", std::process::id()));
        let path_str = path.to_string_lossy().to_string();
        std::fs::write(&path, b"fake").unwrap();
        std::fs::write(format!("{}-wal", path_str), b"wal").unwrap();
        std::fs::write(format!("{}-shm", path_str), b"shm").unwrap();

        Database::reset(&path).unwrap();

        assert!(!path.exists());
        assert!(!Path::new(&format!("{}-wal", path_str)).exists());
        assert!(!Path::new(&format!("{}-shm", path_str)).exists());
    }

    #[test]
    fn test_batch_record_chapters_and_diff() {
        let db = Database::in_memory().unwrap();
        let series_id = db.insert_or_get_series("Diff Test Series").unwrap();

        let entries = vec![
            ChapterScanEntry {
                chapter_number: 1.0,
                file_path: "/manga/ch01.cbz".to_string(),
                page_count: Some(45),
            },
            ChapterScanEntry {
                chapter_number: 2.0,
                file_path: "/manga/ch02.cbz".to_string(),
                page_count: Some(50),
            },
        ];

        let recorded = db.batch_record_chapters(series_id, &entries).unwrap();
        assert_eq!(recorded, 2);

        let map = db.get_existing_chapters_by_path(series_id).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("/manga/ch01.cbz").unwrap().page_count, Some(45));
    }

    #[test]
    fn test_database_open_with_profile() {
        let dir = std::env::temp_dir();
        let path_fast = dir.join(format!("dewey_test_fast_{}.db", std::process::id()));
        let path_usb = dir.join(format!("dewey_test_usb_{}.db", std::process::id()));

        let _db_fast =
            Database::open_with_profile(&path_fast, crate::config::StorageProfile::Fast).unwrap();
        let _db_usb =
            Database::open_with_profile(&path_usb, crate::config::StorageProfile::Usb).unwrap();

        assert!(path_fast.exists());
        assert!(path_usb.exists());

        let _ = Database::reset(&path_fast);
        let _ = Database::reset(&path_usb);
    }

    #[test]
    fn test_update_series_hidden_and_rename_directory() {
        let db = Database::in_memory().unwrap();
        let series_id = db
            .insert_or_get_series_with_cover_and_hidden(
                "Solo Leveling",
                Some("/manga/Solo/cover.jpg"),
                false,
            )
            .unwrap();

        db.record_chapter_download(series_id, 1.0, "/manga/Solo/c001.cbz", Some(20), None)
            .unwrap();

        let series = db.get_all_series().unwrap();
        assert!(!series[0].series.is_hidden);

        // Test update_series_hidden
        db.update_series_hidden(series_id, true).unwrap();
        let series = db.get_all_series().unwrap();
        assert!(series[0].series.is_hidden);

        // Test rename_series_directory
        db.rename_series_directory(
            series_id,
            Path::new("/manga/Solo"),
            Path::new("/manga/.Solo"),
            true,
        )
        .unwrap();

        let series = db.get_all_series().unwrap();
        assert_eq!(
            series[0].series.cover_path.as_deref(),
            Some("/manga/.Solo/cover.jpg")
        );
        assert!(series[0].series.is_hidden);

        let chapters = db.get_chapters_for_series(series_id).unwrap();
        assert_eq!(
            chapters[0].chapter.file_path.as_deref(),
            Some("/manga/.Solo/c001.cbz")
        );
    }

    #[test]
    fn test_hidden_folder_defaults_and_manual_hidden_persists_across_scans() {
        let db = Database::in_memory().unwrap();

        // 1. Series in hidden folder defaults to is_hidden = true
        let hidden_id = db
            .insert_or_get_series_with_cover_and_hidden("Hidden Series", None, true)
            .unwrap();
        let series = db.get_all_series().unwrap();
        assert!(
            series
                .iter()
                .find(|s| s.series.id == hidden_id)
                .unwrap()
                .series
                .is_hidden
        );

        // 2. Series in normal folder defaults to is_hidden = false
        let normal_id = db
            .insert_or_get_series_with_cover_and_hidden("Normal Series", None, false)
            .unwrap();
        let series = db.get_all_series().unwrap();
        assert!(
            !series
                .iter()
                .find(|s| s.series.id == normal_id)
                .unwrap()
                .series
                .is_hidden
        );

        // 3. User manually marks Normal Series as hidden in Dewey
        db.update_series_hidden(normal_id, true).unwrap();
        let series = db.get_all_series().unwrap();
        assert!(
            series
                .iter()
                .find(|s| s.series.id == normal_id)
                .unwrap()
                .series
                .is_hidden
        );

        // 4. Scanner rescans normal folder (is_hidden = false). The series MUST stay hidden!
        db.insert_or_get_series_with_cover_and_hidden("Normal Series", None, false)
            .unwrap();
        let series = db.get_all_series().unwrap();
        assert!(
            series
                .iter()
                .find(|s| s.series.id == normal_id)
                .unwrap()
                .series
                .is_hidden
        );

        // 5. If folder is later moved to a hidden folder (is_hidden = true), it remains/defaults to hidden
        db.insert_or_get_series_with_cover_and_hidden("Normal Series", None, true)
            .unwrap();
        let series = db.get_all_series().unwrap();
        assert!(
            series
                .iter()
                .find(|s| s.series.id == normal_id)
                .unwrap()
                .series
                .is_hidden
        );
    }

    #[test]
    fn import_from_prose_provider_keeps_every_chapter_title() {
        let db = Database::in_memory().unwrap();
        let s_id = db.insert_or_get_series("Mushoku Tensei").unwrap();

        // A prose provider that reports one number for the whole volume.
        let items = vec![
            crate::runner::labrador::LabradorChapterItem {
                id: "chapter-1".into(),
                series_id: None,
                title: "Volume 1 Prologue".into(),
                url: "https://novelping.example/chapter-1".into(),
                number: Some(1.0),
                index: 0,
                original_label: None,
            },
            crate::runner::labrador::LabradorChapterItem {
                id: "chapter-2".into(),
                series_id: None,
                title: "Volume 1  1 — Could This Be Another World?".into(),
                url: "https://novelping.example/chapter-2".into(),
                number: Some(1.0),
                index: 1,
                original_label: None,
            },
            crate::runner::labrador::LabradorChapterItem {
                id: "chapter-3".into(),
                series_id: None,
                title: "Volume 1  2 — Expressionless Maid".into(),
                url: "https://novelping.example/chapter-3".into(),
                number: Some(1.0),
                index: 2,
                original_label: None,
            },
        ];

        let rows = crate::runner::labrador::remote_chapters(&items);
        db.batch_insert_placeholder_chapters(s_id, &rows).unwrap();

        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert_eq!(chapters.len(), 3, "every chapter must get its own row");
        let titles: Vec<&str> = chapters
            .iter()
            .map(|c| c.chapter.title.as_deref().unwrap_or(""))
            .collect();
        assert!(titles.contains(&"Volume 1 Prologue"));
        assert!(titles.contains(&"Volume 1  1 — Could This Be Another World?"));
        assert!(titles.contains(&"Volume 1  2 — Expressionless Maid"));
    }

    #[test]
    fn test_placeholder_chapters_and_scan_resolution() {
        let db = Database::in_memory().unwrap();
        let s_id = db.insert_or_get_series("Test Series").unwrap();

        // 1. Insert remote placeholder chapters (not downloaded yet)
        let placeholders = vec![
            RemoteChapterInfo {
                chapter_number: 1.0,
                title: Some("Chapter 1".to_string()),
                fetch_url: Some("https://example.com/c1".to_string()),
            },
            RemoteChapterInfo {
                chapter_number: 2.0,
                title: Some("Chapter 2".to_string()),
                fetch_url: Some("https://example.com/c2".to_string()),
            },
        ];
        let inserted = db
            .batch_insert_placeholder_chapters(s_id, &placeholders)
            .unwrap();
        assert_eq!(inserted, 2);

        // 2. Query chapters: both exist, but neither is downloaded
        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert_eq!(chapters.len(), 2);
        assert!(!chapters[0].is_downloaded());
        assert_eq!(
            chapters[0].chapter.fetch_url.as_deref(),
            Some("https://example.com/c1")
        );
        assert!(!chapters[1].is_downloaded());
        assert_eq!(
            chapters[1].chapter.fetch_url.as_deref(),
            Some("https://example.com/c2")
        );

        // 3. Local scan records Chapter 1 .cbz
        let scan_entries = vec![crate::db::ChapterScanEntry {
            chapter_number: 1.0,
            file_path: "/tmp/ch1.cbz".to_string(),
            page_count: Some(20),
        }];
        db.batch_record_chapters(s_id, &scan_entries).unwrap();

        // 4. Chapter 1 is now marked with file_path and page_count, while keeping its fetch_url!
        let updated = db.get_chapters_for_series(s_id).unwrap();
        assert_eq!(
            updated[0].chapter.file_path.as_deref(),
            Some("/tmp/ch1.cbz")
        );
        assert_eq!(updated[0].chapter.page_count, Some(20));
        assert_eq!(
            updated[0].chapter.fetch_url.as_deref(),
            Some("https://example.com/c1")
        );
        assert!(updated[0].chapter.file_path.is_some());
        assert_eq!(updated[1].chapter.file_path, None);
    }

    #[test]
    fn test_chapter_bookmarking() {
        let db = Database::in_memory().unwrap();
        let s_id = db.insert_or_get_series("Bookmark Test Series").unwrap();

        let scan_entries = vec![
            crate::db::ChapterScanEntry {
                chapter_number: 1.0,
                file_path: "/tmp/ch1.cbz".to_string(),
                page_count: Some(20),
            },
            crate::db::ChapterScanEntry {
                chapter_number: 2.0,
                file_path: "/tmp/ch2.cbz".to_string(),
                page_count: Some(25),
            },
        ];
        db.batch_record_chapters(s_id, &scan_entries).unwrap();

        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert_eq!(chapters.len(), 2);
        assert!(!chapters[0].chapter.is_bookmarked);
        assert!(!chapters[1].chapter.is_bookmarked);

        // Toggle bookmark for chapter 1
        let bookmarked = db.toggle_chapter_bookmark(chapters[0].chapter.id).unwrap();
        assert!(bookmarked);

        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert!(chapters[0].chapter.is_bookmarked);
        assert!(!chapters[1].chapter.is_bookmarked);

        // Toggle off
        let bookmarked = db.toggle_chapter_bookmark(chapters[0].chapter.id).unwrap();
        assert!(!bookmarked);

        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert!(!chapters[0].chapter.is_bookmarked);

        // Explicit set
        db.set_chapter_bookmark(chapters[1].chapter.id, true)
            .unwrap();
        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert!(chapters[1].chapter.is_bookmarked);

        // Re-scanning should NOT wipe bookmark
        db.batch_record_chapters(s_id, &scan_entries).unwrap();
        let chapters = db.get_chapters_for_series(s_id).unwrap();
        assert!(chapters[1].chapter.is_bookmarked);
    }

    #[test]
    fn test_same_title_lives_on_different_shelves() {
        let db = Database::in_memory().unwrap();

        let manhwa = db
            .insert_or_get_series_full("Shadow Slave", None, false, Some("Manhwa"))
            .unwrap();
        let novel = db
            .insert_or_get_series_full("Shadow Slave", None, false, Some("Light Novel"))
            .unwrap();

        assert_ne!(
            manhwa, novel,
            "a manhwa and a light novel with the same title must be separate series"
        );

        // Adding the same title to the same shelf stays idempotent.
        let manhwa_again = db
            .insert_or_get_series_full("Shadow Slave", None, false, Some("Manhwa"))
            .unwrap();
        assert_eq!(manhwa_again, manhwa);
    }

    #[test]
    fn test_sanitized_folder_title_matches_canonical_series_on_same_shelf() {
        let db = Database::in_memory().unwrap();

        let canonical = db
            .insert_or_get_series_full(
                "10,000x Rebate System: Every Return Makes Me Stronger",
                None,
                false,
                Some("Light Novel"),
            )
            .unwrap();

        // When `:` is sanitized to `_` on disk and the scanner replaces `_` with ` `,
        // the resulting double-spaced title must resolve to the existing Light Novel.
        let scanned = db
            .insert_or_get_series_full(
                "10,000x Rebate System  Every Return Makes Me Stronger",
                None,
                false,
                Some("Light Novel"),
            )
            .unwrap();
        assert_eq!(scanned, canonical);

        // A comic with the sanitized title still stays separate (different MediaKind).
        let comic = db
            .insert_or_get_series_full(
                "10,000x Rebate System  Every Return Makes Me Stronger",
                None,
                false,
                Some("Manhwa"),
            )
            .unwrap();
        assert_ne!(comic, canonical);
    }

    #[test]
    fn test_unshelved_series_is_adopted_while_empty() {
        let db = Database::in_memory().unwrap();

        let unshelved = db.insert_or_get_series("Dandadan").unwrap();
        let shelved = db
            .insert_or_get_series_full("Dandadan", None, false, Some("Manga"))
            .unwrap();

        assert_eq!(
            shelved, unshelved,
            "an empty unshelved row is shelved, not duplicated"
        );

        let series = db
            .get_all_series()
            .unwrap()
            .into_iter()
            .filter(|s| s.series.title == "Dandadan")
            .collect::<Vec<_>>();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].series.category.as_deref(), Some("Manga"));
    }

    #[test]
    fn test_shelved_series_is_not_relabelled_by_a_later_add() {
        let db = Database::in_memory().unwrap();

        // A real series: unshelved row that already owns a chapter.
        let unshelved = db.insert_or_get_series("Solo Leveling").unwrap();
        db.record_chapter_download(
            unshelved,
            1.0,
            "/lib/Solo Leveling/Ch.1.cbz",
            Some(40),
            None,
        )
        .unwrap();

        let novel = db
            .insert_or_get_series_full("Solo Leveling", None, false, Some("Light Novel"))
            .unwrap();

        assert_ne!(
            novel, unshelved,
            "a series that owns chapters must not be relabelled onto another shelf"
        );
        let rows = db
            .get_all_series()
            .unwrap()
            .into_iter()
            .filter(|s| s.series.title == "Solo Leveling")
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn test_migration_from_old_schema_without_bookmarks() {
        let db_path =
            std::env::temp_dir().join(format!("dewey_old_schema_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);

        // Create an old database with chapters missing is_bookmarked
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE series (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    title TEXT NOT NULL,
                    sort_title TEXT,
                    cover_path TEXT,
                    status TEXT,
                    fetch_url TEXT,
                    metadata_json TEXT,
                    reading_mode TEXT DEFAULT 'webtoon',
                    is_hidden INTEGER NOT NULL DEFAULT 0,
                    category TEXT
                );
                CREATE TABLE chapters (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    series_id INTEGER NOT NULL REFERENCES series(id) ON DELETE CASCADE,
                    chapter_number REAL NOT NULL,
                    file_path TEXT,
                    page_count INTEGER,
                    fetch_url TEXT,
                    UNIQUE(series_id, chapter_number)
                );
                CREATE TABLE progress (
                    chapter_id INTEGER PRIMARY KEY REFERENCES chapters(id) ON DELETE CASCADE,
                    last_page_read INTEGER NOT NULL DEFAULT 0,
                    is_completed INTEGER NOT NULL DEFAULT 0,
                    last_read_at TEXT
                );
                CREATE INDEX idx_chapters_series_id ON chapters(series_id);
                CREATE INDEX idx_chapters_file_path ON chapters(file_path);
                CREATE INDEX idx_progress_last_read ON progress(last_read_at);
                "#,
            )
            .unwrap();

            conn.execute("INSERT INTO series (title) VALUES ('Test')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO chapters (series_id, chapter_number) VALUES (1, 1.0)",
                [],
            )
            .unwrap();
        }

        // Open with Dewey Database::open, which runs init_schema migrations
        let db = Database::open(&db_path).expect("Opening old database should succeed");
        let chapters = db.get_chapters_for_series(1).unwrap();
        assert_eq!(chapters.len(), 1);
        assert!(!chapters[0].chapter.is_bookmarked);

        // Verify bookmark toggle works on migrated database
        let bookmarked = db.toggle_chapter_bookmark(chapters[0].chapter.id).unwrap();
        assert!(bookmarked);

        drop(db);
        let _ = Database::reset(&db_path);
    }

    #[test]
    fn test_series_chapters_checked_at_persistence() {
        let db = Database::in_memory().unwrap();
        let series_id = db.insert_or_get_series("Checked Series").unwrap();

        // Initially None
        let series = db.get_all_series().unwrap();
        let s = series.iter().find(|s| s.series.id == series_id).unwrap();
        assert!(s.series.chapters_checked_at.is_none());

        // Update timestamp
        let now = Utc::now();
        db.update_series_chapters_checked_at(series_id, now)
            .unwrap();

        // Retrieve and verify
        let updated = db.get_all_series().unwrap();
        let s_updated = updated.iter().find(|s| s.series.id == series_id).unwrap();
        assert!(s_updated.series.chapters_checked_at.is_some());
        let diff = (s_updated.series.chapters_checked_at.unwrap() - now).num_seconds();
        assert!(diff.abs() <= 1);
    }
}
