//! Turns a decoded LNReader backup into Dewey `Light Novel` series, chapters,
//! reading progress and bookmarks.
//!
//! Mirrors `crate::komikku::import`: [`plan`] is pure (takes the backup plus
//! current database rows and returns what would be written) and [`apply`]
//! performs the writes.
//!
//! Rules:
//!
//! * Only `inLibrary` novels are imported. Non-library novels that share a
//!   normalized title with a library novel still contribute their reading state,
//!   unioned by chapter number.
//! * Every imported series is tagged with `category = "Light Novel"`
//!   (`MediaKind::Prose`) and left visible (`is_hidden = false`). Because
//!   identity is `(normalized title, MediaKind)`, light novels never collide
//!   with comics of the same name.
//! * Existing `Light Novel` rows are never downgraded: `status` and
//!   `metadata_json` are written for new rows only, and reading progress is a
//!   monotone union unless `--replace` is given.
//! * Prose chapters have no page count, so partially read chapters
//!   (`unread == true` with `progress > 0`) are recorded with `last_page_read = 0`
//!   and a `last_read_at` timestamp so the TUI renders them as `Reading` rather
//!   than `Page N/0`.
//! * Relative chapter paths are resolved against the plugin's `site` URL from
//!   `Plugins.json` when present.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::json;

use super::model::{LnBackup, LnChapter, LnNovel, LnPlugin};
use crate::db::models::SeriesWithStats;
use crate::db::{media_kind, Database, ImportChapterState, MediaKind, RemoteChapterInfo};
use crate::komikku::import::normalize_title;
use crate::scanner::LIGHT_NOVEL_CATEGORY;

/// Deterministic fallback timestamp for partially read prose chapters that carry
/// no `readTime` or `lastReadAt` in the backup. Any real timestamp wins over it
/// during a monotone union, while its presence makes the TUI display `Reading`.
const FALLBACK_READING_TIMESTAMP: &str = "1970-01-01T00:00:00+00:00";

#[derive(Debug, Clone)]
pub struct PlannedChapter {
    pub number: f64,
    pub title: Option<String>,
    pub fetch_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PlannedChapterState {
    pub number: f64,
    pub completed: bool,
    pub bookmarked: bool,
    pub last_read_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PlannedSeries {
    /// Set when a `Light Novel` (`MediaKind::Prose`) row with the same
    /// normalized title already exists locally.
    pub existing_id: Option<i64>,
    pub title: String,
    pub category: &'static str,
    pub status: Option<&'static str>,
    pub metadata_json: String,
    pub write_status: bool,
    pub write_metadata: bool,
    pub chapters: Vec<PlannedChapter>,
    pub states: Vec<PlannedChapterState>,
}

#[derive(Debug, Default, Clone)]
pub struct ImportPlan {
    pub series: Vec<PlannedSeries>,
    pub report: ImportReport,
}

#[derive(Debug, Default, Clone)]
pub struct ImportReport {
    pub novels_in_backup: usize,
    pub in_library: usize,
    /// `inLibrary` copies merged into another `inLibrary` copy with the same title.
    pub duplicates_merged: usize,
    /// Non-library copies that contributed reading state to a library novel.
    pub twins_merged: usize,
    /// Non-library copies ignored (no matching `inLibrary` novel).
    pub not_in_library_skipped: usize,
    pub series_created: usize,
    pub series_matched: usize,
    pub chapters: usize,
    pub completed_markers: usize,
    pub partial_markers: usize,
    pub bookmarks: usize,
    pub unioned_read: usize,
    pub unrecoverable_read: usize,
    pub urls_absolute: usize,
    pub urls_resolved: usize,
    pub urls_relative: usize,
    /// Plugins missing a base `site` URL in `Plugins.json`, with chapter counts.
    pub missing_plugin_site: BTreeMap<String, usize>,
}

impl fmt::Display for ImportReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = format!(
            "LNReader backup: {} novels, {} in library\n",
            self.novels_in_backup, self.in_library
        );
        out.push_str(&format!(
            "  merged: {} library duplicates, {} non-library twins\n",
            self.duplicates_merged, self.twins_merged
        ));
        if self.not_in_library_skipped > 0 {
            out.push_str(&format!(
                "  ignored: {} non-library novels\n",
                self.not_in_library_skipped
            ));
        }
        out.push_str(&format!(
            "  series: {} created (category: {}), {} matched existing rows\n",
            self.series_created, LIGHT_NOVEL_CATEGORY, self.series_matched
        ));
        out.push_str(&format!("  chapters: {}\n", self.chapters));
        out.push_str(&format!(
            "  progress: {} completed, {} reading, {} bookmarks\n",
            self.completed_markers, self.partial_markers, self.bookmarks
        ));
        if self.unioned_read > 0 || self.unrecoverable_read > 0 {
            out.push_str(&format!(
                "  union from twins: {} read markers recovered, {} unrecoverable\n",
                self.unioned_read, self.unrecoverable_read
            ));
        }
        out.push_str(&format!(
            "  chapter urls: {} absolute, {} resolved from plugin site, {} relative (no fetch_url)\n",
            self.urls_absolute, self.urls_resolved, self.urls_relative
        ));
        if !self.missing_plugin_site.is_empty() {
            let mut plugins: Vec<(&String, &usize)> = self.missing_plugin_site.iter().collect();
            plugins.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
            out.push_str("  plugins without a site URL (chapters imported without fetch_url):\n");
            for (plugin, count) in plugins {
                out.push_str(&format!("    {plugin}: {count}\n"));
            }
        }
        write!(f, "{out}")
    }
}

