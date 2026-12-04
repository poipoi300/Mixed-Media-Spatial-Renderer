//! The catalog options screen's URL catalogs: a form that writes one, and
//! the list of those the next load fetches.
//!
//! The form edits [`StartMenuState::url_draft`]. The URL is typed or pasted
//! into a text box (Enter adds the catalog), the numbers step with `-`/`+`,
//! and the two options are checkboxes. The page options only show once the
//! URL has a `*` for them to number.

use bevy::prelude::*;
use spatial_api::UrlCatalog;

use crate::text_entry::{TextEntry, TextEntryBox, TextEntryTarget};
use crate::{
    button_color, display_if, spawn_button, spawn_checkbox_row, spawn_menu_button, spawn_text,
    truncate_path_label, StartMenuState, ViewerUiButton, ViewerUiPanel, ViewerUiText,
};

/// URL catalogs listed by name; more are counted below the list.
pub const START_MENU_URL_ROWS: usize = 6;
/// The page limits the stepper moves between: fine where a few pages
/// matter, coarse up to the most a catalog allows.
const PAGE_LIMIT_STEPS: [u32; 11] = [1, 2, 3, 5, 10, 20, 50, 100, 200, 500, 1000];
/// The video height caps the stepper moves between, the common resolutions;
/// past the last comes "best available", no cap.
const VIDEO_HEIGHT_STEPS: [u32; 6] = [360, 480, 720, 1080, 1440, 2160];
/// Characters of a URL the text box shows, from its end, which is where
/// URLs differ.
const URL_FIELD_CHARS: usize = 52;
const URL_ROW_CHARS: usize = 44;

/// A stepper's direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Lower,
    Higher,
}

/// Which number of the draft a stepper changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlCatalogNumber {
    SearchDepth,
    FirstPage,
    PageLimit,
    MaxVideoHeight,
}

/// `value` one step along `steps` (ascending), staying within it.
fn step_through(steps: &[u32], value: u32, step: Step) -> u32 {
    match step {
        Step::Higher => steps
            .iter()
            .copied()
            .find(|candidate| *candidate > value)
            .unwrap_or(steps[steps.len() - 1]),
        Step::Lower => steps
            .iter()
            .copied()
            .rev()
            .find(|candidate| *candidate < value)
            .unwrap_or(steps[0]),
    }
}

pub(crate) fn step_number(draft: &mut UrlCatalog, number: UrlCatalogNumber, step: Step) {
    let by_one = |value: u32, max: u32| match step {
        Step::Higher => (value + 1).min(max),
        Step::Lower => value.saturating_sub(1),
    };
    match number {
        UrlCatalogNumber::SearchDepth => {
            draft.search_depth = by_one(draft.search_depth, UrlCatalog::MAX_SEARCH_DEPTH);
        }
        UrlCatalogNumber::FirstPage => draft.first_page = by_one(draft.first_page, u32::MAX),
        UrlCatalogNumber::PageLimit => {
            draft.page_limit = step_through(&PAGE_LIMIT_STEPS, draft.page_limit, step);
        }
        UrlCatalogNumber::MaxVideoHeight => {
            draft.max_video_height = step_video_height(draft.max_video_height, step);
        }
    }
}

/// `height` one step along [`VIDEO_HEIGHT_STEPS`], where `None`, the best
/// available, sits above the last.
fn step_video_height(height: Option<u32>, step: Step) -> Option<u32> {
    let highest = VIDEO_HEIGHT_STEPS[VIDEO_HEIGHT_STEPS.len() - 1];
    match (height, step) {
        (None, Step::Higher) => None,
        (None, Step::Lower) => Some(highest),
        (Some(height), Step::Higher) if height >= highest => None,
        (Some(height), step) => Some(step_through(&VIDEO_HEIGHT_STEPS, height, step)),
    }
}

/// A height cap as the form names it.
fn video_quality_label(height: Option<u32>) -> String {
    match height {
        Some(height) => format!("up to {height}p"),
        None => "best available".to_owned(),
    }
}

/// The draft's URL as a server takes it: trimmed, with `https://` added
/// when no scheme was typed. `None` when nothing was typed.
pub(crate) fn normalized_url(typed: &str) -> Option<String> {
    let url = typed.trim();
    if url.is_empty() {
        return None;
    }
    Some(if url.contains("://") {
        url.to_owned()
    } else {
        format!("https://{url}")
    })
}

