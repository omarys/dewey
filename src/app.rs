use anyhow::{Context, Result};
use ratatui::layout::Rect;
use ratatui::widgets::{ListState, TableState};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{error, info, warn};

use crate::config::Config;
use crate::db::models::{ChapterWithProgress, SeriesWithStats};
use crate::db::Database;
use crate::event::{AppEvent, DownloadSuccessPayload, EventHandler};
use crate::runner::{ContinuumRunner, EditorRunner, FileManagerRunner, LabradorRunner};
use crate::scanner::LibraryScanner;
use crate::terminal::Tui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    SeriesList,
    ChaptersList,
    ActiveDownloads,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    SearchInput,
    CategoryPicker,
    EditSeries,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HiddenFilter {
    #[default]
    Hide,
    Show,
    Only,
}

impl HiddenFilter {
    pub fn next(self) -> Self {
        match self {
            HiddenFilter::Hide => HiddenFilter::Show,
            HiddenFilter::Show => HiddenFilter::Only,
            HiddenFilter::Only => HiddenFilter::Hide,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            HiddenFilter::Hide => "Hide",
            HiddenFilter::Show => "Show",
            HiddenFilter::Only => "Only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TypeFilter {
    #[default]
    All,
    Manhwa,
    Manga,
    Comicbook,
    LightNovel,
}

impl TypeFilter {
    pub fn next(self) -> Self {
        match self {
            TypeFilter::All => TypeFilter::Manhwa,
            TypeFilter::Manhwa => TypeFilter::Manga,
            TypeFilter::Manga => TypeFilter::Comicbook,
            TypeFilter::Comicbook => TypeFilter::LightNovel,
            TypeFilter::LightNovel => TypeFilter::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TypeFilter::All => "All",
            TypeFilter::Manhwa => "Manhwa",
            TypeFilter::Manga => "Manga",
            TypeFilter::Comicbook => "Comicbook",
            TypeFilter::LightNovel => "Light Novel",
        }
    }

    pub fn matches(self, category: Option<&str>, reading_mode: Option<&str>) -> bool {
        match self {
            TypeFilter::All => true,
            TypeFilter::Manga => {
                if let Some(cat) = category {
                    let l = cat.to_lowercase();
                    l.starts_with("manga") || l.split('/').any(|p| p.trim() == "manga")
                } else {
                    reading_mode == Some("manga")
                }
            }
            TypeFilter::Manhwa => {
                if let Some(cat) = category {
                    let l = cat.to_lowercase();
                    l.starts_with("manhwa")
                        || l.starts_with("webtoon")
                        || l.split('/')
                            .any(|p| p.trim() == "manhwa" || p.trim() == "webtoon")
                } else {
                    reading_mode == Some("webtoon")
                }
            }
            TypeFilter::Comicbook => {
                if let Some(cat) = category {
                    let l = cat.to_lowercase();
                    l.starts_with("comic")
                        || l.starts_with("comicbook")
                        || l.split('/')
                            .any(|p| p.trim() == "comic" || p.trim() == "comicbook")
                } else {
                    false
                }
            }
            TypeFilter::LightNovel => {
                if let Some(cat) = category {
                    let l = cat.to_lowercase();
                    l.starts_with("light novel")
                        || l.starts_with("novels")
                        || l.split('/').any(|p| {
                            matches!(
                                p.trim(),
                                "light novel" | "light novels" | "novel" | "novels"
                            )
                        })
                } else {
                    false
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterMode {
    #[default]
    All,
    Unread,
    Downloaded,
    Ongoing,
    Completed,
}

impl FilterMode {
    pub fn next(self) -> Self {
        match self {
            FilterMode::All => FilterMode::Unread,
            FilterMode::Unread => FilterMode::Downloaded,
            FilterMode::Downloaded => FilterMode::Ongoing,
            FilterMode::Ongoing => FilterMode::Completed,
            FilterMode::Completed => FilterMode::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FilterMode::All => "All",
            FilterMode::Unread => "Unread",
            FilterMode::Downloaded => "Downloaded",
            FilterMode::Ongoing => "Ongoing",
            FilterMode::Completed => "Completed",
        }
    }

    /// Short glyph shown alongside the label in the status bar and pane title.
    pub fn badge(self) -> &'static str {
        match self {
            FilterMode::All => "",
            FilterMode::Unread => "\u{25cb}",
            FilterMode::Downloaded => "\u{2b07}",
            FilterMode::Ongoing => "",
            FilterMode::Completed => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChapterFilter {
    #[default]
    All,
    Bookmarked,
    Unread,
    Downloaded,
}

impl ChapterFilter {
    pub fn next(self) -> Self {
        match self {
            ChapterFilter::All => ChapterFilter::Bookmarked,
            ChapterFilter::Bookmarked => ChapterFilter::Unread,
            ChapterFilter::Unread => ChapterFilter::Downloaded,
            ChapterFilter::Downloaded => ChapterFilter::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ChapterFilter::All => "All",
            ChapterFilter::Bookmarked => "Bookmarked",
            ChapterFilter::Unread => "Unread",
            ChapterFilter::Downloaded => "Downloaded",
        }
    }

    /// Short glyph shown alongside the label in the chapters pane title.
    pub fn badge(self) -> &'static str {
        match self {
            ChapterFilter::All => "",
            ChapterFilter::Bookmarked => "\u{1f516}",
            ChapterFilter::Unread => "\u{25cb}",
            ChapterFilter::Downloaded => "\u{2b07}",
        }
    }
}

/// One-shot actions exposed as tappable buttons in the footer action bar
/// (touchscreen-friendly mirror of the keyboard shortcuts).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Open,
    Fetch,
    FetchNext,
    Mode,
    MarkRead,
    ToggleBookmark,
    FilterChapters,
    Scan,
    Reset,
    Delete,
    SwitchPane,
    Search,
    Filter,
    CycleType,
    CycleHidden,
    ToggleHidden,
    TagCategory,
    AddSeries,
    EditSeries,
    Help,
    Quit,
}

#[derive(Debug, Clone)]
pub struct DownloadJob {
    pub task_id: u64,
    pub series_id: i64,
    pub series_title: String,
    pub chapter_number: f64,
    pub started_at: Instant,
}

pub struct App {
    pub config: Config,
    pub db: Database,
    pub continuum_runner: ContinuumRunner,
    pub labrador_runner: LabradorRunner,
    /// Reads plain-text (light novel) chapters in `$EDITOR`.
    pub editor_runner: EditorRunner,
    /// Opens a series folder in the system or TUI file manager.
    pub file_manager_runner: FileManagerRunner,

    pub series_list: Vec<SeriesWithStats>,
    pub selected_series_idx: usize,
    pub series_state: ListState,
    /// Visible row count of the series pane from the last frame, for `zz` centering.
    pub series_view_height: usize,

    pub all_chapters: Vec<ChapterWithProgress>,
    pub chapters_list: Vec<ChapterWithProgress>,
    pub selected_chapter_idx: usize,
    pub chapters_state: TableState,
    /// Visible row count of the chapters pane from the last frame, for `zz` centering.
    pub chapters_view_height: usize,
    /// A leading `z` was pressed; the next key completes or cancels the `zz` sequence.
    pub pending_z: bool,
    pub chapter_filter: ChapterFilter,

    pub input_mode: InputMode,
    pub search_query: String,
    pub filter_mode: FilterMode,
    pub type_filter: TypeFilter,
    pub filtered_indices: Vec<usize>,
    pub hidden_filter: HiddenFilter,

    pub available_categories: Vec<String>,
    pub category_input: String,
    pub category_selected_idx: usize,
    pub category_state: ListState,

    pub active_pane: ActivePane,
    pub download_jobs: Vec<DownloadJob>,
    pub tick_count: usize,
    pub is_scanning: bool,

    pub toast: Option<(String, bool, Instant)>,
    pub show_help_modal: bool,
    pub pending_delete_id: Option<i64>,
    pub pending_delete_chapter_id: Option<i64>,
    /// Last-frame render areas, used to hit-test taps.
    pub series_rect: Option<Rect>,
    pub chapters_rect: Option<Rect>,
    /// Modal render areas for Category/Tag popup.
    pub category_modal_rect: Option<Rect>,
    pub category_list_rect: Option<Rect>,
    pub category_confirm_rect: Option<Rect>,
    pub category_cancel_rect: Option<Rect>,
    pub category_clear_rect: Option<Rect>,
    /// (time, index) of the previous left-click in category modal, for double-tap confirm.
    pub last_category_tap: Option<(Instant, usize)>,
    /// Tappable tab navigation buttons in portrait mode.
    pub tab_rects: Vec<(Rect, ActivePane)>,
    /// Tappable action-bar buttons rendered by the footer / touch bar.
    pub action_rects: Vec<(Rect, AppAction)>,
    /// (time, pane, index) of the previous left-click, for double-tap open.
    pub last_tap: Option<(Instant, ActivePane, usize)>,
    /// Edit Series Modal State
    pub edit_series_id: Option<i64>,
    pub edit_title_input: String,
    pub edit_status_idx: usize,
    pub edit_reading_mode_idx: usize,
    pub edit_category_input: String,
    pub edit_fetch_url_input: String,
    pub edit_field_idx: usize,
    pub edit_modal_rect: Option<Rect>,
    pub edit_status_rects: Vec<(Rect, usize)>,
    pub edit_mode_rects: Vec<(Rect, usize)>,
    pub edit_title_rect: Option<Rect>,
    pub edit_category_rect: Option<Rect>,
    pub edit_fetch_url_rect: Option<Rect>,
    pub edit_save_rect: Option<Rect>,
    pub edit_cancel_rect: Option<Rect>,
    pub event_tx: UnboundedSender<AppEvent>,
    pub should_quit: bool,
}

pub const STATUS_OPTIONS: [&str; 4] = ["Ongoing", "Completed", "Hiatus", "Cancelled"];
pub const MODE_OPTIONS: [&str; 2] = ["manga", "webtoon"];

impl App {
    pub fn new(config: Config, db: Database, event_tx: UnboundedSender<AppEvent>) -> Result<Self> {
        let continuum_runner = ContinuumRunner::new(&config.continuum_bin)
            .with_storage_profile(config.storage_profile.as_str());
        let labrador_runner = LabradorRunner::new(&config.labrador_bin);
        let editor_runner =
            EditorRunner::new(config.editor.as_deref(), config.markdown_viewer.as_deref())
                .with_reading_width(config.reading_width);
        let file_manager_runner = FileManagerRunner::new(config.file_manager.as_deref());

        let mut series_state = ListState::default();
        series_state.select(Some(0));
        let mut chapters_state = TableState::default();
        chapters_state.select(Some(0));
        let mut category_state = ListState::default();
        category_state.select(Some(0));

        let mut app = Self {
            config,
            db,
            continuum_runner,
            labrador_runner,
            editor_runner,
            file_manager_runner,
            series_list: Vec::new(),
            selected_series_idx: 0,
            series_state,
            series_view_height: 0,
            all_chapters: Vec::new(),
            chapters_list: Vec::new(),
            selected_chapter_idx: 0,
            chapters_state,
            chapters_view_height: 0,
            pending_z: false,
            chapter_filter: ChapterFilter::All,
            input_mode: InputMode::Normal,
            search_query: String::new(),
            filter_mode: FilterMode::All,
            type_filter: TypeFilter::All,
            filtered_indices: Vec::new(),
            hidden_filter: HiddenFilter::Hide,
            available_categories: Vec::new(),
            category_input: String::new(),
            category_selected_idx: 0,
            category_state,
            active_pane: ActivePane::SeriesList,
            download_jobs: Vec::new(),
            tick_count: 0,
            is_scanning: false,
            toast: None,
            show_help_modal: false,
            pending_delete_id: None,
            pending_delete_chapter_id: None,
            series_rect: None,
            chapters_rect: None,
            category_modal_rect: None,
            category_list_rect: None,
            category_confirm_rect: None,
            category_cancel_rect: None,
            category_clear_rect: None,
            last_category_tap: None,
            tab_rects: Vec::new(),
            action_rects: Vec::new(),
            last_tap: None,
            edit_series_id: None,
            edit_title_input: String::new(),
            edit_status_idx: 0,
            edit_reading_mode_idx: 0,
            edit_category_input: String::new(),
            edit_fetch_url_input: String::new(),
            edit_field_idx: 0,
            edit_modal_rect: None,
            edit_status_rects: Vec::new(),
            edit_mode_rects: Vec::new(),
            edit_title_rect: None,
            edit_category_rect: None,
            edit_fetch_url_rect: None,
            edit_save_rect: None,
            edit_cancel_rect: None,
            event_tx,
            should_quit: false,
        };

        // 1. Instant startup: clean stale category records and load existing SQLite database immediately (< 2ms)
        if app.config.library_dir.exists() {
            let series_dirs = LibraryScanner::find_series_directories(&app.config.library_dir);
            let _ = LibraryScanner::cleanup_stale_records(&app.db, &series_dirs);
        }
        app.reload_series()?;
        app.reload_chapters()?;
        app.selected_chapter_idx = app.find_resume_chapter_index();
        if app.chapters_list.is_empty() {
            app.chapters_state.select(None);
        } else {
            app.chapters_state.select(Some(app.selected_chapter_idx));
        }

        // 2. Spawn non-blocking background scan if auto_scan_on_startup is true
        if app.config.auto_scan_on_startup && app.config.library_dir.exists() {
            app.spawn_background_scan();
        }

        Ok(app)
    }

    /// Spawns a background thread to scan the library without blocking UI startup or navigation
    pub fn spawn_background_scan(&mut self) {
        if self.is_scanning {
            return;
        }
        self.is_scanning = true;
        let db = self.db.clone();
        let lib_dir = self.config.library_dir.clone();
        let profile = self.config.storage_profile;
        let max_concurrency = self.config.max_scan_concurrency;
        let event_tx = self.event_tx.clone();

        tokio::task::spawn_blocking(move || {
            match LibraryScanner::scan_directory_with_profile(
                &db,
                &lib_dir,
                profile,
                max_concurrency,
            ) {
                Ok(summary) => {
                    let _ = event_tx.send(AppEvent::ScanCompleted(summary));
                }
                Err(err) => {
                    let _ = event_tx.send(AppEvent::Toast {
                        message: format!("Scan error: {}", err),
                        is_error: true,
                    });
                }
            }
        });
    }

    pub fn on_scan_completed(&mut self, summary: crate::scanner::ScanSummary) {
        self.is_scanning = false;
        let _ = self.reload_series();
        let _ = self.reload_chapters();

        if summary.new_chapters_added > 0 {
            self.set_toast(
                format!(
                    "Scanned library: {} series, {} chapters ({} added)",
                    summary.series_found, summary.chapters_found, summary.new_chapters_added
                ),
                false,
            );
        }
    }

    pub fn reload_series(&mut self) -> Result<()> {
        self.series_list = self.db.get_all_series()?;
        self.apply_filter();
        Ok(())
    }

    pub fn apply_filter(&mut self) {
        let query = self.search_query.trim().to_lowercase();
        let query_tokens: Vec<&str> = query.split_whitespace().collect();

        self.filtered_indices = self
            .series_list
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                // 1. Hidden filter: Hide (hide hidden), Show (show both), Only (show only hidden)
                match self.hidden_filter {
                    HiddenFilter::Hide => {
                        if s.series.is_hidden {
                            return false;
                        }
                    }
                    HiddenFilter::Show => {}
                    HiddenFilter::Only => {
                        if !s.series.is_hidden {
                            return false;
                        }
                    }
                }

                // 2. Type / Medium Filter (All / Manhwa / Manga / Comicbook)
                if !self
                    .type_filter
                    .matches(s.series.category.as_deref(), Some(s.series.reading_mode()))
                {
                    return false;
                }

                // 3. Status Filter
                let matches_status = match self.filter_mode {
                    FilterMode::All => true,
                    FilterMode::Unread => {
                        s.stats.completed_chapters < s.stats.total_chapters
                            || s.stats.total_chapters == 0
                    }
                    FilterMode::Downloaded => s.stats.downloaded_chapters > 0,
                    FilterMode::Ongoing => s
                        .series
                        .status
                        .as_deref()
                        .map(|st| {
                            st.eq_ignore_ascii_case("ongoing")
                                || st.eq_ignore_ascii_case("continuing")
                        })
                        .unwrap_or(false),
                    FilterMode::Completed => s
                        .series
                        .status
                        .as_deref()
                        .map(|st| st.eq_ignore_ascii_case("completed"))
                        .unwrap_or(false),
                };

                if !matches_status {
                    return false;
                }

                // 3. Search Query Tokens
                if query_tokens.is_empty() {
                    return true;
                }

                let title = s.series.title.to_lowercase();
                let sort_title = s.series.sort_title.as_deref().unwrap_or("").to_lowercase();
                let meta = s
                    .series
                    .metadata_json
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase();
                let cat = s.series.category.as_deref().unwrap_or("").to_lowercase();

                query_tokens.iter().all(|&token| {
                    title.contains(token)
                        || sort_title.contains(token)
                        || meta.contains(token)
                        || cat.contains(token)
                })
            })
            .map(|(i, _)| i)
            .collect();

        if self.filtered_indices.is_empty() {
            self.selected_series_idx = 0;
            self.series_state.select(None);
        } else {
            if self.selected_series_idx >= self.filtered_indices.len() {
                self.selected_series_idx = self.filtered_indices.len() - 1;
            }
            self.series_state.select(Some(self.selected_series_idx));
        }

        let _ = self.reload_chapters();
    }

    pub fn open_category_modal(&mut self) {
        if self.current_series().is_none() {
            self.set_toast("No series selected", true);
            return;
        }

        let mut cats = vec![
            "Manga".to_string(),
            "Manga/Action".to_string(),
            "Manga/Comedy".to_string(),
            "Manga/Romance".to_string(),
            "Manhwa".to_string(),
            "Manhwa/Action".to_string(),
            "Manhwa/Comedy".to_string(),
            "Manhwa/Romance".to_string(),
            "Comic".to_string(),
            "Comic/Action".to_string(),
            "Comic/Comedy".to_string(),
            "Comic/Romance".to_string(),
            "Action".to_string(),
            "Comedy".to_string(),
            "Romance".to_string(),
            "Uncategorized".to_string(),
        ];

        if let Ok(db_cats) = self.db.get_all_categories() {
            for c in db_cats {
                if !cats.contains(&c) {
                    cats.push(c);
                }
            }
        }

        self.available_categories = cats;
        self.category_input = self
            .current_series()
            .and_then(|s| s.series.category.clone())
            .unwrap_or_default();

        let initial_idx = if !self.category_input.is_empty() {
            self.available_categories
                .iter()
                .position(|c| c.eq_ignore_ascii_case(&self.category_input))
                .unwrap_or(0)
        } else {
            0
        };

        self.category_selected_idx = initial_idx;
        let mut category_state = ListState::default();
        category_state.select(Some(initial_idx));
        self.category_state = category_state;
        self.last_category_tap = None;
        self.input_mode = InputMode::CategoryPicker;
    }

    pub fn close_category_modal(&mut self) {
        self.input_mode = InputMode::Normal;
        self.category_modal_rect = None;
        self.category_list_rect = None;
        self.category_confirm_rect = None;
        self.category_cancel_rect = None;
        self.category_clear_rect = None;
        self.last_category_tap = None;
    }

    pub fn select_category_index(&mut self, idx: usize) {
        if idx < self.available_categories.len() {
            self.category_selected_idx = idx;
            self.category_input = self.available_categories[idx].clone();
            self.category_state.select(Some(idx));
        }
    }

    pub fn handle_category_tap(&mut self, idx: usize) -> bool {
        let now = Instant::now();
        let is_double = self
            .last_category_tap
            .is_some_and(|(t, i)| i == idx && now.duration_since(t) < Duration::from_millis(400));
        self.last_category_tap = Some((now, idx));
        is_double
    }

    pub fn category_modal_select_next(&mut self) {
        if !self.available_categories.is_empty() {
            self.category_selected_idx =
                (self.category_selected_idx + 1) % self.available_categories.len();
            self.category_input = self.available_categories[self.category_selected_idx].clone();
            self.category_state.select(Some(self.category_selected_idx));
        }
    }

    pub fn category_modal_select_prev(&mut self) {
        if !self.available_categories.is_empty() {
            if self.category_selected_idx == 0 {
                self.category_selected_idx = self.available_categories.len() - 1;
            } else {
                self.category_selected_idx -= 1;
            }
            self.category_input = self.available_categories[self.category_selected_idx].clone();
            self.category_state.select(Some(self.category_selected_idx));
        }
    }

    pub fn category_modal_push_char(&mut self, c: char) {
        self.category_input.push(c);
    }

    pub fn category_modal_pop_char(&mut self) {
        self.category_input.pop();
    }

    pub fn confirm_category_selection(&mut self) -> Result<()> {
        let cat = self.category_input.trim().to_string();
        self.close_category_modal();
        self.apply_category_to_selected(&cat)
    }

    pub fn apply_category_to_selected(&mut self, new_category: &str) -> Result<()> {
        let current = match self.current_series() {
            Some(s) => s.clone(),
            None => {
                self.set_toast("No series selected", true);
                return Ok(());
            }
        };

        let series_id = current.series.id;
        let title = &current.series.title;
        let is_hidden = current.series.is_hidden;

        // 1. Locate current series directory
        let chapters = self.db.get_chapters_for_series(series_id)?;
        let existing_file_dir = chapters
            .iter()
            .find_map(|c| c.chapter.file_path.as_deref())
            .map(Path::new)
            .filter(|p| p.exists())
            .and_then(|p| p.parent().map(|p| p.to_path_buf()));

        let cover_dir = current
            .series
            .cover_path
            .as_deref()
            .map(Path::new)
            .filter(|p| p.exists())
            .and_then(|p| p.parent().map(|p| p.to_path_buf()));

        let folder_name = existing_file_dir
            .as_ref()
            .or(cover_dir.as_ref())
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| {
                let safe_title = title.replace(' ', "_");
                if is_hidden {
                    format!(".{}", safe_title)
                } else {
                    safe_title
                }
            });

        let current_dir = existing_file_dir.or(cover_dir);

        // 2. Compute target parent directory
        let clean_cat = new_category.trim().trim_matches('/');
        let is_uncat = clean_cat.is_empty() || clean_cat.eq_ignore_ascii_case("uncategorized");

        let target_parent = if is_uncat {
            if is_hidden {
                self.config.library_dir.join(".Other")
            } else {
                self.config.library_dir.clone()
            }
        } else if is_hidden {
            self.config.library_dir.join(".Other").join(clean_cat)
        } else {
            self.config.library_dir.join(clean_cat)
        };

        let target_dir = target_parent.join(&folder_name);
        let cat_value = if is_uncat { None } else { Some(clean_cat) };

        if let Some(src_dir) = &current_dir {
            if src_dir.exists() && src_dir != &target_dir {
                if target_dir.exists() {
                    self.set_toast(
                        format!("Target directory '{:?}' already exists", target_dir),
                        true,
                    );
                    return Ok(());
                }
                std::fs::create_dir_all(&target_parent)
                    .with_context(|| format!("Failed to create directory {:?}", target_parent))?;
                std::fs::rename(src_dir, &target_dir)
                    .with_context(|| format!("Failed to move {:?} to {:?}", src_dir, target_dir))?;

                // Clean up old parent directory if empty
                if let Some(old_parent) = src_dir.parent() {
                    if old_parent != self.config.library_dir
                        && old_parent != self.config.library_dir.join(".Other")
                    {
                        let _ = std::fs::remove_dir(old_parent);
                    }
                }

                self.db.rename_series_directory_with_category(
                    series_id,
                    src_dir,
                    &target_dir,
                    is_hidden,
                    cat_value,
                )?;
            } else {
                self.db.update_series_category(series_id, cat_value)?;
            }
        } else {
            self.db.update_series_category(series_id, cat_value)?;
        }

        self.reload_series()?;
        let cat_label = cat_value.unwrap_or("Uncategorized");
        self.set_toast(
            format!("Series '{}' moved to [{}]", title, cat_label),
            false,
        );
        Ok(())
    }

    pub fn normalize_series_title(title: &str) -> String {
        let mut clean = String::with_capacity(title.len());
        let mut in_paren = 0;
        let mut in_bracket = 0;
        for c in title.chars() {
            match c {
                '(' => in_paren += 1,
                ')' => {
                    if in_paren > 0 {
                        in_paren -= 1;
                    }
                }
                '[' => in_bracket += 1,
                ']' => {
                    if in_bracket > 0 {
                        in_bracket -= 1;
                    }
                }
                _ => {
                    if in_paren == 0 && in_bracket == 0 && c.is_alphanumeric() {
                        for lc in c.to_lowercase() {
                            clean.push(lc);
                        }
                    }
                }
            }
        }
        clean
    }

    /// Finds a series that would be the same library entry as an incoming one.
    ///
    /// Identity is the title *and* the media kind: the same story may live in the
    /// library twice, once as a comic and once as a light novel, so a matching
    /// title alone must not block an add. Sub-shelves do not split a comic in two.
    /// A shared `fetch_url` always means the same series.
    /// Shelf for a series added from Labrador. Novel-only providers
    /// (novelarchive, novelping, readnovelfull, mvlempyr, freewebnovel) always
    /// shelve as Light Novel and comicbook-only providers (xoxocomic,
    /// readcomicsonline) always shelve as Comicbook whatever filter is active —
    /// the default `All` filter would otherwise file them as Manga.
    fn category_for_new_series(filter: TypeFilter, url: &str) -> Option<String> {
        if url.contains("novelarchive")
            || url.contains("novelping")
            || url.contains("readnovelfull")
            || url.contains("mvlempyr")
            || url.contains("freewebnovel")
        {
            return Some(crate::scanner::LIGHT_NOVEL_CATEGORY.to_string());
        }
        if url.contains("xoxocomic") || url.contains("readcomicsonline") {
            return Some("Comicbook".to_string());
        }
        match filter {
            TypeFilter::Manga => Some("Manga".to_string()),
            TypeFilter::Manhwa => Some("Manhwa".to_string()),
            TypeFilter::Comicbook => Some("Comicbook".to_string()),
            // A remote series is fetched as image chapters by Labrador, so
            // a light novel filter still files it under its own shelf.
            TypeFilter::LightNovel => Some(crate::scanner::LIGHT_NOVEL_CATEGORY.to_string()),
            TypeFilter::All => Some("Manga".to_string()),
        }
    }

    fn find_series_on_shelf(
        series_list: &[crate::db::models::SeriesWithStats],
        title: &str,
        category: Option<&str>,
        url: &str,
    ) -> Option<i64> {
        let wanted = crate::db::media_kind(category);
        let wanted_norm = crate::db::normalize_title(title);
        series_list.iter().find_map(|s| {
            let same_url = s.series.fetch_url.as_deref() == Some(url);
            let title_matches = if wanted_norm.is_empty() {
                s.series.title.eq_ignore_ascii_case(title)
            } else {
                crate::db::normalize_title(&s.series.title) == wanted_norm
            };
            let same_shelf =
                title_matches && crate::db::media_kind(s.series.category.as_deref()) == wanted;
            (same_url || same_shelf).then_some(s.series.id)
        })
    }

    /// Writes a minimal `series.json` into a newly created download directory
    /// when one does not already exist, so the scanner sees the canonical title
    /// (including punctuation like `:`) instead of the sanitized folder name.
    fn ensure_series_json(series_dir: &std::path::Path, title: &str, fetch_url: Option<&str>) {
        let meta_path = series_dir.join("series.json");
        if meta_path.exists() {
            return;
        }
        let mut obj = serde_json::Map::new();
        obj.insert(
            "title".to_string(),
            serde_json::Value::String(title.to_string()),
        );
        if let Some(url) = fetch_url {
            obj.insert(
                "fetch_url".to_string(),
                serde_json::Value::String(url.to_string()),
            );
        }
        let _ = std::fs::write(
            meta_path,
            serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap_or_default(),
        );
    }

    pub fn find_series_directory(&self, s: &crate::db::models::SeriesWithStats) -> Option<PathBuf> {
        let title = &s.series.title;

        // 1. Try file_path of existing chapters in this series
        if let Ok(chapters) = self.db.get_chapters_for_series(s.series.id) {
            for c in chapters {
                if let Some(fp) = &c.chapter.file_path {
                    let p = PathBuf::from(fp);
                    if let Some(parent) = p.parent() {
                        if parent.exists() && parent.starts_with(&self.config.library_dir) {
                            return Some(parent.to_path_buf());
                        }
                    }
                }
            }
        }

        // 2. Try cover_path
        if let Some(cp) = &s.series.cover_path {
            let p = PathBuf::from(cp);
            if let Some(parent) = p.parent() {
                if parent.exists() && parent.starts_with(&self.config.library_dir) {
                    return Some(parent.to_path_buf());
                }
            }
        }

        // 3. Try standard library directory paths
        let clean_name: String = title
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                _ => c,
            })
            .collect();
        let folder_name = clean_name.trim();

        let mut candidates = Vec::new();
        if let Some(cat) = &s.series.category {
            if s.series.is_hidden {
                candidates.push(
                    self.config
                        .library_dir
                        .join(".Other")
                        .join(cat)
                        .join(folder_name),
                );
            } else {
                candidates.push(self.config.library_dir.join(cat).join(folder_name));
            }
        }
        if s.series.is_hidden {
            candidates.push(
                self.config
                    .library_dir
                    .join(".Other")
                    .join("Manga")
                    .join(folder_name),
            );
            candidates.push(
                self.config
                    .library_dir
                    .join(".Other")
                    .join("Manhwa")
                    .join(folder_name),
            );
            candidates.push(self.config.library_dir.join(".Other").join(folder_name));
            candidates.push(self.config.library_dir.join("Manga").join(folder_name));
            candidates.push(self.config.library_dir.join("Manhwa").join(folder_name));
            candidates.push(self.config.library_dir.join(folder_name));
        } else {
            candidates.push(self.config.library_dir.join("Manga").join(folder_name));
            candidates.push(self.config.library_dir.join("Manhwa").join(folder_name));
            candidates.push(self.config.library_dir.join(folder_name));
            candidates.push(
                self.config
                    .library_dir
                    .join(".Other")
                    .join("Manga")
                    .join(folder_name),
            );
            candidates.push(
                self.config
                    .library_dir
                    .join(".Other")
                    .join("Manhwa")
                    .join(folder_name),
            );
            candidates.push(self.config.library_dir.join(".Other").join(folder_name));
        }

        if let Some(cand) = candidates.into_iter().find(|cand| cand.exists()) {
            return Some(cand);
        }

        // 4. Fuzzy / normalized matching across potential library locations
        // Handles cases where disk folders omit colons, punctuation, or parentheticals
        // (e.g. "Solo Leveling: Ragnarok" matching "Solo Leveling Ragnarok" or
        // "Boss’s Daughter (Official)" matching "Boss’s Daughter").
        let norm_target = Self::normalize_series_title(title);
        if norm_target.is_empty() {
            return None;
        }

        let mut search_roots = Vec::new();
        if let Some(cat) = &s.series.category {
            if s.series.is_hidden {
                search_roots.push(self.config.library_dir.join(".Other").join(cat));
            } else {
                search_roots.push(self.config.library_dir.join(cat));
            }
        }
        if s.series.is_hidden {
            search_roots.push(self.config.library_dir.join(".Other").join("Manga"));
            search_roots.push(self.config.library_dir.join(".Other").join("Manhwa"));
            search_roots.push(self.config.library_dir.join(".Other"));
            search_roots.push(self.config.library_dir.join("Manga"));
            search_roots.push(self.config.library_dir.join("Manhwa"));
            search_roots.push(self.config.library_dir.clone());
        } else {
            search_roots.push(self.config.library_dir.join("Manga"));
            search_roots.push(self.config.library_dir.join("Manhwa"));
            search_roots.push(self.config.library_dir.clone());
            search_roots.push(self.config.library_dir.join(".Other").join("Manga"));
            search_roots.push(self.config.library_dir.join(".Other").join("Manhwa"));
            search_roots.push(self.config.library_dir.join(".Other"));
        }

        for root in search_roots {
            if !root.is_dir() {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_dir() || !path.starts_with(&self.config.library_dir) {
                        continue;
                    }
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if Self::normalize_series_title(&name_str) == norm_target {
                        return Some(path);
                    }
                    // Check 1 level deeper for subcategories (e.g. .Other/Manhwa/Romance/Series)
                    if let Ok(sub_entries) = std::fs::read_dir(&path) {
                        for sub_entry in sub_entries.flatten() {
                            let sub_path = sub_entry.path();
                            if !sub_path.is_dir() || !sub_path.starts_with(&self.config.library_dir)
                            {
                                continue;
                            }
                            let sub_name = sub_entry.file_name();
                            let sub_name_str = sub_name.to_string_lossy();
                            if Self::normalize_series_title(&sub_name_str) == norm_target {
                                return Some(sub_path);
                            }
                        }
                    }
                }
            }
        }

        None
    }

    /// Toggles the publication status of the selected series (Ongoing ↔ Completed)
    pub fn toggle_series_status_selected(&mut self) -> Result<()> {
        let Some(curr) = self.current_series() else {
            return Ok(());
        };
        let series_id = curr.series.id;
        let title = curr.series.title.clone();
        let current_status = curr.series.status.as_deref().unwrap_or("Ongoing");
        let next_status = if current_status.eq_ignore_ascii_case("ongoing") {
            "Completed"
        } else {
            "Ongoing"
        };

        // 1. Update SQLite
        self.db.update_series_status(series_id, next_status)?;

        // 2. Update series.json on disk if directory exists
        let series_dir = self.find_series_directory(curr);
        if let Some(dir) = series_dir {
            let json_path = dir.join("series.json");
            let mut meta: serde_json::Value = if json_path.exists() {
                std::fs::read_to_string(&json_path)
                    .ok()
                    .and_then(|c| serde_json::from_str(&c).ok())
                    .unwrap_or_else(|| serde_json::json!({}))
            } else {
                serde_json::json!({})
            };

            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "status".to_string(),
                    serde_json::Value::String(next_status.to_string()),
                );
                if !obj.contains_key("title") {
                    obj.insert(
                        "title".to_string(),
                        serde_json::Value::String(title.clone()),
                    );
                }
            }

            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                &json_path,
                serde_json::to_string_pretty(&meta).unwrap_or_default(),
            );
        }

        self.reload_series()?;
        self.apply_filter();
        self.set_toast(
            format!("Series '{}' status marked as {}", title, next_status),
            false,
        );
        Ok(())
    }

    pub fn open_edit_series_modal(&mut self) {
        let (series_id, title, current_status, current_mode, category, fetch_url) = {
            let Some(curr) = self.current_series() else {
                return;
            };
            (
                curr.series.id,
                curr.series.title.clone(),
                curr.series
                    .status
                    .clone()
                    .unwrap_or_else(|| "Ongoing".to_string()),
                curr.series.reading_mode().to_string(),
                curr.series.category.clone().unwrap_or_default(),
                curr.series.fetch_url.clone().unwrap_or_default(),
            )
        };

        let status_idx = STATUS_OPTIONS
            .iter()
            .position(|s| s.eq_ignore_ascii_case(&current_status))
            .unwrap_or(0);
        let mode_idx = if current_mode.eq_ignore_ascii_case("webtoon") {
            1
        } else {
            0
        };

        self.edit_series_id = Some(series_id);
        self.edit_title_input = title;
        self.edit_status_idx = status_idx;
        self.edit_reading_mode_idx = mode_idx;
        self.edit_category_input = category;
        self.edit_fetch_url_input = fetch_url;
        self.edit_field_idx = 0; // Focus on Status first
        self.input_mode = InputMode::EditSeries;
    }

    pub fn close_edit_series_modal(&mut self) {
        self.edit_modal_rect = None;
        self.edit_status_rects.clear();
        self.edit_mode_rects.clear();
        self.edit_title_rect = None;
        self.edit_category_rect = None;
        self.edit_fetch_url_rect = None;
        self.edit_save_rect = None;
        self.edit_cancel_rect = None;
        self.edit_series_id = None;
        self.input_mode = InputMode::Normal;
    }

    pub fn save_edit_series_modal(&mut self) -> Result<()> {
        let Some(series_id) = self.edit_series_id else {
            self.close_edit_series_modal();
            return Ok(());
        };

        let new_status = STATUS_OPTIONS[self.edit_status_idx];
        let new_mode = MODE_OPTIONS[self.edit_reading_mode_idx];
        let new_title = self.edit_title_input.trim().to_string();
        let new_cat = self.edit_category_input.trim().to_string();
        let new_url = self.edit_fetch_url_input.trim().to_string();

        let curr_series = self
            .series_list
            .iter()
            .find(|s| s.series.id == series_id)
            .cloned();

        // 1. Update SQLite DB
        self.db.update_series_status(series_id, new_status)?;
        self.db.update_series_reading_mode(series_id, new_mode)?;
        if !new_title.is_empty() {
            self.db.update_series_title(series_id, &new_title)?;
        }
        let cat_opt = if new_cat.is_empty() {
            None
        } else {
            Some(new_cat.as_str())
        };
        self.db.update_series_category(series_id, cat_opt)?;
        if !new_url.is_empty() {
            self.db.update_series_fetch_url(series_id, &new_url)?;
        }

        // 2. If title changed, rename directory on disk if it matches old title/folder
        let mut active_dir = None;
        if let Some(ref s) = curr_series {
            let series_dir = self.find_series_directory(s);
            if let Some(dir) = series_dir {
                active_dir = Some(dir.clone());
                if !new_title.is_empty() && new_title != s.series.title {
                    let clean_name: String = new_title
                        .chars()
                        .map(|c| match c {
                            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                            _ => c,
                        })
                        .collect();
                    let new_folder_name = clean_name.trim();

                    if let Some(parent) = dir.parent() {
                        let new_dir = parent.join(new_folder_name);
                        if dir != new_dir && dir.exists() && !new_dir.exists() {
                            if let Ok(()) = std::fs::rename(&dir, &new_dir) {
                                active_dir = Some(new_dir.clone());
                                let is_hidden = s.series.is_hidden;
                                let _ = self
                                    .db
                                    .rename_series_directory(series_id, &dir, &new_dir, is_hidden);
                            }
                        }
                    }
                }
            }
        }

        // 3. Update series.json on disk in active_dir
        if let Some(dir) = active_dir {
            let json_path = dir.join("series.json");
            let mut meta: serde_json::Value = if json_path.exists() {
                std::fs::read_to_string(&json_path)
                    .ok()
                    .and_then(|c| serde_json::from_str(&c).ok())
                    .unwrap_or_else(|| serde_json::json!({}))
            } else {
                serde_json::json!({})
            };

            if let Some(obj) = meta.as_object_mut() {
                obj.insert(
                    "status".to_string(),
                    serde_json::Value::String(new_status.to_string()),
                );
                obj.insert(
                    "reading_mode".to_string(),
                    serde_json::Value::String(new_mode.to_string()),
                );
                if !new_title.is_empty() {
                    obj.insert(
                        "title".to_string(),
                        serde_json::Value::String(new_title.clone()),
                    );
                    obj.insert(
                        "name".to_string(),
                        serde_json::Value::String(new_title.clone()),
                    );
                    if let Some(sub_meta) = obj.get_mut("metadata").and_then(|m| m.as_object_mut())
                    {
                        sub_meta.insert(
                            "name".to_string(),
                            serde_json::Value::String(new_title.clone()),
                        );
                        sub_meta.insert(
                            "title".to_string(),
                            serde_json::Value::String(new_title.clone()),
                        );
                    }
                }
                if !new_cat.is_empty() {
                    obj.insert("category".to_string(), serde_json::Value::String(new_cat));
                }
                if !new_url.is_empty() {
                    obj.insert("fetch_url".to_string(), serde_json::Value::String(new_url));
                }
            }

            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                &json_path,
                serde_json::to_string_pretty(&meta).unwrap_or_default(),
            );
        }

        let display_title = if !new_title.is_empty() {
            new_title
        } else {
            "Series".to_string()
        };
        self.close_edit_series_modal();
        self.reload_series()?;
        self.apply_filter();
        self.set_toast(
            format!(
                "Series '{}' updated (status: {})",
                display_title, new_status
            ),
            false,
        );
        Ok(())
    }

    pub fn edit_series_next_field(&mut self) {
        self.edit_field_idx = (self.edit_field_idx + 1) % 6;
    }

    pub fn edit_series_prev_field(&mut self) {
        self.edit_field_idx = (self.edit_field_idx + 5) % 6;
    }

    pub fn edit_series_cycle_left(&mut self) {
        match self.edit_field_idx {
            0 => {
                self.edit_status_idx =
                    (self.edit_status_idx + STATUS_OPTIONS.len() - 1) % STATUS_OPTIONS.len();
            }
            2 => {
                self.edit_reading_mode_idx = 1 - self.edit_reading_mode_idx;
            }
            _ => {}
        }
    }

    pub fn edit_series_cycle_right(&mut self) {
        match self.edit_field_idx {
            0 => {
                self.edit_status_idx = (self.edit_status_idx + 1) % STATUS_OPTIONS.len();
            }
            2 => {
                self.edit_reading_mode_idx = 1 - self.edit_reading_mode_idx;
            }
            _ => {}
        }
    }

    pub fn edit_series_toggle_active_option(&mut self) {
        match self.edit_field_idx {
            0 => {
                self.edit_status_idx = (self.edit_status_idx + 1) % STATUS_OPTIONS.len();
            }
            1 => {
                self.edit_title_input.push(' ');
            }
            2 => {
                self.edit_reading_mode_idx = 1 - self.edit_reading_mode_idx;
            }
            3 => {
                self.edit_category_input.push(' ');
            }
            4 => {
                self.edit_fetch_url_input.push(' ');
            }
            _ => {}
        }
    }

    pub fn edit_series_push_char(&mut self, c: char) {
        match self.edit_field_idx {
            0 => match c {
                'c' | 'C' => self.edit_status_idx = 1,
                'o' | 'O' => self.edit_status_idx = 0,
                'h' | 'H' => self.edit_status_idx = 2,
                'x' | 'X' => self.edit_status_idx = 3,
                _ => {}
            },
            1 => self.edit_title_input.push(c),
            2 => match c {
                'm' | 'M' => self.edit_reading_mode_idx = 0,
                'w' | 'W' => self.edit_reading_mode_idx = 1,
                _ => {}
            },
            3 => self.edit_category_input.push(c),
            4 => self.edit_fetch_url_input.push(c),
            _ => {}
        }
    }

    pub fn edit_series_pop_char(&mut self) {
        match self.edit_field_idx {
            1 => {
                self.edit_title_input.pop();
            }
            3 => {
                self.edit_category_input.pop();
            }
            4 => {
                self.edit_fetch_url_input.pop();
            }
            _ => {}
        }
    }

    pub fn cycle_hidden_filter(&mut self) {
        self.hidden_filter = self.hidden_filter.next();
        self.apply_filter();
        let msg = match self.hidden_filter {
            HiddenFilter::Hide => "Hiding hidden series",
            HiddenFilter::Show => "Showing all series (including hidden)",
            HiddenFilter::Only => "Showing ONLY hidden series",
        };
        self.set_toast(msg, false);
    }

    pub fn toggle_show_hidden(&mut self) {
        self.cycle_hidden_filter();
    }

    pub fn toggle_selected_series_hidden(&mut self) -> Result<()> {
        let current = match self.current_series() {
            Some(s) => s.clone(),
            None => {
                self.set_toast("No series selected", true);
                return Ok(());
            }
        };

        let series_id = current.series.id;
        let title = current.series.title.clone();

        // 1. Locate current series directory
        let series_dir = self.find_series_directory(&current).unwrap_or_else(|| {
            let clean_name: String = title
                .chars()
                .map(|c| match c {
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                    _ => c,
                })
                .collect();
            let folder_name = clean_name.trim();
            if let Some(cat) = &current.series.category {
                if current.series.is_hidden {
                    self.config
                        .library_dir
                        .join(".Other")
                        .join(cat)
                        .join(folder_name)
                } else {
                    self.config.library_dir.join(cat).join(folder_name)
                }
            } else if current.series.is_hidden {
                self.config.library_dir.join(".Other").join(folder_name)
            } else {
                self.config.library_dir.join(folder_name)
            }
        });

        let folder_name = series_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        let parent_dir = series_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.config.library_dir.clone());

        let rel_path = series_dir
            .strip_prefix(&self.config.library_dir)
            .unwrap_or(&series_dir);
        let in_dot_other = rel_path.starts_with(".Other");
        let starts_with_dot = folder_name.starts_with('.');

        let (new_dir, new_is_hidden) = if in_dot_other {
            // Move out of .Other into normal library hierarchy
            let sub_rel = rel_path.strip_prefix(".Other").unwrap_or(rel_path);
            let clean_folder = folder_name.trim_start_matches('.');
            let target_parent_rel = sub_rel.parent().unwrap_or(Path::new(""));
            let target_parent = self.config.library_dir.join(target_parent_rel);
            (target_parent.join(clean_folder), false)
        } else if starts_with_dot {
            // Dot-prefixed series folder at root or subfolder -> remove dot prefix
            let clean_name = folder_name.trim_start_matches('.');
            (parent_dir.join(clean_name), false)
        } else {
            // Unhidden -> move into .Other folder structure preserving subcategory
            let target_parent = self
                .config
                .library_dir
                .join(".Other")
                .join(rel_path.parent().unwrap_or(Path::new("")));
            (target_parent.join(&folder_name), true)
        };

        if series_dir.exists() {
            if new_dir.exists() {
                let msg = format!("Cannot rename: directory '{:?}' already exists", new_dir);
                self.set_toast(msg, true);
                return Ok(());
            }
            if let Some(target_parent) = new_dir.parent() {
                std::fs::create_dir_all(target_parent)
                    .with_context(|| format!("Failed to create directory {:?}", target_parent))?;
            }
            std::fs::rename(&series_dir, &new_dir)
                .with_context(|| format!("Failed to rename {:?} to {:?}", series_dir, new_dir))?;

            // Clean up old parent directory if empty
            if let Some(old_parent) = series_dir.parent() {
                if old_parent != self.config.library_dir
                    && old_parent != self.config.library_dir.join(".Other")
                {
                    let _ = std::fs::remove_dir(old_parent);
                }
            }

            self.db
                .rename_series_directory(series_id, &series_dir, &new_dir, new_is_hidden)?;
        } else {
            self.db.update_series_hidden(series_id, new_is_hidden)?;
        }

        self.reload_series()?;
        let status_label = if new_is_hidden {
            "hidden (moved to .Other)"
        } else {
            "unhidden"
        };
        self.set_toast(
            format!("Series '{}' marked as {}", title, status_label),
            false,
        );
        Ok(())
    }

    pub fn enter_search_mode(&mut self) {
        self.input_mode = InputMode::SearchInput;
        self.active_pane = ActivePane::SeriesList;
    }

    pub fn exit_search_mode(&mut self, clear: bool) {
        self.input_mode = InputMode::Normal;
        if clear {
            self.search_query.clear();
            self.apply_filter();
        }
    }

    pub fn search_push_char(&mut self, c: char) {
        self.search_query.push(c);
        self.apply_filter();
    }

    pub fn search_pop_char(&mut self) {
        self.search_query.pop();
        self.apply_filter();
    }

    pub fn toggle_filter_mode(&mut self) {
        self.filter_mode = self.filter_mode.next();
        self.apply_filter();
        let badge = self.filter_mode.badge();
        let msg = if badge.is_empty() {
            format!("Status: {}", self.filter_mode.label())
        } else {
            format!("Status: {} [{}]", self.filter_mode.label(), badge)
        };
        self.set_toast(msg, false);
    }

    pub fn cycle_type_filter(&mut self) {
        self.type_filter = self.type_filter.next();
        self.apply_filter();
        let msg = match self.type_filter {
            TypeFilter::All => "Showing all types (Manga, Manhwa, Comicbook, Light Novel)",
            TypeFilter::Manhwa => "Filtered by type: Manhwa",
            TypeFilter::Manga => "Filtered by type: Manga",
            TypeFilter::Comicbook => "Filtered by type: Comicbook",
            TypeFilter::LightNovel => "Filtered by type: Light Novel",
        };
        self.set_toast(msg, false);
    }

    pub fn clear_search_and_filters(&mut self) {
        let had_filters = !self.search_query.is_empty()
            || self.filter_mode != FilterMode::All
            || self.type_filter != TypeFilter::All
            || self.chapter_filter != ChapterFilter::All;
        self.search_query.clear();
        self.filter_mode = FilterMode::All;
        self.type_filter = TypeFilter::All;
        self.chapter_filter = ChapterFilter::All;
        self.input_mode = InputMode::Normal;
        self.apply_filter();
        self.apply_chapter_filter();
        if had_filters {
            self.set_toast("Filters cleared", false);
        }
    }

    pub fn reload_chapters(&mut self) -> Result<()> {
        if let Some(current_series) = self.current_series() {
            self.all_chapters = self.db.get_chapters_for_series(current_series.series.id)?;
        } else {
            self.all_chapters.clear();
        }
        self.apply_chapter_filter();
        Ok(())
    }

    pub fn apply_chapter_filter(&mut self) {
        let predicate: fn(&ChapterWithProgress) -> bool = match self.chapter_filter {
            ChapterFilter::All => |_| true,
            ChapterFilter::Bookmarked => |c| c.chapter.is_bookmarked,
            ChapterFilter::Unread => |c| !c.is_completed(),
            ChapterFilter::Downloaded => |c| c.is_downloaded(),
        };
        self.chapters_list = self
            .all_chapters
            .iter()
            .filter(|c| predicate(c))
            .cloned()
            .collect();

        if self.chapters_list.is_empty() {
            self.selected_chapter_idx = 0;
            self.chapters_state.select(None);
        } else {
            if self.selected_chapter_idx >= self.chapters_list.len() {
                self.selected_chapter_idx = self.chapters_list.len() - 1;
            }
            self.chapters_state.select(Some(self.selected_chapter_idx));
        }
    }

    /// Moves the chapter cursor after the selected chapter was mutated
    /// (download deleted, marked completed, progress cleared).
    ///
    /// Step past `chapter_id` only while it is still listed: if the mutation
    /// dropped it from the active filter (e.g. the only downloaded chapter
    /// under the `Downloaded` filter), the next chapter already occupies the
    /// current index and stepping would skip it.
    fn advance_chapter_selection_after_mutation(&mut self, chapter_id: i64) {
        let still_listed = self
            .chapters_list
            .get(self.selected_chapter_idx)
            .is_some_and(|c| c.chapter.id == chapter_id);
        if still_listed && self.selected_chapter_idx + 1 < self.chapters_list.len() {
            self.selected_chapter_idx += 1;
        }
        if self.chapters_list.is_empty() {
            self.selected_chapter_idx = 0;
            self.chapters_state.select(None);
        } else {
            self.selected_chapter_idx = self.selected_chapter_idx.min(self.chapters_list.len() - 1);
            self.chapters_state.select(Some(self.selected_chapter_idx));
        }
    }

    pub fn toggle_chapter_filter(&mut self) {
        self.chapter_filter = self.chapter_filter.next();
        self.apply_chapter_filter();
        let msg = match self.chapter_filter {
            ChapterFilter::All => "Chapter filter: All chapters".to_string(),
            ChapterFilter::Bookmarked => "Chapter filter: Bookmarked only [\u{1f516}]".to_string(),
            ChapterFilter::Unread => "Chapter filter: Unread only [\u{25cb}]".to_string(),
            ChapterFilter::Downloaded => "Chapter filter: Downloaded only [\u{2b07}]".to_string(),
        };
        self.set_toast(msg, false);
    }

    pub fn toggle_bookmark_selected(&mut self) -> Result<()> {
        if let Some(chap) = self.current_chapter() {
            let chapter_id = chap.chapter.id;
            let chapter_num = chap.chapter.chapter_number;
            let is_bookmarked = self.db.toggle_chapter_bookmark(chapter_id)?;

            if let Some(entry) = self
                .all_chapters
                .iter_mut()
                .find(|c| c.chapter.id == chapter_id)
            {
                entry.chapter.is_bookmarked = is_bookmarked;
            }
            self.apply_chapter_filter();

            let msg = if is_bookmarked {
                format!(
                    "Chapter {} bookmarked [🔖]",
                    crate::db::models::format_chapter_number(chapter_num)
                )
            } else {
                format!(
                    "Chapter {} bookmark removed",
                    crate::db::models::format_chapter_number(chapter_num)
                )
            };
            self.set_toast(msg, false);
        }
        Ok(())
    }

    /// Finds the index of the chapter where the user left off:
    /// 1. The earliest uncompleted chapter in the series (in-progress or unread).
    /// 2. Defaults to 0 (first chapter) if the series is completely unread or all completed.
    pub fn find_resume_chapter_index(&self) -> usize {
        if self.chapters_list.is_empty() {
            return 0;
        }

        self.chapters_list
            .iter()
            .position(|c| !c.is_completed())
            .unwrap_or(0)
    }

    pub fn current_series(&self) -> Option<&SeriesWithStats> {
        self.filtered_indices
            .get(self.selected_series_idx)
            .and_then(|&idx| self.series_list.get(idx))
    }

    pub fn current_chapter(&self) -> Option<&ChapterWithProgress> {
        self.chapters_list.get(self.selected_chapter_idx)
    }

    pub fn clear_pending_deletes(&mut self) {
        self.pending_delete_id = None;
        self.pending_delete_chapter_id = None;
    }

    /// Selects the series at `idx` in filtered view (tap). Focuses the series pane,
    /// reloads the chapter list for it, resumes where left off, and cancels any pending delete.
    pub fn select_series_index(&mut self, idx: usize) {
        if idx >= self.filtered_indices.len() {
            return;
        }
        self.active_pane = ActivePane::SeriesList;
        self.selected_series_idx = idx;
        self.series_state.select(Some(idx));
        let _ = self.reload_chapters();
        self.selected_chapter_idx = self.find_resume_chapter_index();
        if self.chapters_list.is_empty() {
            self.chapters_state.select(None);
        } else {
            self.chapters_state.select(Some(self.selected_chapter_idx));
        }
        self.clear_pending_deletes();
    }

    /// Selects the chapter at `idx` (tap).
    pub fn select_chapter_index(&mut self, idx: usize) {
        if idx >= self.chapters_list.len() {
            return;
        }
        self.active_pane = ActivePane::ChaptersList;
        self.selected_chapter_idx = idx;
        self.chapters_state.select(Some(idx));
        self.clear_pending_deletes();
    }

    /// Registers a tap on (pane, idx); returns true when it is a double-tap on
    /// the same item (i.e. should trigger the open action).
    pub fn handle_tap(&mut self, pane: ActivePane, idx: usize) -> bool {
        let now = Instant::now();
        let is_double = self.last_tap.is_some_and(|(t, p, i)| {
            p == pane && i == idx && now.duration_since(t) < Duration::from_millis(400)
        });
        self.last_tap = Some((now, pane, idx));
        is_double
    }

    pub fn set_toast(&mut self, message: impl Into<String>, is_error: bool) {
        self.toast = Some((message.into(), is_error, Instant::now()));
    }

    pub fn check_toast_expiry(&mut self) {
        if let Some((_, _, time)) = self.toast {
            if time.elapsed() > Duration::from_secs(4) {
                self.toast = None;
            }
        }

        // Clean up any stale background tasks running for more than 120s
        self.download_jobs
            .retain(|j| j.started_at.elapsed() < Duration::from_secs(120));
    }

    /// `zz`: center the selected row in the active list, Vim style.
    pub fn center_selected(&mut self) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => {
                *self.series_state.offset_mut() = Self::center_offset(
                    self.selected_series_idx,
                    self.filtered_indices.len(),
                    self.series_view_height,
                );
            }
            ActivePane::ChaptersList => {
                *self.chapters_state.offset_mut() = Self::center_offset(
                    self.selected_chapter_idx,
                    self.chapters_list.len(),
                    self.chapters_view_height,
                );
            }
            ActivePane::ActiveDownloads => {}
        }
    }

    /// First visible row that puts `selected` in the middle of `height` rows,
    /// clamped so the list never scrolls past its end (as Vim's `zz` does).
    fn center_offset(selected: usize, len: usize, height: usize) -> usize {
        if height == 0 {
            return 0;
        }
        selected
            .saturating_sub(height / 2)
            .min(len.saturating_sub(height))
    }

    pub fn next_item(&mut self) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => {
                if !self.filtered_indices.is_empty() {
                    self.selected_series_idx =
                        (self.selected_series_idx + 1) % self.filtered_indices.len();
                    self.series_state.select(Some(self.selected_series_idx));
                    let _ = self.reload_chapters();
                    self.selected_chapter_idx = self.find_resume_chapter_index();
                    if self.chapters_list.is_empty() {
                        self.chapters_state.select(None);
                    } else {
                        self.chapters_state.select(Some(self.selected_chapter_idx));
                    }
                }
            }
            ActivePane::ChaptersList => {
                if !self.chapters_list.is_empty() {
                    self.selected_chapter_idx =
                        (self.selected_chapter_idx + 1) % self.chapters_list.len();
                    self.chapters_state.select(Some(self.selected_chapter_idx));
                }
            }
            ActivePane::ActiveDownloads => {}
        }
    }

    /// `g`: jump to the top (first item) of the active list.
    pub fn jump_list_top(&mut self) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => self.select_series_index(0),
            ActivePane::ChaptersList => self.select_chapter_index(0),
            ActivePane::ActiveDownloads => {}
        }
    }

    /// `G`: jump to the bottom (last item) of the active list.
    pub fn jump_list_bottom(&mut self) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => {
                if !self.filtered_indices.is_empty() {
                    self.select_series_index(self.filtered_indices.len() - 1);
                }
            }
            ActivePane::ChaptersList => {
                if !self.chapters_list.is_empty() {
                    self.select_chapter_index(self.chapters_list.len() - 1);
                }
            }
            ActivePane::ActiveDownloads => {}
        }
    }

    /// `ctrl+d` / `ctrl+f`: scroll down by a fixed amount of items.
    pub fn page_down(&mut self, amount: usize) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => {
                if !self.filtered_indices.is_empty() {
                    let new_idx =
                        (self.selected_series_idx + amount).min(self.filtered_indices.len() - 1);
                    self.select_series_index(new_idx);
                }
            }
            ActivePane::ChaptersList => {
                if !self.chapters_list.is_empty() {
                    let new_idx =
                        (self.selected_chapter_idx + amount).min(self.chapters_list.len() - 1);
                    self.select_chapter_index(new_idx);
                }
            }
            ActivePane::ActiveDownloads => {}
        }
    }

    /// `ctrl+u` / `ctrl+b`: scroll up by a fixed amount of items.
    pub fn page_up(&mut self, amount: usize) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => {
                if !self.filtered_indices.is_empty() {
                    let new_idx = self.selected_series_idx.saturating_sub(amount);
                    self.select_series_index(new_idx);
                }
            }
            ActivePane::ChaptersList => {
                if !self.chapters_list.is_empty() {
                    let new_idx = self.selected_chapter_idx.saturating_sub(amount);
                    self.select_chapter_index(new_idx);
                }
            }
            ActivePane::ActiveDownloads => {}
        }
    }

    pub fn prev_item(&mut self) {
        self.clear_pending_deletes();
        match self.active_pane {
            ActivePane::SeriesList => {
                if !self.filtered_indices.is_empty() {
                    if self.selected_series_idx == 0 {
                        self.selected_series_idx = self.filtered_indices.len() - 1;
                    } else {
                        self.selected_series_idx -= 1;
                    }
                    self.series_state.select(Some(self.selected_series_idx));
                    let _ = self.reload_chapters();
                    self.selected_chapter_idx = self.find_resume_chapter_index();
                    if self.chapters_list.is_empty() {
                        self.chapters_state.select(None);
                    } else {
                        self.chapters_state.select(Some(self.selected_chapter_idx));
                    }
                }
            }
            ActivePane::ChaptersList => {
                if !self.chapters_list.is_empty() {
                    if self.selected_chapter_idx == 0 {
                        self.selected_chapter_idx = self.chapters_list.len() - 1;
                    } else {
                        self.selected_chapter_idx -= 1;
                    }
                    self.chapters_state.select(Some(self.selected_chapter_idx));
                }
            }
            ActivePane::ActiveDownloads => {}
        }
    }

    pub fn switch_pane_forward(&mut self) {
        self.clear_pending_deletes();
        self.active_pane = match self.active_pane {
            ActivePane::SeriesList => ActivePane::ChaptersList,
            ActivePane::ChaptersList => {
                if !self.download_jobs.is_empty() {
                    ActivePane::ActiveDownloads
                } else {
                    ActivePane::SeriesList
                }
            }
            ActivePane::ActiveDownloads => ActivePane::SeriesList,
        };
    }

    pub fn switch_pane_backward(&mut self) {
        self.clear_pending_deletes();
        self.active_pane = match self.active_pane {
            ActivePane::SeriesList => {
                if !self.download_jobs.is_empty() {
                    ActivePane::ActiveDownloads
                } else {
                    ActivePane::ChaptersList
                }
            }
            ActivePane::ChaptersList => ActivePane::SeriesList,
            ActivePane::ActiveDownloads => ActivePane::ChaptersList,
        };
    }

    /// Primary action on selected item (e.g. Enter key)
    pub fn handle_enter_action(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        match self.active_pane {
            ActivePane::SeriesList => {
                if let Some(s) = self.current_series() {
                    let title = s.series.title.clone();
                    if self.chapter_filter != ChapterFilter::All {
                        self.chapter_filter = ChapterFilter::All;
                        self.apply_chapter_filter();
                    }
                    if self.chapters_list.is_empty() {
                        self.set_toast(format!("No chapters found for '{}'", title), false);
                        return Ok(());
                    }
                    self.selected_chapter_idx = self.find_resume_chapter_index();
                    self.chapters_state.select(Some(self.selected_chapter_idx));
                    self.read_or_fetch_selected(tui, event_handler)?;
                }
            }
            ActivePane::ChaptersList => {
                self.read_or_fetch_selected(tui, event_handler)?;
            }
            ActivePane::ActiveDownloads => {}
        }
        Ok(())
    }

    /// Opens a plain-text chapter in the user's editor.
    ///
    /// The editor owns the reading position, so all that is recorded is "this
    /// chapter was opened": an in-progress row for unread chapters, and never an
    /// un-completion of one already finished. Marking it read stays manual.
    fn read_text_chapter(
        &mut self,
        chapter_id: i64,
        chapter_num: f64,
        file_path: &Path,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        info!(
            chapter_id,
            chapter_num,
            file = ?file_path,
            viewer = %self.editor_runner.command_for(file_path),
            "Suspending TUI to open text chapter in editor"
        );

        self.set_toast(
            format!(
                "Opening Chapter {} in {}...",
                chapter_num,
                self.editor_runner.command_for(file_path)
            ),
            false,
        );

        // 1. Suspend background event stream and TUI terminal mode
        event_handler.suspend();
        tui.suspend()?;

        // 2. Hand the chapter to the editor and wait for it to exit
        let result = self.editor_runner.open_and_wait(file_path);

        // 3. Resume TUI terminal mode and fresh background event stream
        tui.resume()?;
        event_handler.resume();

        match result {
            Ok(()) => {
                self.db.mark_chapter_opened(chapter_id)?;
                self.reload_chapters()?;
                self.reload_series()?;
                self.advance_chapter_selection_after_mutation(chapter_id);
                self.set_toast(
                    format!("Chapter {} opened — press m to mark it read", chapter_num),
                    false,
                );
            }
            Err(err) => {
                error!(chapter_id, error = %err, "Editor launch failed");
                self.set_toast(format!("Editor error: {}", err), true);
            }
        }

        Ok(())
    }

    /// Reading Loop execution with Continuum integration.
    /// If the chapter is not downloaded, triggers Labrador fetch automatically.
    pub fn read_or_fetch_selected(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        let current_chap = match self.current_chapter() {
            Some(chap) => chap.clone(),
            None => {
                self.set_toast("No chapter selected", false);
                return Ok(());
            }
        };

        let file_exists = current_chap
            .chapter
            .file_path
            .as_ref()
            .map(|p| Path::new(p).exists())
            .unwrap_or(false);

        if !file_exists {
            // Chapter is not downloaded yet -> Trigger Labrador fetching for this chapter
            let chap_num = current_chap.chapter.chapter_number;
            let chap_url = current_chap.chapter.fetch_url.clone();
            return self.download_chapter_by_number(chap_num, chap_url, tui, event_handler);
        }

        let file_path = PathBuf::from(current_chap.chapter.file_path.as_ref().unwrap());
        let last_page = current_chap.last_page();
        let chapter_id = current_chap.chapter.id;
        let chapter_num = current_chap.chapter.chapter_number;

        // Plain-text chapters (light novels) are read in $EDITOR, not Continuum.
        if LibraryScanner::is_text_chapter(&file_path) {
            return self.read_text_chapter(chapter_id, chapter_num, &file_path, tui, event_handler);
        }

        let (series_id, series_mode) = self
            .current_series()
            .map(|s| (Some(s.series.id), s.series.reading_mode().to_string()))
            .unwrap_or((None, "webtoon".to_string()));

        let series_title = self
            .current_series()
            .map(|s| s.series.title.clone())
            .unwrap_or_else(|| "Unknown Series".to_string());

        crate::debug_history::DebugHistory::record(
            &crate::debug_history::DebugHistory::default_path(),
            &series_title,
            chapter_num,
            &file_path,
            last_page,
        );

        info!(
            chapter_id,
            chapter_num,
            file = ?file_path,
            last_page,
            mode = %series_mode,
            "Suspending TUI to spawn Continuum reader"
        );

        self.set_toast(
            format!(
                "Reading Chapter {} in Continuum ({} mode)...",
                chapter_num, series_mode
            ),
            false,
        );

        // 1. Suspend background event stream and TUI terminal mode
        event_handler.suspend();
        tui.suspend()?;

        // 2. Launch Continuum child process & wait for stdout exit payload
        let result =
            self.continuum_runner
                .spawn_and_wait(&file_path, last_page, Some(&series_mode));

        // 3. Resume TUI terminal mode and fresh background event stream
        tui.resume()?;
        event_handler.resume();

        // 4. Handle exit payload, update SQLite progress, and display completion message
        match result {
            Ok(payload) => {
                crate::debug_history::DebugHistory::record(
                    &crate::debug_history::DebugHistory::default_path(),
                    &series_title,
                    chapter_num,
                    &file_path,
                    payload.last_page,
                );

                info!(
                    chapter_id,
                    last_page = payload.last_page,
                    completed = payload.completed,
                    mode = ?payload.mode,
                    "Continuum closed. Updating SQLite progress table."
                );

                // Update series reading mode if returned from Continuum
                if let Some(new_mode) = &payload.mode {
                    if let Some(sid) = series_id {
                        let _ = self.db.update_series_reading_mode(sid, new_mode);
                    }
                }

                // Persist progress for every chapter the reader actually
                // touched; fall back to the legacy single-chapter contract
                // when chapters is absent.
                let mut completed_downloads: Vec<(i64, Option<String>)> = Vec::new();
                let updated = match payload.chapters.as_ref().filter(|c| !c.is_empty()) {
                    Some(chapters) => {
                        let mut n = 0usize;
                        for entry in chapters {
                            let cid = self.db.apply_chapter_progress(
                                Path::new(&entry.file),
                                entry.last_page,
                                entry.completed,
                            )?;
                            if entry.completed {
                                completed_downloads
                                    .push((cid, Some(entry.file.to_string_lossy().to_string())));
                            }
                            n += 1;
                        }
                        n
                    }
                    None => {
                        self.db.upsert_progress(
                            chapter_id,
                            payload.last_page,
                            payload.completed,
                        )?;
                        if payload.completed {
                            completed_downloads
                                .push((chapter_id, Some(file_path.to_string_lossy().to_string())));
                        }
                        1
                    }
                };
                self.delete_read_downloads(&completed_downloads);
                self.reload_chapters()?;
                self.reload_series()?;
                if self.active_pane == ActivePane::SeriesList {
                    self.selected_chapter_idx = self.find_resume_chapter_index();
                    if !self.chapters_list.is_empty() {
                        self.chapters_state.select(Some(self.selected_chapter_idx));
                    }
                }

                let mut status_msg = payload.completion_message(chapter_num);
                if updated > 1 {
                    status_msg = format!("{} · {} chapters updated", status_msg, updated);
                }
                self.set_toast(status_msg, false);
            }
            Err(err) => {
                error!(error = %err, "Error executing Continuum");
                self.set_toast(format!("Continuum error: {}", err), true);
            }
        }

        Ok(())
    }

    /// Returns the active Labrador provider selection for this library:
    /// prefers the selection persisted in the library's SQLite database,
    /// falling back to `[labrador].providers` in `config.toml` if unset.
    fn active_labrador_providers(&self) -> Vec<String> {
        if let Ok(Some(saved)) = self.db.get_labrador_providers() {
            if !saved.is_empty() {
                return saved;
            }
        }
        self.config.labrador.providers.clone()
    }

    /// Remembers the provider set checked in Labrador's provider screen in this
    /// library's SQLite database so `config.toml` stays untouched (friendly to
    /// dotfiles/source control). No-op when nothing changed.
    fn remember_providers(&mut self, providers: &[String]) {
        if providers.is_empty() || providers == self.active_labrador_providers().as_slice() {
            return;
        }
        match self.db.set_labrador_providers(providers) {
            Ok(()) => {
                info!(providers = ?providers, "Saved Labrador provider selection to library database")
            }
            Err(err) => {
                warn!(error = %err, "Failed to save Labrador provider selection");
                self.set_toast(format!("Providers not saved: {}", err), true);
            }
        }
    }

    /// Checks whether current series has a fetch_url associated.
    /// If not, suspends Dewey and runs Labrador interactive series selector.
    /// Updates series table in SQLite upon selection.
    pub fn ensure_series_fetch_url(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<Option<String>> {
        let (series_id, series_title, series_url) = match self.current_series() {
            Some(s) => (
                s.series.id,
                s.series.title.clone(),
                s.series.fetch_url.clone(),
            ),
            None => return Ok(None),
        };

        if let Some(url) = series_url {
            return Ok(Some(url));
        }

        info!(series_id, %series_title, "No fetch_url for series; launching Labrador TUI selector");
        event_handler.suspend();
        tui.suspend()?;
        let saved_providers = self.active_labrador_providers();
        let select_res = self
            .labrador_runner
            .spawn_interactive_select_series(Some(&series_title), &saved_providers);
        tui.resume()?;
        event_handler.resume();

        match select_res {
            Ok(Some(info)) => {
                self.remember_providers(&info.providers);
                let url = info.url.clone();
                info!(series_id, %series_title, %url, "Selected series URL; updating SQLite");
                self.db.update_series_fetch_url(series_id, &url)?;
                if let Some(s) = self
                    .series_list
                    .iter_mut()
                    .find(|s| s.series.id == series_id)
                {
                    s.series.fetch_url = Some(url.clone());
                }

                if self.chapters_list.is_empty() {
                    if let Ok(remote_chaps) = self.labrador_runner.fetch_series_chapters(&url) {
                        let now = chrono::Utc::now();
                        let _ = self.db.update_series_chapters_checked_at(series_id, now);
                        if let Some(s) = self
                            .series_list
                            .iter_mut()
                            .find(|s| s.series.id == series_id)
                        {
                            s.series.chapters_checked_at = Some(now);
                        }

                        let placeholders = crate::runner::labrador::remote_chapters(&remote_chaps);
                        let _ = self
                            .db
                            .batch_insert_placeholder_chapters(series_id, &placeholders);
                        let _ = self.reload_chapters();
                    }
                }

                self.set_toast(format!("Associated URL with '{}'", series_title), false);
                Ok(Some(url))
            }
            Ok(None) => {
                self.set_toast("Series selection cancelled", false);
                Ok(None)
            }
            Err(err) => {
                error!(series_id, %series_title, %err, "Failed to launch Labrador selector");
                self.set_toast(format!("Labrador selector error: {}", err), true);
                Ok(None)
            }
        }
    }

    /// Launches Labrador's interactive TUI to search across providers and add a new series
    /// to Dewey's SQLite database and library directory.
    pub fn add_new_series(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        info!("Launching Labrador TUI to search and add a new series");
        event_handler.suspend();
        tui.suspend()?;
        let saved_providers = self.active_labrador_providers();
        let select_res = self
            .labrador_runner
            .spawn_interactive_select_series(None, &saved_providers);
        tui.resume()?;
        event_handler.resume();

        match select_res {
            Ok(Some(info)) => {
                self.remember_providers(&info.providers);
                info!(%info.title, %info.url, ?info.provider, "Selected series from Labrador");

                // 1. Determine category and reading mode
                let category = Self::category_for_new_series(self.type_filter, &info.url);
                let reading_mode = if info.url.contains("mangakatana")
                    || info.url.contains("weebcentral")
                    || info.url.contains("mangadistrict")
                    || info.url.contains("xoxocomic")
                    || info.url.contains("readcomicsonline")
                {
                    "manga"
                } else {
                    "webtoon"
                };

                // 2. Check if the series already exists. Identity is the title *and*
                //    the shelf: a manhwa and a light novel may share a title, and
                //    they must be able to sit side by side.
                let existing_id = Self::find_series_on_shelf(
                    &self.series_list,
                    &info.title,
                    category.as_deref(),
                    &info.url,
                );

                if let Some(id) = existing_id {
                    // Re-adding is also how a scanned entry gets its fetch URL:
                    // attach the selection instead of dropping it, so future
                    // downloads land on the existing entry rather than forking
                    // a duplicate that only holds the fetched chapters.
                    if let Some(s) = self.series_list.iter().find(|s| s.series.id == id) {
                        if s.series.fetch_url.is_none() {
                            self.db.update_series_fetch_url(id, &info.url)?;
                            if let Some(s) = self.series_list.iter_mut().find(|s| s.series.id == id)
                            {
                                s.series.fetch_url = Some(info.url.clone());
                            }
                        }
                    }
                    if let Some(pos) = self.series_list.iter().position(|s| s.series.id == id) {
                        self.selected_series_idx = pos;
                        let _ = self.reload_chapters();
                    }
                    self.set_toast(format!("Series '{}' already in library", info.title), false);
                    return Ok(());
                }

                // 3. Insert series into SQLite
                let series_id = self.db.insert_or_get_series_full(
                    &info.title,
                    None,
                    false,
                    category.as_deref(),
                )?;
                self.db.update_series_fetch_url(series_id, &info.url)?;
                self.db
                    .update_series_reading_mode(series_id, reading_mode)?;

                // 4. Create series folder on disk & write series.json
                let clean_name: String = info
                    .title
                    .chars()
                    .map(|c| match c {
                        '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                        _ => c,
                    })
                    .collect();
                let folder_name = clean_name.trim();

                let series_dir = if let Some(cat) = &category {
                    self.config.library_dir.join(cat).join(folder_name)
                } else {
                    self.config.library_dir.join(folder_name)
                };

                let _ = std::fs::create_dir_all(&series_dir);
                let series_json = serde_json::json!({
                    "title": info.title,
                    "fetch_url": info.url,
                    "provider": info.provider,
                    "reading_mode": reading_mode,
                });
                let _ = std::fs::write(
                    series_dir.join("series.json"),
                    serde_json::to_string_pretty(&series_json).unwrap_or_default(),
                );

                // 5. Fetch full remote chapter list from Labrador and record placeholder chapters
                let mut chapter_count_msg = String::new();
                match self.labrador_runner.fetch_series_chapters(&info.url) {
                    Ok(remote_chaps) => {
                        let now = chrono::Utc::now();
                        let _ = self.db.update_series_chapters_checked_at(series_id, now);
                        let count = remote_chaps.len();
                        chapter_count_msg = format!(" ({} chapters)", count);
                        let placeholders = crate::runner::labrador::remote_chapters(&remote_chaps);
                        if let Ok(inserted) = self
                            .db
                            .batch_insert_placeholder_chapters(series_id, &placeholders)
                        {
                            info!(
                                series_id,
                                count = inserted,
                                "Inserted placeholder chapters into SQLite"
                            );
                        }
                    }
                    Err(err) => {
                        warn!(%err, "Could not fetch initial chapter listing from provider");
                    }
                }

                // 6. Reload series list and select the newly added series
                self.reload_series()?;
                if let Some(pos) = self
                    .series_list
                    .iter()
                    .position(|s| s.series.id == series_id)
                {
                    self.selected_series_idx = pos;
                    let _ = self.reload_chapters();
                }

                self.set_toast(
                    format!("Added '{}'{} to library", info.title, chapter_count_msg),
                    false,
                );
                Ok(())
            }
            Ok(None) => {
                self.set_toast("Series addition cancelled", false);
                Ok(())
            }
            Err(err) => {
                error!(%err, "Failed to launch Labrador selector for new series");
                self.set_toast(format!("Labrador selector error: {}", err), true);
                Ok(())
            }
        }
    }

    fn spawn_chapter_fetch(
        &mut self,
        series_id: i64,
        series_title: &str,
        chapter_number: f64,
        fetch_url: Option<String>,
        series_dir: PathBuf,
        toast_prefix: Option<&str>,
    ) -> bool {
        if self.download_jobs.iter().any(|j| {
            j.series_id == series_id && (j.chapter_number - chapter_number).abs() < f64::EPSILON
        }) {
            self.set_toast(
                format!(
                    "Chapter {} is already being fetched",
                    crate::db::models::format_chapter_number(chapter_number)
                ),
                false,
            );
            return false;
        }

        let task_id = self.labrador_runner.spawn_fetch(
            self.event_tx.clone(),
            series_id,
            series_title.to_string(),
            chapter_number,
            fetch_url,
            Some(series_dir),
        );

        self.download_jobs.push(DownloadJob {
            task_id,
            series_id,
            series_title: series_title.to_string(),
            chapter_number,
            started_at: Instant::now(),
        });

        let prefix = toast_prefix.unwrap_or("Fetching");
        self.set_toast(
            format!(
                "{} '{}' Ch. {} with Labrador in background...",
                prefix, series_title, chapter_number
            ),
            false,
        );

        true
    }

    /// Downloads a specific chapter number for current series.
    pub fn download_chapter_by_number(
        &mut self,
        chapter_number: f64,
        chap_url: Option<String>,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        let curr = match self.current_series() {
            Some(s) => s.clone(),
            None => {
                self.set_toast("No series selected", true);
                return Ok(());
            }
        };

        let series_id = curr.series.id;
        let series_title = curr.series.title.clone();
        let series_dir = self.find_series_directory(&curr).unwrap_or_else(|| {
            let clean_name: String = series_title
                .chars()
                .map(|c| match c {
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                    _ => c,
                })
                .collect();
            let folder_name = clean_name.trim();
            if let Some(cat) = &curr.series.category {
                if curr.series.is_hidden {
                    self.config
                        .library_dir
                        .join(".Other")
                        .join(cat)
                        .join(folder_name)
                } else {
                    self.config.library_dir.join(cat).join(folder_name)
                }
            } else if curr.series.is_hidden {
                self.config.library_dir.join(".Other").join(folder_name)
            } else {
                self.config.library_dir.join(folder_name)
            }
        });
        let _ = std::fs::create_dir_all(&series_dir);

        let series_url = if curr.series.fetch_url.is_none() && chap_url.is_none() {
            match self.ensure_series_fetch_url(tui, event_handler)? {
                Some(url) => Some(url),
                None => return Ok(()),
            }
        } else {
            curr.series.fetch_url.clone()
        };

        let effective_url = chap_url.or(series_url);
        self.spawn_chapter_fetch(
            series_id,
            &series_title,
            chapter_number,
            effective_url,
            series_dir,
            None,
        );
        Ok(())
    }

    /// Resolves the next unread chapter in reading sequence that is not yet downloaded locally.
    /// Returns Some((chapter_number, fetch_url)) if an undownloaded unread chapter exists.
    pub fn resolve_next_unread_chapter_to_download(&self) -> Option<(f64, Option<String>)> {
        self.all_chapters
            .iter()
            .find(|c| !c.is_completed() && !c.is_downloaded())
            .map(|c| (c.chapter.chapter_number, c.chapter.fetch_url.clone()))
    }

    /// Resolves the next chapter number to fetch for the current series:
    /// 1. The first chapter in `chapters_list` where `!is_downloaded()` (missing on disk)
    /// 2. If `chapters_list` is empty, starts at Chapter 1.0
    /// 3. If all existing chapters are already downloaded, targets (max_chapter + 1.0)
    #[allow(dead_code)]
    pub fn resolve_next_missing_chapter_number(&self) -> (f64, Option<String>) {
        if let Some(missing) = self.chapters_list.iter().find(|c| !c.is_downloaded()) {
            return (
                missing.chapter.chapter_number,
                missing.chapter.fetch_url.clone(),
            );
        }

        if self.chapters_list.is_empty() {
            return (1.0, None);
        }

        let max_chap = self
            .chapters_list
            .iter()
            .map(|c| c.chapter.chapter_number)
            .fold(0.0, f64::max);

        (max_chap + 1.0, None)
    }

    /// Spawns an asynchronous Labrador fetch for the latest unread chapter.
    /// If all unread chapters are already downloaded or no unread chapters exist,
    /// checks if the chapter list is stale (for ongoing series), refreshes remote chapters,
    /// and attempts to download newly discovered chapters.
    pub fn download_selected_chapter(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        let curr = match self.current_series() {
            Some(s) => s.clone(),
            None => {
                self.set_toast("No series selected", true);
                return Ok(());
            }
        };

        let series_id = curr.series.id;
        let series_title = curr.series.title.clone();

        // 1. Resolve exact series directory on disk
        let series_dir = self.find_series_directory(&curr).unwrap_or_else(|| {
            let clean_name: String = series_title
                .chars()
                .map(|c| match c {
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                    _ => c,
                })
                .collect();
            let folder_name = clean_name.trim();
            if let Some(cat) = &curr.series.category {
                if curr.series.is_hidden {
                    self.config
                        .library_dir
                        .join(".Other")
                        .join(cat)
                        .join(folder_name)
                } else {
                    self.config.library_dir.join(cat).join(folder_name)
                }
            } else if curr.series.is_hidden {
                self.config.library_dir.join(".Other").join(folder_name)
            } else {
                self.config.library_dir.join(folder_name)
            }
        });
        let _ = std::fs::create_dir_all(&series_dir);
        Self::ensure_series_json(&series_dir, &series_title, curr.series.fetch_url.as_deref());

        // 2. If in chapter list pane, prioritize the selected chapter!
        if self.active_pane == ActivePane::ChaptersList && !self.chapters_list.is_empty() {
            if let Some(c) = self.current_chapter() {
                let chapter_number = c.chapter.chapter_number;
                let chap_url = c.chapter.fetch_url.clone();

                let series_url = if curr.series.fetch_url.is_none() && chap_url.is_none() {
                    match self.ensure_series_fetch_url(tui, event_handler)? {
                        Some(url) => Some(url),
                        None => return Ok(()), // User cancelled
                    }
                } else {
                    curr.series.fetch_url.clone()
                };

                let effective_url = chap_url.or(series_url);
                self.spawn_chapter_fetch(
                    series_id,
                    &series_title,
                    chapter_number,
                    effective_url,
                    series_dir,
                    None,
                );
                return Ok(());
            }
        }

        // 3. Check if we already have an unread chapter that needs to be downloaded locally
        if let Some((chapter_number, chap_url)) = self.resolve_next_unread_chapter_to_download() {
            let series_url = if curr.series.fetch_url.is_none() && chap_url.is_none() {
                match self.ensure_series_fetch_url(tui, event_handler)? {
                    Some(url) => Some(url),
                    None => return Ok(()), // User cancelled
                }
            } else {
                curr.series.fetch_url.clone()
            };

            let effective_url = chap_url.or(series_url);
            self.spawn_chapter_fetch(
                series_id,
                &series_title,
                chapter_number,
                effective_url,
                series_dir,
                None,
            );
            return Ok(());
        }

        // 3. No undownloaded unread chapters exist in current list.
        // Check if the series is ongoing.
        if !curr.series.is_ongoing() {
            self.set_toast(
                format!("'{}' is completed; no new chapters to fetch", series_title),
                false,
            );
            return Ok(());
        }

        // Check if the chapter list is stale.
        let stale_hours = self.config.chapter_stale_hours;
        if !curr.series.is_chapter_list_stale(stale_hours) {
            let last_checked_str = if let Some(last_time) = curr.series.chapters_checked_at {
                let elapsed = chrono::Utc::now().signed_duration_since(last_time);
                if elapsed.num_hours() > 0 {
                    format!("checked {}h ago", elapsed.num_hours())
                } else {
                    format!("checked {}m ago", elapsed.num_minutes().max(1))
                }
            } else {
                "recently checked".to_string()
            };

            let msg = if self.all_chapters.iter().any(|c| !c.is_completed()) {
                format!(
                    "Chapter list is up to date ({}). All available unread chapters already downloaded.",
                    last_checked_str
                )
            } else {
                format!(
                    "Chapter list is up to date ({}). All chapters read.",
                    last_checked_str
                )
            };
            self.set_toast(msg, false);
            return Ok(());
        }

        // 4. Chapter list is stale: query remote provider for new chapters
        let series_url = if let Some(url) = curr.series.fetch_url.clone() {
            url
        } else {
            match self.ensure_series_fetch_url(tui, event_handler)? {
                Some(url) => url,
                None => return Ok(()), // User cancelled
            }
        };

        self.set_toast(
            format!(
                "Checking '{}' for new chapters with Labrador...",
                series_title
            ),
            false,
        );

        match self.labrador_runner.fetch_series_chapters(&series_url) {
            Ok(remote_chaps) => {
                let now = chrono::Utc::now();
                let _ = self.db.update_series_chapters_checked_at(series_id, now);
                if let Some(s) = self
                    .series_list
                    .iter_mut()
                    .find(|s| s.series.id == series_id)
                {
                    s.series.chapters_checked_at = Some(now);
                }

                let placeholders = crate::runner::labrador::remote_chapters(&remote_chaps);

                let _ = self
                    .db
                    .batch_insert_placeholder_chapters(series_id, &placeholders);
                let _ = self.reload_chapters();
                let _ = self.reload_series();

                // Attempt to download the newly discovered unread chapter
                if let Some((chapter_number, chap_url)) =
                    self.resolve_next_unread_chapter_to_download()
                {
                    let effective_url = chap_url.or(Some(series_url));
                    self.spawn_chapter_fetch(
                        series_id,
                        &series_title,
                        chapter_number,
                        effective_url,
                        series_dir,
                        Some("Found new chapter! Fetching"),
                    );
                } else {
                    self.set_toast(
                        format!(
                            "'{}' chapter list is up to date (no new chapters released)",
                            series_title
                        ),
                        false,
                    );
                }
            }
            Err(err) => {
                error!(series_id, %series_title, %err, "Failed to fetch remote chapters for stale series");
                self.set_toast(format!("Failed to check for new chapters: {}", err), true);
            }
        }

        Ok(())
    }

    /// Triggers download for the next un-downloaded chapter in current series.
    /// Pressing D on a series with no URL opens Labrador TUI immediately to resolve it.
    #[allow(dead_code)]
    pub fn download_next_unread_chapter(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        self.download_selected_chapter(tui, event_handler)
    }

    /// Opens the selected series folder (or focused downloaded chapter file in
    /// TUI file managers that support file highlighting) using the configured
    /// `file_manager` or the system default (`xdg-open` / `open`).
    pub fn open_selected_location(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        let Some(series) = self.current_series().cloned() else {
            self.set_toast("No series selected", true);
            return Ok(());
        };

        let selected_file = if self.active_pane == ActivePane::ChaptersList {
            self.current_chapter()
                .and_then(|c| c.chapter.file_path.as_deref())
                .map(PathBuf::from)
                .filter(|p| p.exists())
        } else {
            None
        };

        let series_dir = selected_file
            .as_deref()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .or_else(|| self.find_series_directory(&series));

        let Some(dir) = series_dir.filter(|p| p.exists()) else {
            self.set_toast(
                format!("No local folder found for '{}'", series.series.title),
                true,
            );
            return Ok(());
        };

        let target = self
            .file_manager_runner
            .target_for(&dir, selected_file.as_deref());
        let cmd_name = self.file_manager_runner.command().to_string();

        if self.file_manager_runner.is_tui() {
            event_handler.suspend();
            tui.suspend()?;
            let res = self.file_manager_runner.open_tui_and_wait(&target);
            tui.resume()?;
            event_handler.resume();
            res?;
            // User may have moved, renamed, or deleted files in the TUI manager.
            self.set_toast(
                format!("Closed {} — rescanning library...", cmd_name),
                false,
            );
            self.spawn_background_scan();
        } else {
            self.file_manager_runner.open_detached(&target)?;
            self.set_toast(format!("Opened {} in {}", dir.display(), cmd_name), false);
        }

        Ok(())
    }

    /// Launches Labrador's interactive TUI directly into the chapter listing for the current series,
    /// allowing the user to select and download multiple chapters concurrently.
    pub fn open_series_in_labrador(
        &mut self,
        tui: &mut Tui,
        event_handler: &mut EventHandler,
    ) -> Result<()> {
        let curr = match self.current_series() {
            Some(s) => s.clone(),
            None => {
                self.set_toast("No series selected", true);
                return Ok(());
            }
        };

        let series_id = curr.series.id;
        let series_title = curr.series.title.clone();
        let series_url = curr.series.fetch_url.clone();

        // If the series has no URL, prompt to resolve it first
        let series_url = if let Some(url) = series_url {
            url
        } else {
            match self.ensure_series_fetch_url(tui, event_handler)? {
                Some(url) => url,
                None => return Ok(()), // User cancelled
            }
        };

        // Determine destination folder for downloads: use find_series_directory to find the EXACT directory!
        let series_dir = self.find_series_directory(&curr).unwrap_or_else(|| {
            let clean_name: String = series_title
                .chars()
                .map(|c| match c {
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                    _ => c,
                })
                .collect();
            let folder_name = clean_name.trim();
            if let Some(cat) = &curr.series.category {
                if curr.series.is_hidden {
                    self.config
                        .library_dir
                        .join(".Other")
                        .join(cat)
                        .join(folder_name)
                } else {
                    self.config.library_dir.join(cat).join(folder_name)
                }
            } else if curr.series.is_hidden {
                self.config.library_dir.join(".Other").join(folder_name)
            } else {
                self.config.library_dir.join(folder_name)
            }
        });
        let _ = std::fs::create_dir_all(&series_dir);
        Self::ensure_series_json(&series_dir, &series_title, Some(&series_url));

        event_handler.suspend();
        tui.suspend()?;
        let res = self.labrador_runner.spawn_interactive_chapters(
            &series_url,
            Some(&series_title),
            Some(&series_dir),
        );
        tui.resume()?;
        event_handler.resume();

        if let Err(err) = res {
            error!(series_id, %series_title, %err, "Failed to launch Labrador chapters");
            self.set_toast(format!("Labrador error: {}", err), true);
        } else {
            self.set_toast("Resumed Dewey; scanning for downloaded chapters...", false);
            self.spawn_background_scan();
            let _ = self.reload_chapters();
        }

        Ok(())
    }

    /// Deletes the selected series. Requires a second `Shift+Delete` press on the same
    /// series to confirm; any navigation clears the pending confirmation.
    pub fn request_delete_selected(&mut self) {
        let current_series = self.current_series().cloned();
        let current_id = current_series.as_ref().map(|s| s.series.id);

        let id = match current_id {
            Some(id) => id,
            None => {
                self.set_toast("No series selected to delete", false);
                return;
            }
        };

        // Second press on the same series -> confirm and delete.
        if self.pending_delete_id == Some(id) {
            self.clear_pending_deletes();

            // 1. Remove physical files/directory on disk if within library_dir
            if let Some(ref curr_s) = current_series {
                if let Some(s_dir) = self.find_series_directory(curr_s) {
                    if s_dir.exists()
                        && s_dir.starts_with(&self.config.library_dir)
                        && s_dir != self.config.library_dir
                        && s_dir != self.config.library_dir.join(".Other")
                        && s_dir != self.config.library_dir.join("Manga")
                        && s_dir != self.config.library_dir.join("Manhwa")
                    {
                        if let Err(err) = std::fs::remove_dir_all(&s_dir) {
                            self.set_toast(
                                format!("Failed to delete series directory: {}", err),
                                true,
                            );
                            return;
                        }

                        // Clean up parent directory if empty
                        if let Some(parent) = s_dir.parent() {
                            if parent != self.config.library_dir
                                && parent != self.config.library_dir.join(".Other")
                                && parent != self.config.library_dir.join("Manga")
                                && parent != self.config.library_dir.join("Manhwa")
                            {
                                let _ = std::fs::remove_dir(parent);
                            }
                        }
                    }
                }
            }

            // 2. Clean up any in-memory download jobs for this series
            self.download_jobs.retain(|j| j.series_id != id);

            // 3. Remove record from database (cascades to chapters and progress)
            let series_title = current_series
                .as_ref()
                .map(|s| s.series.title.clone())
                .unwrap_or_default();

            match self.db.delete_series(id) {
                Ok(()) => {
                    self.active_pane = ActivePane::SeriesList;
                    let _ = self.reload_series();
                    let _ = self.reload_chapters();
                    self.set_toast(format!("Series '{}' deleted", series_title), false);
                }
                Err(err) => self.set_toast(format!("Failed to delete series: {}", err), true),
            }
        } else {
            self.clear_pending_deletes();
            self.pending_delete_id = Some(id);
            if let Some(ref s) = current_series {
                self.set_toast(
                    format!("Press Shift+Delete again to delete '{}'", s.series.title),
                    false,
                );
            }
        }
    }

    /// Removes the on-disk download backing a chapter and reports whether a file
    /// or directory was actually removed. Never removes the series directory itself.
    fn delete_chapter_download(&self, file_path: Option<&str>) -> Result<bool> {
        let Some(fp) = file_path else {
            return Ok(false);
        };
        let p = Path::new(fp);
        if !p.exists() {
            return Ok(false);
        }

        // Safety check: never remove the series directory itself
        if let Some(curr_s) = self.current_series() {
            if let Some(s_dir) = self.find_series_directory(curr_s) {
                if p == s_dir {
                    anyhow::bail!("Cannot delete series directory as chapter");
                }
            }
        }

        if p.is_dir() {
            std::fs::remove_dir_all(p)?;
        } else {
            std::fs::remove_file(p)?;
        }
        Ok(true)
    }

    /// Removes the downloaded archive for each completed chapter when
    /// `delete_after_read` is enabled, keeping chapter records, progress, and
    /// bookmarks. Returns how many downloads were removed.
    fn delete_read_downloads(&mut self, entries: &[(i64, Option<String>)]) -> usize {
        if !self.config.delete_after_read {
            return 0;
        }
        let mut removed = 0;
        for (chapter_id, file_path) in entries {
            match self.delete_chapter_download(file_path.as_deref()) {
                Ok(false) => {}
                Ok(true) => {
                    if let Err(err) = self.db.clear_chapter_file_path(*chapter_id) {
                        error!(chapter_id = *chapter_id, %err, "Failed to clear chapter file_path");
                        continue;
                    }
                    removed += 1;
                }
                Err(err) => {
                    error!(chapter_id = *chapter_id, %err, "Failed to delete read chapter download");
                }
            }
        }
        removed
    }

    /// Deletes the selected chapter. Requires a second `Delete` press on the same
    /// Requests deletion of the downloaded file (.cbz / directory) for the selected chapter.
    /// Requires pressing Delete twice on the same chapter to confirm; any navigation clears
    /// the pending confirmation. The chapter entry, reading progress, and bookmarks are preserved.
    pub fn request_delete_chapter(&mut self) {
        let chap = match self.current_chapter() {
            Some(c) => c.clone(),
            None => {
                self.set_toast("No chapter selected to delete", false);
                return;
            }
        };

        if self.active_pane != ActivePane::ChaptersList {
            self.active_pane = ActivePane::ChaptersList;
        }

        let chapter_id = chap.chapter.id;
        let chapter_number = chap.chapter.chapter_number;
        let file_path_opt = chap.chapter.file_path.clone();

        if self.pending_delete_chapter_id.is_some()
            && self.pending_delete_chapter_id == Some(chapter_id)
        {
            self.clear_pending_deletes();

            // 1. Remove physical file/directory if it exists on disk
            if let Err(err) = self.delete_chapter_download(file_path_opt.as_deref()) {
                self.set_toast(format!("Failed to delete chapter file: {}", err), true);
                return;
            }

            // 2. Clear file_path in database (preserves chapter record, progress, and bookmarks)
            if let Err(err) = self.db.clear_chapter_file_path(chapter_id) {
                self.set_toast(format!("Failed to update chapter: {}", err), true);
                return;
            }

            // 3. Clean up any in-memory download job for this chapter
            if let Some(curr_s) = self.current_series() {
                let s_id = curr_s.series.id;
                self.download_jobs.retain(|j| {
                    !(j.series_id == s_id
                        && (j.chapter_number - chapter_number).abs() < f64::EPSILON)
                });
            }

            // 4. Reload chapters and series stats
            let _ = self.reload_chapters();
            let _ = self.reload_series();

            // 5. Move selection to the next chapter, mirroring mark-completed
            self.advance_chapter_selection_after_mutation(chapter_id);

            self.set_toast(
                format!(
                    "Deleted download for Chapter {}",
                    crate::db::models::format_chapter_number(chapter_number)
                ),
                false,
            );
        } else {
            if file_path_opt.is_none() {
                self.clear_pending_deletes();
                self.set_toast(
                    format!(
                        "Chapter {} is not downloaded",
                        crate::db::models::format_chapter_number(chapter_number)
                    ),
                    false,
                );
                return;
            }

            self.clear_pending_deletes();
            self.pending_delete_chapter_id = Some(chapter_id);
            self.set_toast(
                format!(
                    "Press Delete again to delete download for Ch. {}",
                    chapter_number
                ),
                false,
            );
        }
    }

    /// Toggles reading mode (Webtoon <-> Manga) for the selected series.
    pub fn toggle_reading_mode_selected(&mut self) -> Result<()> {
        if let Some(s) = self.current_series() {
            let series_id = s.series.id;
            let current_mode = s.series.reading_mode();
            let new_mode = if current_mode == "manga" {
                "webtoon"
            } else {
                "manga"
            };
            self.db.update_series_reading_mode(series_id, new_mode)?;
            self.reload_series()?;

            let display_name = match new_mode {
                "manga" => "Manga (Horizontal)",
                _ => "Webtoon (Vertical)",
            };
            self.set_toast(format!("Reading mode set to {}", display_name), false);
        } else {
            self.set_toast("No series selected", true);
        }
        Ok(())
    }

    /// Toggle chapter completed / uncompleted status for the selected chapter, or mark series completed if series pane is active.
    pub fn toggle_completed_selected(&mut self) -> Result<()> {
        if self.active_pane == ActivePane::SeriesList {
            let series_info = self
                .current_series()
                .map(|s| (s.series.id, s.series.title.clone()));
            if let Some((series_id, title)) = series_info {
                self.db.mark_series_completed(series_id)?;
                self.reload_chapters()?;
                self.reload_series()?;

                // Use the unfiltered list: mark_series_completed affects every
                // chapter, not only those visible under the active filter.
                let entries: Vec<(i64, Option<String>)> = self
                    .all_chapters
                    .iter()
                    .map(|c| (c.chapter.id, c.chapter.file_path.clone()))
                    .collect();
                if self.delete_read_downloads(&entries) > 0 {
                    let _ = self.reload_chapters();
                    let _ = self.reload_series();
                }

                self.set_toast(format!("Series '{}' marked completed [✓]", title), false);

                // Automatically move down to the next series in the list
                if !self.filtered_indices.is_empty()
                    && self.selected_series_idx + 1 < self.filtered_indices.len()
                {
                    self.selected_series_idx += 1;
                    self.series_state.select(Some(self.selected_series_idx));
                    self.selected_chapter_idx = 0;
                    let _ = self.reload_chapters();
                }
            }
            return Ok(());
        }

        if let Some(chap) = self.current_chapter() {
            let chapter_id = chap.chapter.id;
            let chapter_num = chap.chapter.chapter_number;
            let chapter_file = chap.chapter.file_path.clone();
            let is_now_completed = self.db.toggle_completed(chapter_id)?;
            self.reload_chapters()?;
            self.reload_series()?;

            if is_now_completed {
                self.delete_read_downloads(&[(chapter_id, chapter_file)]);
                self.reload_chapters()?;
            }

            let msg = if is_now_completed {
                format!(
                    "Chapter {} marked completed [✓]",
                    crate::db::models::format_chapter_number(chapter_num)
                )
            } else {
                format!(
                    "Chapter {} marked uncompleted",
                    crate::db::models::format_chapter_number(chapter_num)
                )
            };
            self.set_toast(msg, false);

            // Automatically move down to the next chapter in the list if marked completed
            if is_now_completed {
                self.advance_chapter_selection_after_mutation(chapter_id);
            }
        }
        Ok(())
    }

    /// Clears reading progress (page 0, uncompleted), marking chapter or series as unread.
    pub fn clear_progress_selected(&mut self) {
        if self.active_pane == ActivePane::SeriesList {
            let series_info = self
                .current_series()
                .map(|s| (s.series.id, s.series.title.clone()));
            if let Some((series_id, title)) = series_info {
                let _ = self.db.mark_series_unread(series_id);
                let _ = self.reload_chapters();
                let _ = self.reload_series();
                self.set_toast(format!("Series '{}' marked as unread", title), false);

                // Automatically move down to the next series in the list
                if !self.filtered_indices.is_empty()
                    && self.selected_series_idx + 1 < self.filtered_indices.len()
                {
                    self.selected_series_idx += 1;
                    self.series_state.select(Some(self.selected_series_idx));
                    self.selected_chapter_idx = 0;
                    let _ = self.reload_chapters();
                }
            }
            return;
        }

        if let Some(chap) = self.current_chapter() {
            let chapter_id = chap.chapter.id;
            let chapter_num = chap.chapter.chapter_number;
            match self.db.delete_progress(chapter_id) {
                Ok(()) => {
                    let _ = self.reload_chapters();
                    let _ = self.reload_series();
                    self.set_toast(
                        format!(
                            "Chapter {} marked as unread",
                            crate::db::models::format_chapter_number(chapter_num)
                        ),
                        false,
                    );

                    // Automatically move down to the next chapter in the list
                    self.advance_chapter_selection_after_mutation(chapter_id);
                }
                Err(err) => self.set_toast(format!("Failed to clear progress: {}", err), true),
            }
        }
    }

    pub fn on_download_started(
        &mut self,
        task_id: u64,
        series_id: i64,
        series_title: String,
        chapter_number: f64,
    ) {
        if !self.download_jobs.iter().any(|j| j.task_id == task_id) {
            self.download_jobs.push(DownloadJob {
                task_id,
                series_id,
                series_title,
                chapter_number,
                started_at: Instant::now(),
            });
        }
    }

    pub fn on_download_success(&mut self, payload: DownloadSuccessPayload) -> Result<()> {
        self.download_jobs.retain(|j| j.task_id != payload.task_id);

        let path_str = payload.file_path.to_string_lossy().to_string();
        let chapter_id = self.db.record_chapter_download(
            payload.series_id,
            payload.chapter_number,
            &path_str,
            payload.page_count,
            payload.fetch_url.as_deref(),
        )?;

        // If Labrador returned an updated chapter fetch_url, update it
        if let Some(url) = &payload.fetch_url {
            let _ = self.db.update_chapter_fetch_url(chapter_id, url);
        }

        // If Labrador returned an updated series-level fetch_url, update it
        if let Some(series_url) = &payload.series_fetch_url {
            let _ = self
                .db
                .update_series_fetch_url(payload.series_id, series_url);
        }

        self.reload_chapters()?;
        self.reload_series()?;

        let msg = match (payload.fetch_url, payload.series_fetch_url) {
            (Some(url), _) => format!(
                "Downloaded Ch. {} (Saved source URL: {})",
                payload.chapter_number, url
            ),
            _ => format!(
                "Downloaded Chapter {} successfully!",
                payload.chapter_number
            ),
        };

        self.set_toast(msg, false);
        Ok(())
    }

    pub fn on_download_failed(
        &mut self,
        task_id: u64,
        series_title: String,
        chapter_number: f64,
        error: String,
    ) {
        self.download_jobs.retain(|j| j.task_id != task_id);
        self.set_toast(
            format!(
                "Download failed for {} Ch. {}: {}",
                series_title, chapter_number, error
            ),
            true,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Database;
    use tokio::sync::mpsc;

    static TEST_LIB_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn test_app() -> App {
        let db = Database::in_memory().unwrap();
        db.seed_sample_data_if_empty().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let id = TEST_LIB_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let test_lib =
            std::env::temp_dir().join(format!("dewey_test_lib_{}_{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&test_lib);
        let cfg = Config {
            auto_scan_on_startup: false, // no tokio runtime in tests
            library_dir: test_lib,
            ..Default::default()
        };
        App::new(cfg, db, tx).unwrap()
    }

    #[test]
    fn remember_providers_persists_in_library_db_without_touching_config_toml() {
        let mut app = test_app();
        let id = TEST_LIB_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cfg_path =
            std::env::temp_dir().join(format!("dewey_cfg_{}_{}.toml", std::process::id(), id));
        std::fs::write(&cfg_path, "sentinel").unwrap();
        app.config.source_path = Some(cfg_path.clone());
        app.config.labrador.providers = vec!["mangakatana".to_string()];

        // Before anything is saved in the DB, config.toml acts as fallback.
        assert_eq!(
            app.active_labrador_providers(),
            vec!["mangakatana".to_string()]
        );

        let chosen = vec!["weebcentral".to_string(), "webtoons".to_string()];
        app.remember_providers(&chosen);

        // Saved in the library DB, never rewriting config.toml.
        assert_eq!(app.active_labrador_providers(), chosen);
        assert_eq!(
            app.db.get_labrador_providers().unwrap(),
            Some(chosen.clone())
        );
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            "sentinel",
            "config.toml must not be modified when remembering providers"
        );

        // An empty set (user cancelled / Labrador reported none) is ignored.
        app.remember_providers(&[]);
        assert_eq!(app.active_labrador_providers(), chosen);

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn tap_selects_and_double_tap_detects() {
        let mut app = test_app();
        assert!(app.series_list.len() >= 2);

        app.select_series_index(1);
        assert_eq!(app.selected_series_idx, 1);
        assert_eq!(app.active_pane, ActivePane::SeriesList);

        // Out-of-range tap is ignored.
        app.select_series_index(999);
        assert_eq!(app.selected_series_idx, 1);

        // Chapter selection works and updates the active pane.
        app.select_chapter_index(0);
        assert_eq!(app.selected_chapter_idx, 0);
        assert_eq!(app.active_pane, ActivePane::ChaptersList);

        // First tap: not a double-tap; immediate repeat on same item: double.
        assert!(!app.handle_tap(ActivePane::ChaptersList, 0));
        assert!(app.handle_tap(ActivePane::ChaptersList, 0));
        // Different item (or pane) resets the window.
        assert!(!app.handle_tap(ActivePane::ChaptersList, 1));
    }

    #[test]
    fn jump_list_top_and_bottom() {
        let mut app = test_app();
        assert!(app.series_list.len() >= 2);

        app.jump_list_bottom();
        assert_eq!(app.selected_series_idx, app.series_list.len() - 1);
        app.jump_list_top();
        assert_eq!(app.selected_series_idx, 0);

        // Same for the chapters pane.
        app.select_series_index(1);
        assert!(!app.chapters_list.is_empty());
        app.active_pane = ActivePane::ChaptersList;

        app.jump_list_bottom();
        assert_eq!(app.selected_chapter_idx, app.chapters_list.len() - 1);
        app.jump_list_top();
        assert_eq!(app.selected_chapter_idx, 0);
    }

    #[test]
    fn center_selected_survives_a_render() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        app.active_pane = ActivePane::ChaptersList;
        let mut terminal = Terminal::new(TestBackend::new(120, 11)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let len = app.chapters_list.len();
        let view = app.chapters_view_height;
        assert!(view > 0 && view + 2 <= len, "view {view} of {len}");

        // A row that can genuinely sit mid-screen (not clamped by the list end).
        let selected = len / 2;
        app.select_chapter_index(selected);
        app.center_selected();
        let centered = app.chapters_state.offset();
        assert_eq!(centered, selected - view / 2);

        // Redrawing must not undo the centering.
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.chapters_state.offset(), centered);

        // The selected row is drawn on the middle line of the table's rows,
        // which is one border + one header row below the pane's top.
        let rect = app.chapters_rect.expect("chapters pane rect");
        let selected_row = rect.y + 2 + (selected - centered) as u16;
        let width = terminal.backend().buffer().area.width as usize;
        let row_text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .enumerate()
            .filter(|(i, _)| i / width == selected_row as usize)
            .map(|(_, c)| c.symbol())
            .collect();
        assert!(
            row_text.contains(&format!(
                "Ch. {}",
                crate::db::models::format_chapter_number(
                    app.chapters_list[selected].chapter.chapter_number
                )
            )),
            "row {selected_row}: {row_text:?}"
        );
        assert!(row_text.contains('▶'), "selected row must be highlighted");
    }

    #[test]
    fn center_offset_centers_and_clamps_to_list_end() {
        assert_eq!(App::center_offset(0, 100, 10), 0);
        assert_eq!(App::center_offset(50, 100, 10), 45);
        // Near the end the list cannot scroll past its last screen.
        assert_eq!(App::center_offset(99, 100, 10), 90);
        // Taller viewport than list, and nothing rendered yet.
        assert_eq!(App::center_offset(2, 3, 20), 0);
        assert_eq!(App::center_offset(5, 10, 0), 0);
    }

    #[test]
    fn center_selected_scrolls_the_active_pane() {
        let mut app = test_app();
        app.select_series_index(0);
        app.active_pane = ActivePane::ChaptersList;
        let len = app.chapters_list.len();
        assert!(len > 4, "seed data should give more than one screen");

        // Whole list fits: the offset stays at the top.
        app.chapters_view_height = len + 2;
        app.select_chapter_index(len - 1);
        app.center_selected();
        assert_eq!(app.chapters_state.offset(), 0);

        // Short viewport: the selected row ends up on the middle line.
        app.chapters_view_height = 3;
        app.select_chapter_index(len - 1);
        app.center_selected();
        assert_eq!(app.chapters_state.offset(), len - 3);

        // Series pane is centered the same way.
        app.active_pane = ActivePane::SeriesList;
        app.series_view_height = 1;
        app.jump_list_bottom();
        app.center_selected();
        assert_eq!(app.series_state.offset(), app.filtered_indices.len() - 1);
    }

    #[test]
    fn test_toggle_reading_mode_selected() {
        let mut app = test_app();
        assert_eq!(
            app.current_series().unwrap().series.reading_mode(),
            "webtoon"
        );

        app.toggle_reading_mode_selected().unwrap();
        assert_eq!(app.current_series().unwrap().series.reading_mode(), "manga");

        app.toggle_reading_mode_selected().unwrap();
        assert_eq!(
            app.current_series().unwrap().series.reading_mode(),
            "webtoon"
        );
    }

    #[test]
    fn test_search_query_filtering() {
        let mut app = test_app();
        let total = app.series_list.len();
        assert!(total >= 2);
        assert_eq!(app.filtered_indices.len(), total);

        // Enter search mode and type query
        app.enter_search_mode();
        assert_eq!(app.input_mode, InputMode::SearchInput);

        app.search_push_char('s');
        app.search_push_char('o');
        app.search_push_char('l');
        app.search_push_char('o');
        assert_eq!(app.search_query, "solo");
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.current_series().unwrap().series.title, "Solo Leveling");

        // Backspace
        app.search_pop_char();
        app.search_pop_char();
        app.search_pop_char();
        app.search_pop_char();
        assert_eq!(app.search_query, "");
        assert_eq!(app.filtered_indices.len(), total);

        // Exit search mode with clear
        app.search_push_char('z');
        app.search_push_char('z');
        assert_eq!(app.filtered_indices.len(), 0);
        assert!(app.current_series().is_none());

        app.exit_search_mode(true);
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.search_query, "");
        assert_eq!(app.filtered_indices.len(), total);
    }

    #[test]
    fn test_filter_modes_cycle_and_clear() {
        let mut app = test_app();
        let total = app.series_list.len();

        assert_eq!(app.filter_mode, FilterMode::All);
        app.toggle_filter_mode();
        assert_eq!(app.filter_mode, FilterMode::Unread);

        app.toggle_filter_mode();
        assert_eq!(app.filter_mode, FilterMode::Downloaded);

        app.toggle_filter_mode();
        assert_eq!(app.filter_mode, FilterMode::Ongoing);

        app.toggle_filter_mode();
        assert_eq!(app.filter_mode, FilterMode::Completed);

        app.toggle_filter_mode();
        assert_eq!(app.filter_mode, FilterMode::All);
        assert_eq!(app.filtered_indices.len(), total);

        // Test clear_search_and_filters
        app.search_push_char('t');
        app.toggle_filter_mode();
        assert!(!app.search_query.is_empty());
        assert_ne!(app.filter_mode, FilterMode::All);

        app.clear_search_and_filters();
        assert_eq!(app.search_query, "");
        assert_eq!(app.filter_mode, FilterMode::All);
        assert_eq!(app.type_filter, TypeFilter::All);
        assert_eq!(app.filtered_indices.len(), total);
    }

    #[test]
    fn test_series_filter_downloaded() {
        let mut app = test_app();
        let total = app.series_list.len();
        assert_eq!(total, 2);

        // In test_app():
        // Solo Leveling has 2 downloaded chapters (> 0).
        // Chainsaw Man has 0 downloaded chapters.
        let csm = app
            .series_list
            .iter()
            .find(|s| s.series.title == "Chainsaw Man")
            .unwrap();
        let solo = app
            .series_list
            .iter()
            .find(|s| s.series.title == "Solo Leveling")
            .unwrap();
        assert_eq!(csm.stats.downloaded_chapters, 0);
        assert_eq!(solo.stats.downloaded_chapters, 2);
        let csm_id = csm.series.id;

        // Cycle to Downloaded filter
        app.toggle_filter_mode(); // -> Unread
        assert_eq!(app.filter_mode, FilterMode::Unread);
        app.toggle_filter_mode(); // -> Downloaded
        assert_eq!(app.filter_mode, FilterMode::Downloaded);

        // Only Solo Leveling should match
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.current_series().unwrap().series.title, "Solo Leveling");

        // Now record a download for Chainsaw Man
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_series_filter_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let csm_file = temp_dir.join("csm_01.cbz");
        std::fs::write(&csm_file, b"content").unwrap();

        app.db
            .record_chapter_download(csm_id, 1.0, csm_file.to_str().unwrap(), Some(20), None)
            .unwrap();
        app.reload_series().unwrap();

        // Now both should match under Downloaded filter
        assert_eq!(app.filter_mode, FilterMode::Downloaded);
        assert_eq!(app.filtered_indices.len(), 2);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_type_filter_cycle_and_matching() {
        let mut app = test_app();
        let total = app.series_list.len();

        // Tag first series as "Manhwa/Action", second as "Manga/Comedy"
        let id1 = app.series_list[0].series.id;
        let id2 = app.series_list[1].series.id;
        app.db
            .update_series_category(id1, Some("Manhwa/Action"))
            .unwrap();
        app.db
            .update_series_category(id2, Some("Manga/Comedy"))
            .unwrap();
        app.reload_series().unwrap();

        // 1. Default: TypeFilter::All
        assert_eq!(app.type_filter, TypeFilter::All);
        assert_eq!(app.filtered_indices.len(), total);

        // 2. Cycle to Manhwa -> should match only id1
        app.cycle_type_filter();
        assert_eq!(app.type_filter, TypeFilter::Manhwa);
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.current_series().unwrap().series.id, id1);

        // 3. Cycle to Manga -> should match only id2
        app.cycle_type_filter();
        assert_eq!(app.type_filter, TypeFilter::Manga);
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.current_series().unwrap().series.id, id2);

        // 4. Cycle to Comicbook -> 0 matches in sample test
        app.cycle_type_filter();
        assert_eq!(app.type_filter, TypeFilter::Comicbook);
        assert_eq!(app.filtered_indices.len(), 0);

        // 5. Cycle to Light Novel -> 0 matches in sample test
        app.cycle_type_filter();
        assert_eq!(app.type_filter, TypeFilter::LightNovel);
        assert_eq!(app.filtered_indices.len(), 0);

        // 6. Cycle back to All
        app.cycle_type_filter();
        assert_eq!(app.type_filter, TypeFilter::All);
        assert_eq!(app.filtered_indices.len(), total);
    }

    #[test]
    fn test_light_novel_type_filter() {
        let mut app = test_app();
        let id = app.series_list[0].series.id;
        app.db
            .update_series_category(id, Some("Light Novel"))
            .unwrap();
        app.reload_series().unwrap();

        app.type_filter = TypeFilter::LightNovel;
        app.apply_filter();
        assert_eq!(app.filtered_indices.len(), 1);
        assert_eq!(app.current_series().unwrap().series.id, id);

        // Shelves that merely contain a novel are matched through the path too.
        assert!(TypeFilter::LightNovel.matches(Some("Light Novel/Isekai"), None));
        assert!(TypeFilter::LightNovel.matches(Some("Novels"), None));
        assert!(!TypeFilter::LightNovel.matches(Some("Manga"), None));
        assert!(!TypeFilter::LightNovel.matches(None, Some("webtoon")));
    }

    #[test]
    fn test_hidden_series_filter_and_toggle() {
        let mut app = test_app();
        let total = app.series_list.len();

        // Mark first series as hidden in DB
        let first_id = app.series_list[0].series.id;
        app.db.update_series_hidden(first_id, true).unwrap();
        app.reload_series().unwrap();

        // 1. By default HiddenFilter::Hide -> 1 fewer series in filtered_indices
        assert_eq!(app.hidden_filter, HiddenFilter::Hide);
        assert_eq!(app.filtered_indices.len(), total - 1);

        // 2. Cycle to HiddenFilter::Show -> now all series are visible
        app.cycle_hidden_filter();
        assert_eq!(app.hidden_filter, HiddenFilter::Show);
        assert_eq!(app.filtered_indices.len(), total);

        // 3. Cycle to HiddenFilter::Only -> only hidden series (1 series)
        app.cycle_hidden_filter();
        assert_eq!(app.hidden_filter, HiddenFilter::Only);
        assert_eq!(app.filtered_indices.len(), 1);

        // 4. Cycle back to HiddenFilter::Hide -> hidden series filtered out again
        app.cycle_hidden_filter();
        assert_eq!(app.hidden_filter, HiddenFilter::Hide);
        assert_eq!(app.filtered_indices.len(), total - 1);
    }

    #[test]
    fn test_toggle_selected_series_hidden_moves_to_dot_other() {
        let temp_lib =
            std::env::temp_dir().join(format!("dewey_app_hidden_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_lib);
        std::fs::create_dir_all(&temp_lib).unwrap();

        let series_dir = temp_lib.join("Manga").join("My_Manga");
        std::fs::create_dir_all(&series_dir).unwrap();
        let ch_path = series_dir.join("c001.cbz");
        std::fs::write(&ch_path, b"dummy").unwrap();

        let db = Database::in_memory().unwrap();
        let series_id = db
            .insert_or_get_series_full("My Manga", None, false, Some("Manga"))
            .unwrap();
        db.record_chapter_download(series_id, 1.0, ch_path.to_str().unwrap(), Some(10), None)
            .unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let cfg = Config {
            library_dir: temp_lib.clone(),
            auto_scan_on_startup: false,
            ..Default::default()
        };
        let mut app = App::new(cfg, db, tx).unwrap();
        app.hidden_filter = HiddenFilter::Show;
        app.reload_series().unwrap();

        assert_eq!(app.series_list.len(), 1);
        assert!(!app.series_list[0].series.is_hidden);
        assert!(series_dir.exists());

        // 1. Toggle to hidden -> moved into .Other/Manga/My_Manga
        app.toggle_selected_series_hidden().unwrap();
        let hidden_dir = temp_lib.join(".Other").join("Manga").join("My_Manga");
        assert!(hidden_dir.exists());
        assert!(!series_dir.exists());
        assert!(app.series_list[0].series.is_hidden);

        let chapters = app.db.get_chapters_for_series(series_id).unwrap();
        assert_eq!(
            chapters[0].chapter.file_path.as_deref(),
            Some(hidden_dir.join("c001.cbz").to_str().unwrap())
        );

        // 2. Toggle back to unhidden -> moved back to Manga/My_Manga
        app.toggle_selected_series_hidden().unwrap();
        assert!(series_dir.exists());
        assert!(!hidden_dir.exists());
        assert!(!app.series_list[0].series.is_hidden);

        let chapters = app.db.get_chapters_for_series(series_id).unwrap();
        assert_eq!(
            chapters[0].chapter.file_path.as_deref(),
            Some(series_dir.join("c001.cbz").to_str().unwrap())
        );

        let _ = std::fs::remove_dir_all(&temp_lib);
    }

    #[test]
    fn test_apply_category_moves_directory_and_updates_db() {
        let temp_lib =
            std::env::temp_dir().join(format!("dewey_app_cat_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_lib);
        std::fs::create_dir_all(&temp_lib).unwrap();

        let initial_series_dir = temp_lib.join("Solo_Leveling");
        std::fs::create_dir_all(&initial_series_dir).unwrap();
        let ch_path = initial_series_dir.join("c001.cbz");
        std::fs::write(&ch_path, b"dummy").unwrap();

        let db = Database::in_memory().unwrap();
        let series_id = db
            .insert_or_get_series_full("Solo Leveling", None, false, None)
            .unwrap();
        db.record_chapter_download(series_id, 1.0, ch_path.to_str().unwrap(), Some(10), None)
            .unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let cfg = Config {
            library_dir: temp_lib.clone(),
            auto_scan_on_startup: false,
            ..Default::default()
        };
        let mut app = App::new(cfg, db, tx).unwrap();

        assert_eq!(app.series_list.len(), 1);
        assert_eq!(app.series_list[0].series.category, None);
        assert!(initial_series_dir.exists());

        // 1. Move to "Manhwa/Action"
        app.apply_category_to_selected("Manhwa/Action").unwrap();

        let target_dir = temp_lib.join("Manhwa").join("Action").join("Solo_Leveling");
        assert!(target_dir.exists());
        assert!(!initial_series_dir.exists());

        let series = app.db.get_all_series().unwrap();
        assert_eq!(series[0].series.category.as_deref(), Some("Manhwa/Action"));

        let chapters = app.db.get_chapters_for_series(series_id).unwrap();
        assert_eq!(
            chapters[0].chapter.file_path.as_deref(),
            Some(target_dir.join("c001.cbz").to_str().unwrap())
        );

        // 2. Search matches category "action"
        app.search_query = "action".to_string();
        app.apply_filter();
        assert_eq!(app.filtered_indices.len(), 1);

        app.search_query = "romance".to_string();
        app.apply_filter();
        assert_eq!(app.filtered_indices.len(), 0);

        let _ = std::fs::remove_dir_all(&temp_lib);
    }

    #[test]
    fn test_category_modal_touch_and_selection() {
        let mut app = test_app();
        assert!(app.series_list.len() >= 2);

        // Open modal
        app.open_category_modal();
        assert_eq!(app.input_mode, InputMode::CategoryPicker);
        assert_eq!(app.category_input, "Manga/Action");
        assert_eq!(app.category_selected_idx, 1);

        // Select next category
        app.category_modal_select_next();
        assert_eq!(app.category_selected_idx, 2);
        assert_eq!(app.category_input, "Manga/Comedy");

        // Touch selection via select_category_index
        let manhwa_idx = app
            .available_categories
            .iter()
            .position(|c| c == "Manhwa")
            .unwrap();
        app.select_category_index(manhwa_idx);
        assert_eq!(app.category_selected_idx, manhwa_idx);
        assert_eq!(app.category_input, "Manhwa");

        // Tap handling & double-tap
        assert!(!app.handle_category_tap(manhwa_idx));
        assert!(app.handle_category_tap(manhwa_idx));

        // Close modal
        app.close_category_modal();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.category_modal_rect.is_none());
    }

    #[test]
    fn test_chapter_and_series_completion_and_unread_advance_cursor() {
        let mut app = test_app();
        app.filter_mode = FilterMode::All;
        app.apply_filter();
        app.select_series_index(0);

        // 1. Chapter completion advances cursor
        app.active_pane = ActivePane::ChaptersList;
        app.selected_chapter_idx = 0;
        assert_eq!(app.selected_chapter_idx, 0);

        // Mark ch 100 completed -> cursor should move to ch 101 (idx 1)
        app.toggle_completed_selected().unwrap();
        assert_eq!(app.selected_chapter_idx, 1);

        // 2. Chapter unread advances cursor
        // Move back to chapter 0 and mark unread -> cursor should move to ch 101 (idx 1)
        app.selected_chapter_idx = 0;
        app.clear_progress_selected();
        assert_eq!(app.selected_chapter_idx, 1);

        // 3. Series completion and unread advances cursor in SeriesList
        app.active_pane = ActivePane::SeriesList;
        app.selected_series_idx = 0;
        assert_eq!(app.selected_series_idx, 0);

        let total_series = app.filtered_indices.len();
        app.toggle_completed_selected().unwrap();
        if total_series > 1 {
            assert_eq!(app.selected_series_idx, 1);
        }

        app.selected_series_idx = 0;
        app.clear_progress_selected();
        if total_series > 1 {
            assert_eq!(app.selected_series_idx, 1);
        }
    }

    #[test]
    fn a_light_novel_can_share_a_title_with_a_manhwa() {
        let mut app = test_app();
        let manhwa = app
            .db
            .insert_or_get_series_full("Shadow Slave", None, false, Some("Manhwa"))
            .unwrap();
        app.reload_series().unwrap();

        let found = |category: Option<&str>, url: &str| {
            App::find_series_on_shelf(&app.series_list, "Shadow Slave", category, url)
        };

        assert_eq!(
            found(Some("Manhwa"), "https://example.test/a"),
            Some(manhwa),
            "the same comic is still one series"
        );
        assert_eq!(
            found(Some("Manga/Action"), "https://example.test/a"),
            Some(manhwa),
            "a comic filed on another sub-shelf is still the same comic"
        );
        assert_eq!(
            found(
                Some("Light Novel"),
                "https://novelarchive.st/series/shadow-slave"
            ),
            None,
            "a light novel of the same name is a new library entry"
        );

        app.db
            .insert_or_get_series_full("Shadow Slave", None, false, Some("Light Novel"))
            .unwrap();
        app.reload_series().unwrap();
        let titles = app
            .series_list
            .iter()
            .filter(|s| s.series.title == "Shadow Slave")
            .count();
        assert_eq!(titles, 2, "both shelves show up in the library");
    }

    #[test]
    fn novel_providers_default_to_the_light_novel_shelf() {
        // Novel-only providers shelve as Light Novel regardless of filter.
        assert_eq!(
            App::category_for_new_series(TypeFilter::All, "https://novelping.com/novel/x"),
            Some("Light Novel".to_string())
        );
        assert_eq!(
            App::category_for_new_series(TypeFilter::Manga, "https://novelarchive.st/series/x"),
            Some("Light Novel".to_string())
        );
        assert_eq!(
            App::category_for_new_series(
                TypeFilter::All,
                "https://readnovelfull.com/shadow-slave.html"
            ),
            Some("Light Novel".to_string())
        );
        assert_eq!(
            App::category_for_new_series(
                TypeFilter::All,
                "https://www.mvlempyr.com/novel/shadow-slave"
            ),
            Some("Light Novel".to_string())
        );
        assert_eq!(
            App::category_for_new_series(
                TypeFilter::All,
                "https://freewebnovel.com/novel/shadow-slave"
            ),
            Some("Light Novel".to_string())
        );
        // Comicbook providers always shelve as Comicbook regardless of the active filter.
        assert_eq!(
            App::category_for_new_series(TypeFilter::All, "https://xoxocomic.com/comic/batman"),
            Some("Comicbook".to_string())
        );
        assert_eq!(
            App::category_for_new_series(TypeFilter::Manga, "https://xoxocomic.com/comic/batman"),
            Some("Comicbook".to_string())
        );
        assert_eq!(
            App::category_for_new_series(
                TypeFilter::All,
                "https://readcomicsonline.lol/comic/batman"
            ),
            Some("Comicbook".to_string())
        );
        // Comic providers keep the filter-derived shelf.
        assert_eq!(
            App::category_for_new_series(TypeFilter::All, "https://mangakatana.com/manga/x"),
            Some("Manga".to_string())
        );
        assert_eq!(
            App::category_for_new_series(TypeFilter::Manhwa, "https://example.test/a"),
            Some("Manhwa".to_string())
        );
        assert_eq!(
            App::category_for_new_series(TypeFilter::Comicbook, "https://example.test/a"),
            Some("Comicbook".to_string())
        );
        assert_eq!(
            App::category_for_new_series(TypeFilter::LightNovel, "https://example.test/a"),
            Some("Light Novel".to_string())
        );
    }

    #[test]
    fn an_all_filter_add_of_a_novel_reuses_the_light_novel_entry() {
        let mut app = test_app();
        let ln = app
            .db
            .insert_or_get_series_full("Shadow Slave", None, false, Some("Light Novel"))
            .unwrap();
        app.reload_series().unwrap();

        let wanted = App::category_for_new_series(
            TypeFilter::All,
            "https://novelping.com/novel/shadow-slave",
        )
        .unwrap();
        assert_eq!(
            App::find_series_on_shelf(
                &app.series_list,
                "Shadow Slave",
                Some(&wanted),
                "https://novelping.com/novel/shadow-slave"
            ),
            Some(ln),
            "adding a novelping series under the All filter must not fork a duplicate"
        );
    }

    #[test]
    fn test_add_new_series_logic() {
        let mut app = test_app();
        let initial_count = app.series_list.len();

        let new_title = "Dandadan Test Series";
        let new_url = "https://mangakatana.com/manga/dandadan-test.123";

        // 1. Insert series
        let series_id = app
            .db
            .insert_or_get_series_full(new_title, None, false, Some("Manga"))
            .unwrap();
        app.db.update_series_fetch_url(series_id, new_url).unwrap();
        app.db
            .update_series_reading_mode(series_id, "manga")
            .unwrap();

        // 2. Create directory and series.json
        let series_dir = app.config.library_dir.join("Manga").join(new_title);
        std::fs::create_dir_all(&series_dir).unwrap();
        let meta = serde_json::json!({
            "title": new_title,
            "fetch_url": new_url,
            "provider": "mangakatana",
            "reading_mode": "manga",
        });
        std::fs::write(
            series_dir.join("series.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        // 3. Reload series
        app.reload_series().unwrap();
        assert_eq!(app.series_list.len(), initial_count + 1);

        let added = app
            .series_list
            .iter()
            .find(|s| s.series.title == new_title)
            .expect("added series must be present");
        assert_eq!(added.series.fetch_url.as_deref(), Some(new_url));
        assert_eq!(added.series.reading_mode(), "manga");
    }

    #[test]
    fn test_edit_series_modal_status() {
        let mut app = test_app();
        app.select_series_index(0);
        let curr = app.current_series().unwrap();
        assert_eq!(curr.series.status.as_deref(), Some("Ongoing"));

        // 1. Quick toggle status Ongoing ↔ Completed
        app.toggle_series_status_selected().unwrap();
        assert_eq!(
            app.current_series().unwrap().series.status.as_deref(),
            Some("Completed")
        );

        app.toggle_series_status_selected().unwrap();
        assert_eq!(
            app.current_series().unwrap().series.status.as_deref(),
            Some("Ongoing")
        );

        // 2. Open edit series modal
        app.open_edit_series_modal();
        assert_eq!(app.input_mode, InputMode::EditSeries);
        assert_eq!(app.edit_status_idx, 0); // "Ongoing"
        assert_eq!(app.edit_field_idx, 0);

        // Toggle status to Completed via Space
        app.edit_series_toggle_active_option();
        assert_eq!(app.edit_status_idx, 1); // "Completed"

        // Next field -> Title
        app.edit_series_next_field();
        assert_eq!(app.edit_field_idx, 1);

        // Save modal
        app.save_edit_series_modal().unwrap();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(
            app.current_series().unwrap().series.status.as_deref(),
            Some("Completed")
        );
    }

    #[test]
    fn test_request_delete_chapter_from_series_pane_focuses_chapters() {
        let mut app = test_app();
        app.select_series_index(1);
        app.select_chapter_index(0);
        app.active_pane = ActivePane::SeriesList;

        let initial_chap_count = app.chapters_list.len();
        assert!(initial_chap_count > 0);
        let first_chap_id = app.current_chapter().unwrap().chapter.id;

        app.request_delete_chapter();

        assert_eq!(app.active_pane, ActivePane::ChaptersList);
        assert_eq!(app.pending_delete_chapter_id, Some(first_chap_id));
        assert_eq!(app.chapters_list.len(), initial_chap_count);
        assert!(app.toast.as_ref().unwrap().0.contains("Press Delete again"));
    }

    #[test]
    fn test_request_delete_chapter_confirmation_and_navigation_reset() {
        let mut app = test_app();
        app.select_series_index(1);
        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(0);

        let initial_count = app.chapters_list.len();
        assert!(initial_count > 1);
        let first_chap_id = app.current_chapter().unwrap().chapter.id;

        // First press: initiates confirmation
        app.request_delete_chapter();
        assert_eq!(app.pending_delete_chapter_id, Some(first_chap_id));
        assert_eq!(app.chapters_list.len(), initial_count);
        assert!(app.toast.as_ref().unwrap().0.contains("Press Delete again"));

        // Navigation clears confirmation
        app.next_item();
        assert_eq!(app.pending_delete_chapter_id, None);

        let second_chap_id = app.current_chapter().unwrap().chapter.id;
        assert_ne!(first_chap_id, second_chap_id);

        // First press on new chapter
        app.request_delete_chapter();
        assert_eq!(app.pending_delete_chapter_id, Some(second_chap_id));

        // Second press confirms and deletes download
        app.request_delete_chapter();
        assert_eq!(app.pending_delete_chapter_id, None);
        assert_eq!(app.chapters_list.len(), initial_count);
        assert!(app.toast.as_ref().unwrap().0.contains("Deleted download"));
        let second_chap = app
            .chapters_list
            .iter()
            .find(|c| c.chapter.id == second_chap_id)
            .unwrap();
        assert!(second_chap.chapter.file_path.is_none());
        assert!(!second_chap.is_downloaded());
    }

    #[test]
    fn test_request_delete_chapter_removes_file_on_disk() {
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_del_chap_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let chap_file = temp_dir.join("c001.cbz");
        std::fs::write(&chap_file, b"test content").unwrap();
        assert!(chap_file.exists());

        let mut app = test_app();
        let series_id = app.current_series().unwrap().series.id;

        // Insert chapter with file_path pointing to chap_file
        app.db
            .record_chapter_download(
                series_id,
                999.0,
                chap_file.to_str().unwrap(),
                Some(10),
                None,
            )
            .unwrap();
        app.reload_chapters().unwrap();

        let idx = app
            .chapters_list
            .iter()
            .position(|c| (c.chapter.chapter_number - 999.0).abs() < f64::EPSILON)
            .unwrap();

        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(idx);

        // Press Delete once
        app.request_delete_chapter();
        assert!(chap_file.exists());

        // Press Delete again (confirm)
        app.request_delete_chapter();

        // File should be deleted from disk, but chapter entry remains
        assert!(!chap_file.exists());
        let chap = app
            .chapters_list
            .iter()
            .find(|c| (c.chapter.chapter_number - 999.0).abs() < f64::EPSILON)
            .unwrap();
        assert!(chap.chapter.file_path.is_none());
        assert!(!chap.is_downloaded());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_manual_delete_advances_cursor_to_next_chapter() {
        let mut app = test_app();
        app.select_series_index(1);
        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(0);

        assert!(app.chapters_list.len() > 1);
        let deleted_id = app.current_chapter().unwrap().chapter.id;
        let next_id = app.chapters_list[1].chapter.id;

        app.request_delete_chapter();
        app.request_delete_chapter();

        assert_eq!(app.selected_chapter_idx, 1);
        assert_eq!(app.current_chapter().unwrap().chapter.id, next_id);
        assert_ne!(next_id, deleted_id);
    }

    #[test]
    fn test_manual_delete_under_downloaded_filter_does_not_skip_next_chapter() {
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_del_filter_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let first_file = temp_dir.join("c100.cbz");
        let second_file = temp_dir.join("c101.cbz");
        std::fs::write(&first_file, b"a").unwrap();
        std::fs::write(&second_file, b"b").unwrap();

        let mut app = test_app();
        let series_id = app.current_series().unwrap().series.id;
        app.db
            .record_chapter_download(
                series_id,
                100.0,
                first_file.to_str().unwrap(),
                Some(10),
                None,
            )
            .unwrap();
        app.db
            .record_chapter_download(
                series_id,
                101.0,
                second_file.to_str().unwrap(),
                Some(10),
                None,
            )
            .unwrap();
        app.reload_chapters().unwrap();

        app.active_pane = ActivePane::ChaptersList;
        app.chapter_filter = ChapterFilter::Downloaded;
        app.selected_chapter_idx = 0;
        app.apply_chapter_filter();

        assert_eq!(app.chapters_list.len(), 2);
        let deleted_id = app.current_chapter().unwrap().chapter.id;
        let next_id = app.chapters_list[1].chapter.id;

        app.request_delete_chapter();
        app.request_delete_chapter();

        // The deleted chapter dropped out of the filtered list, so its successor
        // already slid into index 0: the cursor stays there instead of skipping it.
        assert_eq!(app.selected_chapter_idx, 0);
        assert_eq!(app.current_chapter().unwrap().chapter.id, next_id);
        assert_ne!(next_id, deleted_id);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn read_after_cleanup_app(delete_after_read: bool, num: f64, file: &Path) -> App {
        std::fs::write(file, b"content").unwrap();
        let mut app = test_app();
        app.config.delete_after_read = delete_after_read;
        let series_id = app.current_series().unwrap().series.id;
        app.db
            .record_chapter_download(series_id, num, file.to_str().unwrap(), Some(20), None)
            .unwrap();
        app.reload_chapters().unwrap();
        app
    }

    #[test]
    fn test_delete_after_read_removes_download_on_completion() {
        let temp_dir = std::env::temp_dir().join(format!("dewey_dar_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let chap_file = temp_dir.join("c777.cbz");

        let mut app = read_after_cleanup_app(true, 777.0, &chap_file);
        let chap_id = app
            .chapters_list
            .iter()
            .find(|c| (c.chapter.chapter_number - 777.0).abs() < f64::EPSILON)
            .unwrap()
            .chapter
            .id;
        let idx = app
            .chapters_list
            .iter()
            .position(|c| c.chapter.id == chap_id)
            .unwrap();
        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(idx);

        app.toggle_completed_selected().unwrap();

        assert!(!chap_file.exists());
        let chap = app
            .chapters_list
            .iter()
            .find(|c| c.chapter.id == chap_id)
            .unwrap();
        assert!(chap.chapter.file_path.is_none());
        assert!(chap.is_completed());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_delete_after_read_disabled_keeps_download() {
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_dar_off_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let chap_file = temp_dir.join("c778.cbz");

        let mut app = read_after_cleanup_app(false, 778.0, &chap_file);
        let chap_id = app
            .chapters_list
            .iter()
            .find(|c| (c.chapter.chapter_number - 778.0).abs() < f64::EPSILON)
            .unwrap()
            .chapter
            .id;
        let idx = app
            .chapters_list
            .iter()
            .position(|c| c.chapter.id == chap_id)
            .unwrap();
        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(idx);

        app.toggle_completed_selected().unwrap();

        assert!(chap_file.exists());
        let chap = app
            .chapters_list
            .iter()
            .find(|c| c.chapter.id == chap_id)
            .unwrap();
        assert!(chap.chapter.file_path.is_some());
        assert!(chap.is_completed());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_delete_chapter_preserves_progress_and_bookmark() {
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_del_preserve_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let chap_file = temp_dir.join("c100.cbz");
        std::fs::write(&chap_file, b"content").unwrap();

        let mut app = test_app();
        let series_id = app.current_series().unwrap().series.id;

        let chap_id = app
            .db
            .record_chapter_download(
                series_id,
                555.0,
                chap_file.to_str().unwrap(),
                Some(50),
                None,
            )
            .unwrap();

        // Add progress and bookmark
        app.db.upsert_progress(chap_id, 25, false).unwrap();
        app.db.set_chapter_bookmark(chap_id, true).unwrap();
        app.reload_chapters().unwrap();

        let idx = app
            .chapters_list
            .iter()
            .position(|c| c.chapter.id == chap_id)
            .unwrap();
        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(idx);

        // Delete download (confirm)
        app.request_delete_chapter();
        app.request_delete_chapter();

        // File is deleted
        assert!(!chap_file.exists());

        // Chapter entry still exists with progress and bookmark
        let updated = app
            .chapters_list
            .iter()
            .find(|c| c.chapter.id == chap_id)
            .unwrap();
        assert!(updated.chapter.file_path.is_none());
        assert!(!updated.is_downloaded());
        assert_eq!(updated.last_page(), 25);
        assert!(!updated.is_completed());
        assert!(updated.chapter.is_bookmarked);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_delete_not_downloaded_chapter_shows_toast_and_does_not_delete() {
        let mut app = test_app();
        app.select_series_index(0); // Chainsaw Man has no downloaded chapters
        app.active_pane = ActivePane::ChaptersList;
        app.select_chapter_index(0);

        let chap = app.current_chapter().unwrap();
        assert!(chap.chapter.file_path.is_none());

        app.request_delete_chapter();
        assert_eq!(app.pending_delete_chapter_id, None);
        assert!(app.toast.as_ref().unwrap().0.contains("not downloaded"));
    }

    #[test]
    fn test_request_delete_series_confirmation_and_navigation_reset() {
        let mut app = test_app();
        app.select_series_index(0);
        let initial_count = app.series_list.len();
        assert!(initial_count > 1);
        let first_id = app.current_series().unwrap().series.id;

        // First press: initiates confirmation
        app.request_delete_selected();
        assert_eq!(app.pending_delete_id, Some(first_id));
        assert_eq!(app.series_list.len(), initial_count);
        assert!(app
            .toast
            .as_ref()
            .unwrap()
            .0
            .contains("Press Shift+Delete again"));

        // Navigation clears confirmation
        app.next_item();
        assert_eq!(app.pending_delete_id, None);

        let second_id = app.current_series().unwrap().series.id;
        assert_ne!(first_id, second_id);

        // First press on new series
        app.request_delete_selected();
        assert_eq!(app.pending_delete_id, Some(second_id));

        // Second press confirms and deletes
        app.request_delete_selected();
        assert_eq!(app.pending_delete_id, None);
        assert_eq!(app.series_list.len(), initial_count - 1);
        assert!(app.toast.as_ref().unwrap().0.contains("deleted"));
        assert!(app.series_list.iter().all(|s| s.series.id != second_id));
    }

    #[test]
    fn test_request_delete_series_removes_directory_on_disk() {
        let mut app = test_app();
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_del_series_test_{}", std::process::id()));
        app.config.library_dir = temp_dir.clone();
        let series_dir = temp_dir.join("Manga").join("Test Series");
        std::fs::create_dir_all(&series_dir).unwrap();
        let chap_file = series_dir.join("c001.cbz");
        std::fs::write(&chap_file, b"test content").unwrap();
        assert!(series_dir.exists());

        // Insert new series
        let series_id = app.db.insert_or_get_series("Test Series").unwrap();
        app.db
            .update_series_category(series_id, Some("Manga"))
            .unwrap();
        app.db
            .record_chapter_download(series_id, 1.0, chap_file.to_str().unwrap(), Some(1), None)
            .unwrap();
        app.reload_series().unwrap();

        let idx = app
            .filtered_indices
            .iter()
            .position(|&i| app.series_list[i].series.id == series_id)
            .unwrap();
        app.select_series_index(idx);

        // Press Shift+Delete once
        app.request_delete_selected();
        assert!(series_dir.exists());

        // Press Shift+Delete again (confirm)
        app.request_delete_selected();

        // Directory on disk and DB record should both be removed
        assert!(!series_dir.exists());
        assert!(app.series_list.iter().all(|s| s.series.id != series_id));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_find_series_directory_ignores_external_paths() {
        let temp_external =
            std::env::temp_dir().join(format!("dewey_ext_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_external);
        let ext_chap_file = temp_external.join("c001.cbz");
        std::fs::write(&ext_chap_file, b"dummy").unwrap();

        let app = test_app();
        let curr = app.current_series().unwrap().clone();

        // Record a chapter download pointing to the external directory
        app.db
            .record_chapter_download(
                curr.series.id,
                888.0,
                ext_chap_file.to_str().unwrap(),
                Some(5),
                None,
            )
            .unwrap();

        // find_series_directory MUST NOT return temp_external because it is not within app.config.library_dir
        let found = app.find_series_directory(&curr);
        if let Some(dir) = found {
            assert!(
                dir.starts_with(&app.config.library_dir),
                "Expected series dir to be inside library_dir, got: {:?}",
                dir
            );
        }

        let _ = std::fs::remove_dir_all(&temp_external);
    }

    #[test]
    fn test_find_series_directory_fuzzy_normalization() {
        let app = test_app();
        let curr = app.current_series().unwrap().clone();

        // Create a folder on disk omitting punctuation/colons: e.g. "Solo Leveling Ragnarok"
        let folder = app
            .config
            .library_dir
            .join("Manhwa")
            .join("Solo Leveling Ragnarok");
        std::fs::create_dir_all(&folder).unwrap();

        let mut s = curr.clone();
        s.series.title = "Solo Leveling: Ragnarok".to_string();
        s.series.category = Some("Manhwa".to_string());
        s.series.is_hidden = false;

        let found = app.find_series_directory(&s);
        assert_eq!(found, Some(folder.clone()));

        // Also test parenthetical matching: "Boss’s Daughter (Official)" -> folder "Boss's Daughter"
        let folder2 = app
            .config
            .library_dir
            .join("Manhwa")
            .join("Boss's Daughter");
        std::fs::create_dir_all(&folder2).unwrap();

        s.series.title = "Boss's Daughter (Official)".to_string();
        let found2 = app.find_series_directory(&s);
        assert_eq!(found2.as_ref(), Some(&folder2));

        let _ = std::fs::remove_dir_all(&folder);
        let _ = std::fs::remove_dir_all(&folder2);
    }

    #[test]
    fn test_select_series_resumes_at_first_uncompleted_chapter() {
        let mut app = test_app();
        app.select_series_index(0);
        let ch0_id = app.chapters_list[0].chapter.id;
        let ch1_id = app.chapters_list[1].chapter.id;

        // Mark ch0 and ch1 completed
        app.db.toggle_completed(ch0_id).unwrap();
        app.db.toggle_completed(ch1_id).unwrap();

        // Switch away and back to series 0
        app.select_series_index(1);
        app.select_series_index(0);

        // Should automatically select chapter 2 (idx 2), which is where the user left off
        assert_eq!(app.selected_chapter_idx, 2);
    }

    #[test]
    fn test_chapter_bookmark_and_filter() {
        let mut app = test_app();
        app.select_series_index(0);
        let total = app.chapters_list.len();
        assert!(total >= 2);

        // Initially no chapters are bookmarked
        assert!(!app.chapters_list[0].chapter.is_bookmarked);
        assert!(!app.chapters_list[1].chapter.is_bookmarked);
        assert_eq!(app.chapter_filter, ChapterFilter::All);

        // Toggle bookmark on chapter 0
        app.selected_chapter_idx = 0;
        app.toggle_bookmark_selected().unwrap();
        assert!(app.chapters_list[0].chapter.is_bookmarked);

        // Filter by bookmarks
        app.toggle_chapter_filter();
        assert_eq!(app.chapter_filter, ChapterFilter::Bookmarked);
        assert_eq!(app.chapters_list.len(), 1);
        assert_eq!(
            app.chapters_list[0].chapter.id,
            app.all_chapters[0].chapter.id
        );

        // Unbookmark from filtered view
        app.toggle_bookmark_selected().unwrap();
        assert_eq!(app.chapters_list.len(), 0);

        // Clear filters resets chapter filter to All
        app.clear_search_and_filters();
        assert_eq!(app.chapter_filter, ChapterFilter::All);
        assert_eq!(app.chapters_list.len(), total);
    }

    #[test]
    fn test_status_bar_shows_filter_and_toast_without_clipping() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        app.select_series_index(1);
        app.toggle_chapter_filter(); // -> Bookmarked, sets a toast

        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        // Status strip is the only place with this exact text (the pane title
        // uses "2. Chapters — ..."), and the toast must not be clipped away.
        assert!(text.contains("Chapters: Bookmarked"));
        assert!(text.contains("Chapter filter: Bookmarked only"));
    }

    #[test]
    fn test_status_bar_shows_series_filter_downloaded() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();
        app.toggle_filter_mode(); // -> Unread
        app.toggle_filter_mode(); // -> Downloaded

        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Series: Downloaded"));
        assert!(text.contains("Status: Downloaded"));
    }

    #[test]
    fn test_action_bar_does_not_overflow_screen_on_typical_desktop_widths() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();

        // 1. Width 160 (reported user screen size where single row overflowed at Help/Quit)
        {
            let backend = TestBackend::new(160, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();

            assert!(text.contains("Read [↵]"));
            assert!(text.contains("Mode [M]"));
            assert!(text.contains("Help [?]"));
            assert!(text.contains("Quit [q]"));

            for (rect, action) in &app.action_rects {
                assert!(
                    rect.x + rect.width <= 160,
                    "Action {:?} rect ({:?}) exceeds width 160",
                    action,
                    rect
                );
            }
        }

        // 2. Width 120 (standard terminal)
        {
            let backend = TestBackend::new(120, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();

            assert!(text.contains("Read [↵]"));
            assert!(text.contains("Mode [M]"));
            assert!(text.contains("Help [?]"));
            assert!(text.contains("Quit [q]"));

            for (rect, action) in &app.action_rects {
                assert!(
                    rect.x + rect.width <= 120,
                    "Action {:?} rect ({:?}) exceeds width 120",
                    action,
                    rect
                );
            }
        }

        // 3. Width 200 (ultra-wide terminal where single line fits)
        {
            let backend = TestBackend::new(200, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();

            assert!(text.contains("Read [↵]"));
            assert!(text.contains("Quit [q]"));

            for (rect, action) in &app.action_rects {
                assert!(
                    rect.x + rect.width <= 200,
                    "Action {:?} rect ({:?}) exceeds width 200",
                    action,
                    rect
                );
            }
        }

        // 4. Width 80 (narrow / portrait terminal)
        {
            let backend = TestBackend::new(80, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            for (rect, action) in &app.action_rects {
                assert!(
                    rect.x + rect.width <= 80,
                    "Action {:?} rect ({:?}) exceeds width 80",
                    action,
                    rect
                );
            }
        }

        // 5. Chapters list active pane
        {
            app.active_pane = ActivePane::ChaptersList;
            let backend = TestBackend::new(120, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();

            assert!(text.contains("Bookmark [b]"));
            assert!(text.contains("Delete [x]"));

            for (rect, action) in &app.action_rects {
                assert!(
                    rect.x + rect.width <= 120,
                    "Action {:?} rect ({:?}) exceeds width 120",
                    action,
                    rect
                );
            }
        }
    }

    #[test]
    fn test_portrait_action_bar_wraps_evenly_across_rows_without_clipping() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app();

        // Small portrait tablet (60x40): 15 series actions should wrap evenly
        // across multiple rows with all 15 actions visible and non-overlapping.
        let backend = TestBackend::new(60, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let rows = crate::ui::components::get_action_rows(&app, 60);
        assert!(
            rows.len() >= 4,
            "expected 4+ rows at width 60, got {}",
            rows.len()
        );
        let min_len = rows.iter().map(Vec::len).min().unwrap();
        let max_len = rows.iter().map(Vec::len).max().unwrap();
        assert!(
            max_len - min_len <= 1,
            "rows should be balanced, got lengths: {:?}",
            rows.iter().map(Vec::len).collect::<Vec<_>>()
        );

        // Every one of the 15 series actions must have a clickable/tappable rect.
        assert_eq!(app.action_rects.len(), 15);
        for (i, (r1, _)) in app.action_rects.iter().enumerate() {
            assert!(r1.x + r1.width <= 60);
            for (r2, _) in app.action_rects.iter().skip(i + 1) {
                if r1.y == r2.y {
                    assert!(
                        r1.x + r1.width <= r2.x || r2.x + r2.width <= r1.x,
                        "overlapping hitboxes on row {}: {:?} vs {:?}",
                        r1.y,
                        r1,
                        r2
                    );
                }
            }
        }
    }

    #[test]
    fn test_chapter_filter_cycles_unread_and_downloaded() {
        let temp_dir =
            std::env::temp_dir().join(format!("dewey_filter_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let dl_file = temp_dir.join("c001.cbz");
        let done_file = temp_dir.join("c002.cbz");
        std::fs::write(&dl_file, b"content").unwrap();
        std::fs::write(&done_file, b"content").unwrap();

        let mut app = test_app();
        app.select_series_index(0);
        let series_id = app.current_series().unwrap().series.id;
        let dl_id = app
            .db
            .record_chapter_download(series_id, 500.0, dl_file.to_str().unwrap(), Some(20), None)
            .unwrap();
        let done_id = app
            .db
            .record_chapter_download(
                series_id,
                501.0,
                done_file.to_str().unwrap(),
                Some(20),
                None,
            )
            .unwrap();
        app.db.upsert_progress(done_id, 20, true).unwrap();
        app.reload_chapters().unwrap();
        let total = app.all_chapters.len();

        app.toggle_chapter_filter();
        assert_eq!(app.chapter_filter, ChapterFilter::Bookmarked);
        assert!(app.chapters_list.iter().all(|c| c.chapter.is_bookmarked));

        app.toggle_chapter_filter();
        assert_eq!(app.chapter_filter, ChapterFilter::Unread);
        assert!(app.chapters_list.iter().all(|c| !c.is_completed()));
        assert!(app.chapters_list.iter().any(|c| c.chapter.id == dl_id));
        assert!(!app.chapters_list.iter().any(|c| c.chapter.id == done_id));

        app.toggle_chapter_filter();
        assert_eq!(app.chapter_filter, ChapterFilter::Downloaded);
        assert!(app.chapters_list.iter().all(|c| c.is_downloaded()));
        assert!(app.chapters_list.iter().any(|c| c.chapter.id == dl_id));
        assert!(app.chapters_list.iter().any(|c| c.chapter.id == done_id));

        app.toggle_chapter_filter();
        assert_eq!(app.chapter_filter, ChapterFilter::All);
        assert_eq!(app.chapters_list.len(), total);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_series_resume_earliest_unread_chapter() {
        let mut app = test_app();
        app.active_pane = ActivePane::SeriesList;
        app.select_series_index(0);

        // Scenario 1: Not started -> defaults to first chapter (idx 0)
        assert_eq!(app.find_resume_chapter_index(), 0);

        // Scenario 2: Mark Chapter 0 completed -> earliest unread is Chapter 1 (idx 1)
        let ch0_id = app.chapters_list[0].chapter.id;
        app.db.toggle_completed(ch0_id).unwrap();
        app.reload_chapters().unwrap();
        assert_eq!(app.find_resume_chapter_index(), 1);

        // Scenario 3: Chapter 1 is in progress (page 15, not completed) -> remains Chapter 1 (idx 1)
        let ch1_id = app.chapters_list[1].chapter.id;
        app.db.upsert_progress(ch1_id, 15, false).unwrap();
        app.reload_chapters().unwrap();
        assert_eq!(app.find_resume_chapter_index(), 1);

        // Scenario 4: Chapter 1 marked completed -> earliest unread is Chapter 2 (idx 2)
        app.db.toggle_completed(ch1_id).unwrap();
        app.reload_chapters().unwrap();
        assert_eq!(app.find_resume_chapter_index(), 2);

        // Scenario 5: All chapters completed -> defaults to first chapter (idx 0)
        let all_ids: Vec<i64> = app.chapters_list.iter().map(|c| c.chapter.id).collect();
        for id in all_ids {
            app.db.upsert_progress(id, 20, true).unwrap();
        }
        app.reload_chapters().unwrap();
        assert_eq!(app.find_resume_chapter_index(), 0);
    }

    #[test]
    fn test_resolve_next_unread_chapter_to_download() {
        let mut app = test_app();
        app.select_series_index(1); // Solo Leveling: ch 100..108. 100, 101 have dummy paths
        assert_eq!(app.current_series().unwrap().series.title, "Solo Leveling");

        // Initially, ch 100 and 101 have fake paths that don't exist on disk,
        // so 100 is uncompleted and !is_downloaded().
        let target = app.resolve_next_unread_chapter_to_download();
        assert!(target.is_some());
        assert_eq!(target.unwrap().0, 100.0);

        // Mark ch 100 completed -> next is 101
        let ch100_id = app.chapters_list[0].chapter.id;
        app.db.toggle_completed(ch100_id).unwrap();
        app.reload_chapters().unwrap();

        let target2 = app.resolve_next_unread_chapter_to_download();
        assert!(target2.is_some());
        assert_eq!(target2.unwrap().0, 101.0);

        // Create a real file for 101 so is_downloaded() is true, while 101 is still uncompleted
        let real_file = app.config.library_dir.join("c101.cbz");
        std::fs::create_dir_all(&app.config.library_dir).unwrap();
        std::fs::write(&real_file, b"cbz content").unwrap();
        let _ch101_id = app.chapters_list[1].chapter.id;
        app.db
            .record_chapter_download(
                app.current_series().unwrap().series.id,
                101.0,
                real_file.to_str().unwrap(),
                Some(20),
                None,
            )
            .unwrap();
        app.reload_chapters().unwrap();

        // 101 is uncompleted but downloaded -> resolve should skip 101 and target 102!
        let target3 = app.resolve_next_unread_chapter_to_download();
        assert!(target3.is_some());
        assert_eq!(target3.unwrap().0, 102.0);

        // Mark all chapters completed -> resolve returns None
        for c in &app.all_chapters {
            app.db.upsert_progress(c.chapter.id, 10, true).unwrap();
        }
        app.reload_chapters().unwrap();
        assert_eq!(app.resolve_next_unread_chapter_to_download(), None);
    }

    #[tokio::test]
    async fn test_download_selected_chapter_skips_download_if_already_completed() {
        let mut app = test_app();
        app.select_series_index(1); // Solo Leveling (Status: Completed)
        assert_eq!(app.current_series().unwrap().series.title, "Solo Leveling");

        // Mark all chapters completed
        for c in &app.all_chapters {
            app.db.upsert_progress(c.chapter.id, 10, true).unwrap();
        }
        app.reload_chapters().unwrap();

        // Mock event handler
        let (mut event_handler, _sender) = EventHandler::new(Duration::from_millis(50));
        let mut tui = Tui::new().unwrap();

        // Call download_selected_chapter
        app.download_selected_chapter(&mut tui, &mut event_handler)
            .unwrap();

        // Since series status is 'Completed' and no unread chapters exist, it toasts that series is completed
        assert!(app.download_jobs.is_empty());
        assert!(app
            .toast
            .as_ref()
            .unwrap()
            .0
            .contains("is completed; no new chapters to fetch"));
    }

    #[tokio::test]
    async fn test_download_selected_chapter_ongoing_not_stale_toasts_up_to_date() {
        let mut app = test_app();
        // Chainsaw Man is Ongoing (index 0)
        app.select_series_index(0);
        assert_eq!(app.current_series().unwrap().series.title, "Chainsaw Man");
        let series_id = app.current_series().unwrap().series.id;

        // Mark all chapters completed
        for c in &app.all_chapters {
            app.db.upsert_progress(c.chapter.id, 10, true).unwrap();
        }
        app.reload_chapters().unwrap();

        // Set chapters_checked_at to 1 hour ago (within default 24h window)
        let one_hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
        app.db
            .update_series_chapters_checked_at(series_id, one_hour_ago)
            .unwrap();
        app.reload_series().unwrap();

        let (mut event_handler, _sender) = EventHandler::new(Duration::from_millis(50));
        let mut tui = Tui::new().unwrap();

        app.download_selected_chapter(&mut tui, &mut event_handler)
            .unwrap();

        assert!(app.download_jobs.is_empty());
        assert!(app
            .toast
            .as_ref()
            .unwrap()
            .0
            .contains("Chapter list is up to date"));
    }

    #[tokio::test]
    async fn test_download_selected_chapter_stale_attempts_fetch() {
        let mut app = test_app();
        // Chainsaw Man is Ongoing (index 0)
        app.select_series_index(0);
        let series_id = app.current_series().unwrap().series.id;

        // Mark all chapters completed
        for c in &app.all_chapters {
            app.db.upsert_progress(c.chapter.id, 10, true).unwrap();
        }
        app.reload_chapters().unwrap();

        // Ensure series has a fetch_url
        app.db
            .update_series_fetch_url(series_id, "https://example.com/chainsaw-man")
            .unwrap();
        // Set chapters_checked_at to 30 hours ago (> 24h stale)
        let stale_time = chrono::Utc::now() - chrono::Duration::hours(30);
        app.db
            .update_series_chapters_checked_at(series_id, stale_time)
            .unwrap();
        app.reload_series().unwrap();

        let (mut event_handler, _sender) = EventHandler::new(Duration::from_millis(50));
        let mut tui = Tui::new().unwrap();

        // Calling download_selected_chapter will recognize it is stale, attempt remote fetch via Labrador
        let _ = app.download_selected_chapter(&mut tui, &mut event_handler);

        // Since mock 'labrador' binary does not exist in standard test env, it handles the error gracefully
        assert!(app.toast.is_some());
        let toast_msg = app.toast.as_ref().unwrap().0.clone();
        assert!(
            toast_msg.contains("Failed to check for new chapters")
                || toast_msg.contains("Checking")
                || toast_msg.contains("Found new chapter")
                || toast_msg.contains("up to date")
        );
    }

    #[tokio::test]
    async fn test_download_selected_chapter_prioritizes_selection_in_chapters_pane() {
        let mut app = test_app();
        app.select_series_index(1); // Solo Leveling
        assert_eq!(app.current_series().unwrap().series.title, "Solo Leveling");
        let series_id = app.current_series().unwrap().series.id;
        app.db
            .update_series_fetch_url(series_id, "https://example.com/solo-leveling")
            .unwrap();
        app.reload_series().unwrap();

        // Say chapter 0 (ch 100) is unread.
        // But user selects index 5 (e.g. ch 105) in ChaptersList pane.
        app.select_chapter_index(5);
        assert_eq!(app.active_pane, ActivePane::ChaptersList);
        let selected_chap_number = app.current_chapter().unwrap().chapter.chapter_number;
        assert_eq!(selected_chap_number, 105.0);

        let (mut event_handler, _sender) = EventHandler::new(Duration::from_millis(50));
        let mut tui = Tui::new().unwrap();

        app.download_selected_chapter(&mut tui, &mut event_handler)
            .unwrap();

        // Verify that a download job was spawned for chapter 105, NOT chapter 100!
        assert_eq!(app.download_jobs.len(), 1);
        assert_eq!(app.download_jobs[0].chapter_number, 105.0);

        // Now test when active_pane is SeriesList:
        app.active_pane = ActivePane::SeriesList;
        app.download_jobs.clear();
        app.download_selected_chapter(&mut tui, &mut event_handler)
            .unwrap();

        // In SeriesList pane, it should fetch next unread chapter (100.0), NOT 105.0!
        assert_eq!(app.download_jobs.len(), 1);
        assert_eq!(app.download_jobs[0].chapter_number, 100.0);
    }
}