/// Maps LNReader's free-text status into Dewey's canonical status labels.
pub fn status_label(raw: Option<&str>) -> Option<&'static str> {
    let trimmed = raw?.trim();
    if trimmed.eq_ignore_ascii_case("ongoing") {
        Some("Ongoing")
    } else if trimmed.eq_ignore_ascii_case("completed") {
        Some("Completed")
    } else if trimmed.eq_ignore_ascii_case("on hiatus") || trimmed.eq_ignore_ascii_case("hiatus") {
        Some("On Hiatus")
    } else if trimmed.eq_ignore_ascii_case("cancelled") || trimmed.eq_ignore_ascii_case("canceled")
    {
        Some("Cancelled")
    } else {
        None
    }
}

/// Splits LNReader's comma-separated `genres` string into trimmed tags.
pub fn parse_genres(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Normalizes LNReader timestamps (`"YYYY-MM-DD HH:MM:SS"` or RFC3339) to RFC3339 UTC.
pub fn normalize_timestamp(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.with_timezone(&Utc).to_rfc3339());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).to_rfc3339());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).to_rfc3339());
    }
    None
}

#[derive(Debug, Default, Clone)]
struct ChapterState {
    read: bool,
    partial: bool,
    bookmarked: bool,
    last_read_at: Option<String>,
}

impl ChapterState {
    fn merge(&mut self, other: ChapterState) {
        self.read |= other.read;
        self.partial |= other.partial;
        self.bookmarked |= other.bookmarked;
        self.last_read_at = max_timestamp(self.last_read_at.take(), other.last_read_at);
    }

    fn is_empty(&self) -> bool {
        !self.read && !self.partial && !self.bookmarked && self.last_read_at.is_none()
    }
}