/// One line describing a catalog's options, under its URL in the list.
pub(crate) fn options_summary(catalog: &UrlCatalog) -> String {
    let mut parts = vec![match catalog.search_depth {
        0 => "this page only".to_owned(),
        1 => "links 1 deep".to_owned(),
        depth => format!("links {depth} deep"),
    }];
    if catalog.is_paged() {
        parts.push(format!(
            "pages {} on, up to {}",
            catalog.first_page, catalog.page_limit
        ));
    }
    parts.push(format!(
        "{} {}",
        if catalog.save_videos_to_disk {
            "saved videos"
        } else {
            "streamed videos"
        },
        video_quality_label(catalog.max_video_height)
    ));
    if catalog.scroll_for_more {
        parts.push("scrolled".to_owned());
    }
    if catalog.as_folder {
        parts.push("one folder".to_owned());
    }
    parts.join(" | ")
}

/// The text box, the steppers, the checkboxes, the add button and the list.
pub(crate) fn spawn_url_catalog_form(parent: &mut ChildSpawnerCommands) {
    spawn_url_field(parent);
    spawn_stepper_row(
        parent,
        ViewerUiText::StartUrlNumber(UrlCatalogNumber::SearchDepth),
        UrlCatalogNumber::SearchDepth,
    );
    parent
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(10.0),
                ..default()
            },
            ViewerUiPanel::StartUrlPageOptions,
        ))
        .with_children(|pages| {
            spawn_stepper_row(
                pages,
                ViewerUiText::StartUrlNumber(UrlCatalogNumber::FirstPage),
                UrlCatalogNumber::FirstPage,
            );
            spawn_stepper_row(
                pages,
                ViewerUiText::StartUrlNumber(UrlCatalogNumber::PageLimit),
                UrlCatalogNumber::PageLimit,
            );
        });
    spawn_checkbox_row(
        parent,
        ViewerUiButton::ToggleUrlSaveVideos,
        ViewerUiText::UrlSaveVideosMark,
        "Save videos to disk",
    );
    spawn_stepper_row(
        parent,
        ViewerUiText::StartUrlNumber(UrlCatalogNumber::MaxVideoHeight),
        UrlCatalogNumber::MaxVideoHeight,
    );
    spawn_checkbox_row(
        parent,
        ViewerUiButton::ToggleUrlScrollForMore,
        ViewerUiText::UrlScrollForMoreMark,
        "Pages load more when scrolled",
    );
    spawn_menu_button(
        parent,
        ViewerUiButton::StartAddUrlCatalog,
        "Add URL catalog",
    );
    for row_index in 0..START_MENU_URL_ROWS {
        spawn_url_catalog_row(parent, row_index);
    }
    spawn_text(parent, ViewerUiText::StartUrlCatalogsSummary);
}

fn spawn_url_field(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            Button,
            Node {
                width: Val::Percent(100.0),
                min_height: Val::Px(32.0),
                padding: UiRect::horizontal(Val::Px(8.0)),
                align_items: AlignItems::Center,
                border: UiRect::all(Val::Px(1.0)),
                overflow: Overflow::clip(),
                border_radius: BorderRadius::all(Val::Px(6.0)),
                ..default()
            },
            BorderColor::all(Color::srgb(0.22, 0.68, 1.0)),
            BackgroundColor(Color::srgba(0.06, 0.07, 0.09, 0.95)),
            ViewerUiButton::StartEditUrl,
            TextEntryBox(TextEntryTarget::CatalogUrl),
        ))
        .with_child((
            Text::new(""),
            TextFont {
                font_size: 12.0,
                ..default()
            },
            TextColor(Color::srgb(0.94, 0.96, 0.98)),
            ViewerUiText::StartUrlField,
        ));
}

fn spawn_stepper_row(
    parent: &mut ChildSpawnerCommands,
    label: ViewerUiText,
    number: UrlCatalogNumber,
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            align_items: AlignItems::Center,
            justify_content: JustifyContent::SpaceBetween,
            column_gap: Val::Px(8.0),
            ..default()
        })
        .with_children(|row| {
            spawn_text(row, label);
            row.spawn(Node {
                column_gap: Val::Px(6.0),
                ..default()
            })
            .with_children(|buttons| {
                spawn_button(
                    buttons,
                    ViewerUiButton::StepUrlNumber(number, Step::Lower),
                    "-",
                );
                spawn_button(
                    buttons,
                    ViewerUiButton::StepUrlNumber(number, Step::Higher),
                    "+",
                );
            });
        });
}

