pub mod components;
pub mod theme;

use ratatui::{
    layout::{Constraint, Direction, Layout},
    Frame,
};

use crate::app::{ActivePane, App, ChapterFilter, FilterMode};
use components::{
    action_bar_height, render_action_bar, render_category_modal, render_chapters_list,
    render_details_pane, render_downloads_bar, render_edit_series_modal, render_header,
    render_help_modal, render_portrait_tab_bar, render_series_list, render_status_bar,
};
use theme::Theme;

pub fn render(f: &mut Frame, app: &mut App) {
    let theme = Theme::default();
    let area = f.area();
    let is_portrait = area.height >= area.width || area.width < 100;
    let show_status = app.toast.is_some()
        || app.chapter_filter != ChapterFilter::All
        || app.filter_mode != FilterMode::All;

    if is_portrait {
        // Portrait tablets need enough footer rows to show every command with
        // comfortable touch spacing without starving the list/details body.
        let max_bar_h = if area.height < 20 {
            2
        } else {
            (area.height / 3).clamp(3, 6)
        };
        let action_bar_h = action_bar_height(app, area.width).clamp(1, max_bar_h);
        let has_downloads = !app.download_jobs.is_empty();
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),                                 // Header
                Constraint::Length(3),                                 // Portrait Tab Switcher
                Constraint::Min(8),                                    // Active List + Details
                Constraint::Length(if has_downloads { 3 } else { 0 }), // Downloads
                Constraint::Length(if show_status { 1 } else { 0 }),   // Status / Toast
                Constraint::Length(action_bar_h),                      // Unified Action Bar
            ])
            .split(area);

        render_header(f, main_chunks[0], app, &theme);
        render_portrait_tab_bar(f, main_chunks[1], app, &theme);

        let body = main_chunks[2];
        let body_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(70), // Active List (Series or Chapters)
                Constraint::Percentage(30), // Details Pane
            ])
            .split(body);

        let list_rect = body_chunks[0];
        let details_rect = body_chunks[1];

        if app.active_pane == ActivePane::ChaptersList {
            app.series_rect = None;
            app.chapters_rect = Some(list_rect);
            render_chapters_list(f, list_rect, app, &theme);
        } else {
            app.series_rect = Some(list_rect);
            app.chapters_rect = None;
            render_series_list(f, list_rect, app, &theme);
        }

        render_details_pane(f, details_rect, app, &theme);

        if has_downloads {
            render_downloads_bar(f, main_chunks[3], app, &theme);
        }

        if show_status {
            render_status_bar(f, main_chunks[4], app, &theme);
        }

        render_action_bar(f, main_chunks[5], app, &theme);
    } else {
        app.tab_rects.clear();
        let action_bar_h = action_bar_height(app, area.width).clamp(1, 3);
        let has_downloads = !app.download_jobs.is_empty();
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),                                 // Header
                Constraint::Min(12),                                   // Body (Desktop Layout)
                Constraint::Length(if has_downloads { 3 } else { 0 }), // Downloads
                Constraint::Length(if show_status { 1 } else { 0 }),   // Status / Toast
                Constraint::Length(action_bar_h),                      // Unified Action Bar
            ])
            .split(area);

        render_header(f, main_chunks[0], app, &theme);

        let body = main_chunks[1];

        if area.width >= 130 {
            // Wide Desktop 3-Column Layout: Series | Chapters | Full Details & Stats
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(33), // Series List
                    Constraint::Percentage(38), // Chapters List
                    Constraint::Percentage(29), // Details Pane
                ])
                .split(body);

            let series_rect = cols[0];
            let chapters_rect = cols[1];
            let details_rect = cols[2];

            app.series_rect = Some(series_rect);
            app.chapters_rect = Some(chapters_rect);

            render_series_list(f, series_rect, app, &theme);
            render_chapters_list(f, chapters_rect, app, &theme);
            render_details_pane(f, details_rect, app, &theme);
        } else {
            // Standard Desktop 2-Column Layout
            let body_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(42), // Series List
                    Constraint::Percentage(58), // Chapters + Details
                ])
                .split(body);

            let right_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Percentage(65), // Chapters List
                    Constraint::Percentage(35), // Details Pane
                ])
                .split(body_chunks[1]);

            let series_rect = body_chunks[0];
            let chapters_rect = right_chunks[0];
            let details_rect = right_chunks[1];

            app.series_rect = Some(series_rect);
            app.chapters_rect = Some(chapters_rect);

            render_series_list(f, series_rect, app, &theme);
            render_chapters_list(f, chapters_rect, app, &theme);
            render_details_pane(f, details_rect, app, &theme);
        }

        if has_downloads {
            render_downloads_bar(f, main_chunks[2], app, &theme);
        }

        if show_status {
            render_status_bar(f, main_chunks[3], app, &theme);
        }

        render_action_bar(f, main_chunks[4], app, &theme);
    }

    if app.input_mode == crate::app::InputMode::CategoryPicker {
        render_category_modal(f, app, &theme);
    } else if app.input_mode == crate::app::InputMode::EditSeries {
        render_edit_series_modal(f, app, &theme);
    }

    if app.show_help_modal {
        render_help_modal(f, &theme);
    }
}