fn max_timestamp(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y > x { y } else { x }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn chapter_state(chapter: &LnChapter) -> ChapterState {
    let read = !chapter.unread;
    let partial = chapter.unread && chapter.progress.unwrap_or(0) > 0;
    let last_read_at = normalize_timestamp(chapter.read_time.as_deref());
    ChapterState {
        read,
        partial,
        bookmarked: chapter.bookmark,
        last_read_at,
    }
}

/// Ranks an `inLibrary` copy: the copy with the most reading state wins.
fn read_score(novel: &LnNovel) -> (usize, usize, usize, usize) {
    let read = novel.chapters.iter().filter(|c| !c.unread).count();
    let partial = novel
        .chapters
        .iter()
        .filter(|c| c.unread && c.progress.unwrap_or(0) > 0)
        .count();
    let bookmarks = novel.chapters.iter().filter(|c| c.bookmark).count();
    (read, partial, bookmarks, novel.chapters.len())
}

fn chapter_number(chapter: &LnChapter) -> Option<f64> {
    let number = chapter.chapter_number?;
    if number > 0.0 && number.is_finite() {
        Some(number)
    } else {
        None
    }
}

fn join_url(base: &str, raw: &str) -> String {
    let base = base.trim_end_matches('/');
    if raw.starts_with('/') {
        format!("{base}{raw}")
    } else {
        format!("{base}/{raw}")
    }
}

fn resolve_url(raw: &str, site: Option<&str>) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some((trimmed.to_string(), true));
    }
    let site = site?.trim();
    if site.starts_with("http://") || site.starts_with("https://") {
        return Some((join_url(site, trimmed), false));
    }
    None
}

fn resolve_chapter_url(
    raw: &str,
    plugin_id: &str,
    site: Option<&str>,
    report: &mut ImportReport,
) -> Option<String> {
    match resolve_url(raw, site) {
        Some((url, true)) => {
            report.urls_absolute += 1;
            Some(url)
        }
        Some((url, false)) => {
            report.urls_resolved += 1;
            Some(url)
        }
        None => {
            report.urls_relative += 1;
            let key = if plugin_id.is_empty() {
                "(no plugin)"
            } else {
                plugin_id
            };
            *report
                .missing_plugin_site
                .entry(key.to_string())
                .or_default() += 1;
            None
        }
    }
}