/// One listed URL catalog: its URL and options, and a remove button.
fn spawn_url_catalog_row(parent: &mut ChildSpawnerCommands, row_index: usize) {
    parent
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                min_height: Val::Px(36.0),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::SpaceBetween,
                column_gap: Val::Px(8.0),
                padding: UiRect::axes(Val::Px(8.0), Val::Px(4.0)),
                border: UiRect::all(Val::Px(1.0)),
                border_radius: BorderRadius::all(Val::Px(6.0)),
                ..default()
            },
            BorderColor::all(Color::srgba(0.64, 0.70, 0.78, 0.35)),
            BackgroundColor(Color::srgba(0.06, 0.07, 0.09, 0.85)),
            ViewerUiPanel::StartUrlCatalogRow(row_index),
        ))
        .with_children(|row| {
            row.spawn((
                Text::new(""),
                TextFont {
                    font_size: 11.5,
                    ..default()
                },
                TextColor(Color::srgb(0.86, 0.90, 0.96)),
                ViewerUiText::StartUrlCatalogLabel(row_index),
            ));
            row.spawn((
                Button,
                Node {
                    width: Val::Px(24.0),
                    height: Val::Px(22.0),
                    justify_content: JustifyContent::Center,
                    align_items: AlignItems::Center,
                    border_radius: BorderRadius::all(Val::Px(5.0)),
                    ..default()
                },
                BackgroundColor(button_color(false, false)),
                ViewerUiButton::StartRemoveUrlCatalog(row_index),
            ))
            .with_child((
                Text::new("x"),
                TextFont {
                    font_size: 12.0,
                    ..default()
                },
                TextColor(Color::srgb(0.94, 0.96, 0.98)),
            ));
        });
}

/// The form's text for `text_kind`, or `None` for text it does not own.
pub(crate) fn url_form_text(
    text_kind: ViewerUiText,
    start_menu: &StartMenuState,
    text_entry: &TextEntry,
) -> Option<String> {
    let draft = &start_menu.url_draft;
    let mark = |checked: bool| if checked { "X" } else { "" }.to_owned();
    Some(match text_kind {
        ViewerUiText::StartUrlField => match text_entry.text(TextEntryTarget::CatalogUrl) {
            Some(typed) => format!("{}|", truncate_path_label(typed, URL_FIELD_CHARS)),
            None if draft.url.is_empty() => {
                "Click, then type or paste a URL (* marks a page number)".to_owned()
            }
            None => truncate_path_label(&draft.url, URL_FIELD_CHARS),
        },
        ViewerUiText::StartUrlNumber(UrlCatalogNumber::SearchDepth) => match draft.search_depth {
            0 => "Search depth 0 (this page only)".to_owned(),
            depth => format!("Search depth {depth} (same-site links)"),
        },
        ViewerUiText::StartUrlNumber(UrlCatalogNumber::FirstPage) => {
            format!("First page number {}", draft.first_page)
        }
        ViewerUiText::StartUrlNumber(UrlCatalogNumber::PageLimit) => {
            format!("Up to {} pages", draft.page_limit)
        }
        ViewerUiText::StartUrlNumber(UrlCatalogNumber::MaxVideoHeight) => {
            format!(
                "Video quality {}",
                video_quality_label(draft.max_video_height)
            )
        }
        ViewerUiText::UrlSaveVideosMark => mark(draft.save_videos_to_disk),
        ViewerUiText::UrlScrollForMoreMark => mark(draft.scroll_for_more),
        ViewerUiText::StartUrlCatalogLabel(row_index) => start_menu
            .url_catalogs
            .get(row_index)
            .map(|catalog| {
                format!(
                    "{}\n{}",
                    truncate_path_label(&catalog.url, URL_ROW_CHARS),
                    options_summary(catalog)
                )
            })
            .unwrap_or_default(),
        ViewerUiText::StartUrlCatalogsSummary => {
            let count = start_menu.url_catalogs.len();
            if count == 0 {
                "No URL catalogs".to_owned()
            } else if count > START_MENU_URL_ROWS {
                format!("+{} more URL catalogs", count - START_MENU_URL_ROWS)
            } else {
                String::new()
            }
        }
        _ => return None,
    })
}

/// Shows the rows with a catalog to list, and the page options once the URL
/// has a `*`.
pub(crate) fn url_form_panel_display(
    panel: ViewerUiPanel,
    start_menu: &StartMenuState,
) -> Option<Display> {
    match panel {
        ViewerUiPanel::StartUrlPageOptions => Some(display_if(start_menu.url_draft.is_paged())),
        ViewerUiPanel::StartUrlCatalogRow(row_index) => {
            Some(display_if(row_index < start_menu.url_catalogs.len()))
        }
        _ => None,
    }
}

/// Carries what is typed into the URL box over to the draft as it is
/// typed, so the text survives the click on "Add URL catalog" that ends the
/// edit.
pub fn apply_url_typing(text_entry: Res<TextEntry>, mut start_menu: ResMut<StartMenuState>) {
    if let Some(typed) = text_entry.text(TextEntryTarget::CatalogUrl) {
        if start_menu.url_draft.url != typed {
            start_menu.url_draft.url = typed.to_owned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steppers_stay_within_their_ranges() {
        let mut draft = UrlCatalog::new("https://example.com/*");
        step_number(&mut draft, UrlCatalogNumber::SearchDepth, Step::Lower);
        assert_eq!(draft.search_depth, 0);
        for _ in 0..10 {
            step_number(&mut draft, UrlCatalogNumber::SearchDepth, Step::Higher);
        }
        assert_eq!(draft.search_depth, UrlCatalog::MAX_SEARCH_DEPTH);

        assert_eq!(draft.page_limit, 20);
        step_number(&mut draft, UrlCatalogNumber::PageLimit, Step::Higher);
        assert_eq!(draft.page_limit, 50);
        draft.page_limit = 7;
        step_number(&mut draft, UrlCatalogNumber::PageLimit, Step::Lower);
        assert_eq!(draft.page_limit, 5);
        draft.page_limit = 1;
        step_number(&mut draft, UrlCatalogNumber::PageLimit, Step::Lower);
        assert_eq!(draft.page_limit, 1);
        draft.page_limit = 1000;
        step_number(&mut draft, UrlCatalogNumber::PageLimit, Step::Higher);
        assert_eq!(draft.page_limit, UrlCatalog::MAX_PAGE_LIMIT);
    }

    #[test]
    fn a_typed_url_gains_a_scheme_and_loses_surrounding_space() {
        assert_eq!(normalized_url("   "), None);
        assert_eq!(
            normalized_url(" example.com/a/* ").as_deref(),
            Some("https://example.com/a/*")
        );
        assert_eq!(
            normalized_url("http://example.com").as_deref(),
            Some("http://example.com")
        );
    }

    #[test]
    fn the_summary_names_page_options_only_for_numbered_urls() {
        let mut catalog = UrlCatalog::new("https://example.com/gallery");
        assert_eq!(
            options_summary(&catalog),
            "this page only | streamed videos up to 720p"
        );
        catalog.url.push_str("/*");
        catalog.search_depth = 2;
        catalog.save_videos_to_disk = true;
        catalog.max_video_height = None;
        catalog.scroll_for_more = true;
        assert_eq!(
            options_summary(&catalog),
            "links 2 deep | pages 1 on, up to 20 | saved videos best available | scrolled"
        );
    }

    #[test]
    fn video_quality_steps_through_common_heights_up_to_best() {
        let mut draft = UrlCatalog::new("https://example.com");
        assert_eq!(draft.max_video_height, Some(720));
        let mut step = |direction| {
            step_number(&mut draft, UrlCatalogNumber::MaxVideoHeight, direction);
            draft.max_video_height
        };
        assert_eq!(step(Step::Higher), Some(1080));
        assert_eq!(step(Step::Higher), Some(1440));
        assert_eq!(step(Step::Higher), Some(2160));
        assert_eq!(step(Step::Higher), None);
        assert_eq!(step(Step::Higher), None);
        assert_eq!(step(Step::Lower), Some(2160));
        for _ in 0..10 {
            step(Step::Lower);
        }
        assert_eq!(step(Step::Lower), Some(360));
    }
}