/// Builds the import plan without touching the database.
pub fn plan(backup: &LnBackup, existing: &[SeriesWithStats]) -> ImportPlan {
    let categories_by_novel = backup.categories_by_novel();
    let plugins_by_id: HashMap<&str, &LnPlugin> =
        backup.plugins.iter().map(|p| (p.id.as_str(), p)).collect();

    let mut report = ImportReport {
        novels_in_backup: backup.novels.len(),
        in_library: backup.novels.iter().filter(|n| n.in_library).count(),
        ..Default::default()
    };

    let mut existing_by_title: HashMap<(String, MediaKind), i64> = HashMap::new();
    for row in existing {
        existing_by_title
            .entry((
                normalize_title(&row.series.title),
                media_kind(row.series.category.as_deref()),
            ))
            .or_insert(row.series.id);
    }

    // Group every backup entry (library or not) by normalized title.
    let mut groups: HashMap<String, Vec<&LnNovel>> = HashMap::new();
    for novel in &backup.novels {
        groups
            .entry(normalize_title(&novel.name))
            .or_default()
            .push(novel);
    }
    let mut titles: Vec<&String> = groups.keys().collect();
    titles.sort();

    let mut planned = Vec::new();

    for title_key in titles {
        let members = &groups[title_key];

        let mut library_copies: Vec<&LnNovel> =
            members.iter().copied().filter(|n| n.in_library).collect();
        if library_copies.is_empty() {
            report.not_in_library_skipped += members.len();
            continue;
        }

        // Deterministic: most-read copy wins, ties broken by plugin_id, path, id.
        library_copies.sort_by(|a, b| {
            read_score(b)
                .cmp(&read_score(a))
                .then_with(|| a.plugin_id.cmp(&b.plugin_id))
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.id.cmp(&b.id))
        });
        let primary = library_copies[0];
        let others: Vec<&LnNovel> = members
            .iter()
            .copied()
            .filter(|n| !std::ptr::eq(*n, primary))
            .collect();
        report.duplicates_merged += library_copies.len() - 1;

        let mut order: Vec<f64> = Vec::new();
        let mut states: HashMap<u64, ChapterState> = HashMap::new();
        let mut raw_paths: HashMap<u64, String> = HashMap::new();
        let mut names: HashMap<u64, String> = HashMap::new();
        let mut unnumbered: Vec<&LnChapter> = Vec::new();

        for chapter in &primary.chapters {
            match chapter_number(chapter) {
                Some(number) => {
                    let key = number.to_bits();
                    if let Some(existing_state) = states.get_mut(&key) {
                        existing_state.merge(chapter_state(chapter));
                    } else {
                        states.insert(key, chapter_state(chapter));
                        raw_paths.insert(key, chapter.path.clone());
                        if !chapter.name.trim().is_empty() {
                            names.insert(key, chapter.name.clone());
                        }
                        order.push(number);
                    }
                }
                None => unnumbered.push(chapter),
            }
        }

        // Union reading state from every other copy (duplicate library entries
        // and non-library migration leftovers), matched by chapter number.
        for other in &others {
            let mut contributed = false;
            for chapter in &other.chapters {
                let state = chapter_state(chapter);
                if state.is_empty() {
                    continue;
                }
                let number = match chapter_number(chapter) {
                    Some(number) => number,
                    None => {
                        if state.read {
                            report.unrecoverable_read += 1;
                        }
                        continue;
                    }
                };
                match states.get_mut(&number.to_bits()) {
                    Some(existing_state) => {
                        if !existing_state.read && state.read {
                            report.unioned_read += 1;
                        }
                        existing_state.merge(state);
                        contributed = true;
                    }
                    None => {
                        if state.read {
                            report.unrecoverable_read += 1;
                        }
                    }
                }
            }
            if contributed && !other.in_library {
                report.twins_merged += 1;
            }
        }

        // Unnumbered chapters sort after everything else, in backup order.
        let mut next_number = order.iter().copied().fold(0.0_f64, f64::max);
        for chapter in unnumbered {
            next_number += 0.001;
            let key = next_number.to_bits();
            states.insert(key, chapter_state(chapter));
            raw_paths.insert(key, chapter.path.clone());
            if !chapter.name.trim().is_empty() {
                names.insert(key, chapter.name.clone());
            }
            order.push(next_number);
        }

        let existing_id = existing_by_title
            .get(&(title_key.clone(), MediaKind::Prose))
            .copied();
        let status = status_label(primary.status.as_deref());
        let plugin = plugins_by_id.get(primary.plugin_id.as_str()).copied();
        let plugin_site = plugin.map(|p| p.site.as_str());
        let novel_last_read = normalize_timestamp(primary.last_read_at.as_deref());

        let mut chapters = Vec::with_capacity(order.len());
        let mut chapter_states = Vec::new();
        let mut completed = 0usize;
        let mut partial = 0usize;
        let mut bookmarks = 0usize;

        for number in &order {
            let key = number.to_bits();
            let state = states.get(&key).cloned().unwrap_or_default();
            let raw_path = raw_paths.get(&key).map(String::as_str).unwrap_or("");

            chapters.push(PlannedChapter {
                number: *number,
                title: names.get(&key).cloned(),
                fetch_url: resolve_chapter_url(
                    raw_path,
                    &primary.plugin_id,
                    plugin_site,
                    &mut report,
                ),
            });

            if state.is_empty() {
                continue;
            }
            if state.bookmarked {
                bookmarks += 1;
            }
            let last_read_at = if state.read {
                completed += 1;
                state.last_read_at
            } else if state.partial {
                partial += 1;
                state
                    .last_read_at
                    .or_else(|| novel_last_read.clone())
                    .or_else(|| Some(FALLBACK_READING_TIMESTAMP.to_string()))
            } else {
                state.last_read_at
            };

            chapter_states.push(PlannedChapterState {
                number: *number,
                completed: state.read,
                bookmarked: state.bookmarked,
                last_read_at,
            });
        }

        report.chapters += chapters.len();
        report.completed_markers += completed;
        report.partial_markers += partial;
        report.bookmarks += bookmarks;

        match existing_id {
            None => report.series_created += 1,
            Some(_) => report.series_matched += 1,
        }

        let novel_categories = categories_by_novel
            .get(&primary.id)
            .cloned()
            .unwrap_or_default();
        let resolved_novel_url = resolve_url(&primary.path, plugin_site).map(|(u, _)| u);
        let metadata = json!({
            "author": primary.author,
            "artist": primary.artist,
            "description": primary.summary,
            "genre": parse_genres(primary.genres.as_deref()),
            "lnreader": {
                "id": primary.id,
                "plugin_id": primary.plugin_id,
                "plugin_name": plugin.map(|p| p.name.as_str()),
                "path": primary.path,
                "url": resolved_novel_url,
                "cover": primary.cover,
                "categories": novel_categories,
                "status": primary.status,
                "chapters": primary.chapters.len(),
                "merged_from": others.iter().map(|n| n.plugin_id.as_str()).collect::<Vec<_>>(),
            }
        });

        planned.push(PlannedSeries {
            existing_id,
            title: primary.name.clone(),
            category: LIGHT_NOVEL_CATEGORY,
            status,
            metadata_json: metadata.to_string(),
            write_status: status.is_some() && existing_id.is_none(),
            write_metadata: existing_id.is_none(),
            chapters,
            states: chapter_states,
        });
    }

    ImportPlan {
        series: planned,
        report,
    }
}

/// Applies a plan to the database. `replace` makes imported reading progress
/// overwrite local progress instead of unioning into it.
pub fn apply(db: &Database, plan: &ImportPlan, replace: bool) -> Result<ImportReport> {
    for series in &plan.series {
        let series_id = match series.existing_id {
            Some(id) => id,
            None => {
                db.insert_or_get_series_full(&series.title, None, false, Some(series.category))?
            }
        };

        if series.write_status {
            if let Some(status) = series.status {
                db.update_series_status(series_id, status)?;
            }
        }
        if series.write_metadata {
            db.update_series_metadata(series_id, &series.metadata_json)?;
        }

        let remote: Vec<RemoteChapterInfo> = series
            .chapters
            .iter()
            .map(|chapter| RemoteChapterInfo {
                chapter_number: chapter.number,
                title: chapter.title.clone(),
                fetch_url: chapter.fetch_url.clone(),
            })
            .collect();
        db.batch_insert_placeholder_chapters(series_id, &remote)?;

        if series.states.is_empty() {
            continue;
        }

        let chapter_ids: HashMap<u64, i64> = db
            .get_chapters_for_series(series_id)?
            .into_iter()
            .map(|row| (row.chapter.chapter_number.to_bits(), row.chapter.id))
            .collect();

        let entries: Vec<ImportChapterState> = series
            .states
            .iter()
            .filter_map(|state| {
                chapter_ids
                    .get(&state.number.to_bits())
                    .map(|id| ImportChapterState {
                        chapter_id: *id,
                        last_page_read: 0,
                        completed: state.completed,
                        bookmarked: state.bookmarked,
                        last_read_at: state.last_read_at.clone(),
                    })
            })
            .collect();
        db.import_chapter_states(&entries, replace)?;
    }

    Ok(plan.report.clone())
}

/// Reads, plans and (unless `dry_run`) applies an LNReader backup import.
pub fn run(db: &Database, path: &Path, dry_run: bool, replace: bool) -> Result<ImportReport> {
    let backup = LnBackup::from_file(path)?;
    let existing = db.get_all_series()?;
    let plan = plan(&backup, &existing);

    if dry_run {
        return Ok(plan.report);
    }

    apply(db, &plan, replace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{Series, SeriesStats};
    use crate::lnreader::model::LnCategory;

    fn chapter(
        number: f64,
        unread: bool,
        bookmark: bool,
        progress: Option<i64>,
        path: &str,
    ) -> LnChapter {
        LnChapter {
            id: number as i64,
            novel_id: 1,
            path: path.to_string(),
            name: format!("Chapter {number}"),
            release_time: None,
            bookmark,
            unread,
            read_time: None,
            is_downloaded: false,
            updated_time: None,
            chapter_number: Some(number),
            progress,
            position: Some(0),
            scanlator: None,
        }
    }

    fn novel(id: i64, name: &str, plugin_id: &str, in_library: bool) -> LnNovel {
        LnNovel {
            id,
            path: format!("book/{id}"),
            plugin_id: plugin_id.to_string(),
            name: name.to_string(),
            cover: Some(format!("/Novels/{plugin_id}/{id}/cover.png")),
            summary: Some("A light novel".into()),
            author: Some("Author".into()),
            artist: None,
            status: Some("Ongoing".into()),
            genres: Some("Fantasy, Isekai, Action".into()),
            in_library,
            is_local: false,
            last_read_at: None,
            chapters: Vec::new(),
        }
    }

    fn backup(novels: Vec<LnNovel>) -> LnBackup {
        LnBackup {
            version: None,
            categories: vec![LnCategory {
                id: 1,
                name: "Default".into(),
                sort: 1,
                novel_ids: novels
                    .iter()
                    .filter(|n| n.in_library)
                    .map(|n| n.id)
                    .collect(),
            }],
            plugins: vec![
                LnPlugin {
                    id: "novelping".into(),
                    name: "Novel Ping".into(),
                    site: "https://novelping.com/".into(),
                },
                LnPlugin {
                    id: "novelarchive".into(),
                    name: "Novel Archive".into(),
                    site: "https://novelarchive.cc".into(),
                },
            ],
            novels,
        }
    }

    fn existing_row(id: i64, title: &str, category: Option<&str>) -> SeriesWithStats {
        SeriesWithStats {
            series: Series {
                id,
                title: title.to_string(),
                sort_title: Some(title.to_string()),
                cover_path: None,
                status: None,
                fetch_url: None,
                metadata_json: None,
                reading_mode: Some("webtoon".into()),
                is_hidden: false,
                category: category.map(str::to_string),
                chapters_checked_at: None,
            },
            stats: SeriesStats {
                total_chapters: 0,
                downloaded_chapters: 0,
                completed_chapters: 0,
                latest_read_chapter: None,
                last_read_at: None,
            },
        }
    }

    #[test]
    fn tags_all_library_novels_as_light_novel_and_skips_non_library() {
        let mut lib = novel(1, "Re:Zero", "novelping", true);
        lib.chapters = vec![chapter(1.0, false, true, Some(100), "book/rezero/ch-1")];
        let browse = novel(2, "Unadded Novel", "novelping", false);

        let plan = plan(&backup(vec![lib, browse]), &[]);

        assert_eq!(plan.series.len(), 1);
        assert_eq!(plan.series[0].category, LIGHT_NOVEL_CATEGORY);
        assert_eq!(plan.series[0].title, "Re:Zero");
        assert_eq!(
            plan.series[0].chapters[0].fetch_url.as_deref(),
            Some("https://novelping.com/book/rezero/ch-1")
        );
        assert_eq!(plan.report.series_created, 1);
        assert_eq!(plan.report.not_in_library_skipped, 1);
        assert_eq!(plan.report.completed_markers, 1);
        assert_eq!(plan.report.bookmarks, 1);
        assert_eq!(plan.report.urls_resolved, 1);
    }

    #[test]
    fn does_not_collide_with_existing_comic_of_same_title() {
        let lib = novel(1, "Solo Leveling", "novelping", true);
        let existing = vec![existing_row(42, "Solo Leveling", Some("Manhwa"))];

        let plan = plan(&backup(vec![lib]), &existing);

        assert_eq!(plan.series.len(), 1);
        assert_eq!(
            plan.series[0].existing_id, None,
            "a Light Novel must not match an existing Manhwa row"
        );
        assert_eq!(plan.series[0].category, LIGHT_NOVEL_CATEGORY);
        assert_eq!(plan.report.series_created, 1);
        assert_eq!(plan.report.series_matched, 0);
    }

    #[test]
    fn matches_existing_light_novel_on_reimport() {
        let lib = novel(1, "Solo Leveling!", "novelping", true);
        let existing = vec![existing_row(7, "Solo Leveling", Some("Light Novel"))];

        let plan = plan(&backup(vec![lib]), &existing);

        assert_eq!(plan.series[0].existing_id, Some(7));
        assert!(!plan.series[0].write_metadata);
        assert!(!plan.series[0].write_status);
        assert_eq!(plan.report.series_matched, 1);
        assert_eq!(plan.report.series_created, 0);
    }

    #[test]
    fn merges_duplicate_library_novels_and_unions_reading_state() {
        let mut copy_a = novel(1, "Twin Novel", "novelarchive", true);
        copy_a.chapters = vec![
            chapter(1.0, false, false, Some(100), "/reader?c=1"),
            chapter(2.0, true, false, None, "/reader?c=2"),
        ];
        let mut copy_b = novel(2, "Twin Novel", "novelping", true);
        copy_b.chapters = vec![
            chapter(1.0, true, true, None, "book/twin/1"),
            chapter(2.0, false, false, Some(100), "book/twin/2"),
        ];

        let plan = plan(&backup(vec![copy_a, copy_b]), &[]);

        assert_eq!(plan.series.len(), 1);
        assert_eq!(plan.report.duplicates_merged, 1);
        assert_eq!(plan.report.completed_markers, 2);
        assert_eq!(plan.report.bookmarks, 1);
        assert_eq!(plan.report.unioned_read, 1);
    }

    #[test]
    fn partial_prose_chapter_without_timestamp_gets_fallback_for_reading_badge() {
        let mut lib = novel(1, "Partial Novel", "novelping", true);
        lib.chapters = vec![chapter(1.0, true, false, Some(42), "book/p/1")];

        let plan = plan(&backup(vec![lib]), &[]);

        assert_eq!(plan.report.partial_markers, 1);
        assert_eq!(plan.series[0].states.len(), 1);
        assert!(!plan.series[0].states[0].completed);
        assert_eq!(
            plan.series[0].states[0].last_read_at.as_deref(),
            Some(FALLBACK_READING_TIMESTAMP)
        );
    }

    #[test]
    fn parses_real_lnreader_backup_asset_and_imports_to_db() {
        let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/lnreader_backup_2026-12-07_11_14.zip");
        if !asset.is_file() {
            return;
        }

        let db = Database::in_memory().expect("in-memory db");
        // Seed a comic with the same name as one of the light novels to ensure
        // MediaKind::Prose keeps them separate.
        db.insert_or_get_series_full("Overgeared", None, false, Some("Manhwa"))
            .expect("seed comic");

        let report = run(&db, &asset, false, false).expect("import asset");
        assert_eq!(report.novels_in_backup, 134);
        assert_eq!(report.in_library, 66);
        assert_eq!(report.duplicates_merged, 1);
        assert_eq!(report.series_created, 65);
        assert_eq!(report.urls_relative, 0);
        assert!(report.missing_plugin_site.is_empty());

        let all = db.get_all_series().expect("list series");
        let prose: Vec<_> = all
            .iter()
            .filter(|s| s.series.category.as_deref() == Some(LIGHT_NOVEL_CATEGORY))
            .collect();
        assert_eq!(prose.len(), 65);
        assert!(prose.iter().all(|s| !s.series.is_hidden));

        // Both the Manhwa and Light Novel rows for Overgeared must coexist.
        let overgeared: Vec<_> = all
            .iter()
            .filter(|s| s.series.title.eq_ignore_ascii_case("Overgeared"))
            .collect();
        assert_eq!(overgeared.len(), 2);

        // Re-importing must match every Light Novel and create 0 new series.
        let rerun = run(&db, &asset, false, false).expect("re-import asset");
        assert_eq!(rerun.series_created, 0);
        assert_eq!(rerun.series_matched, 65);
    }
}
