//! Reusable views for the leapsearch window (Everything-style result table).

use anomaly_rune_ui::{Paint, StatusPill};
use leapsearch_app::config::{IconTitleStyle, SingleClickOpen, SizeFormat};
use leapsearch_types::FileKind;
use rune::tok::{self, type_};
use rune::{
    Align, Color, El, Mods, ScrollSpec, SurfaceFit, TextDecoration, TextHighlight, col, el, icon,
    row, text,
};
use rune_theme_opencode::icons;

use crate::app::{ROW_HEIGHT, Row, SearchState, format_size, format_timestamp};
use crate::file_icons::{icon as entry_icon, type_label};

/// Horizontal inset shared by the result header and every result row.
pub(crate) const TABLE_PADDING_X: f32 = 8.0;
/// Leading glyph/icon column shared by the header and every result row.
pub(crate) const GLYPH_WIDTH: f32 = 20.0;
/// Preferred width of the right-hand preview pane, and the narrowest it shrinks to.
pub(crate) const PREVIEW_WIDTH: f32 = 288.0;
pub(crate) const PREVIEW_MIN_WIDTH: f32 = 120.0;

/// Smallest width at which a result column stays readable before the
/// responsive table lets neighbouring columns give up space first.
pub(crate) fn column_min_width(column: &str) -> f32 {
    leapsearch_app::config::column_min_width(column) as f32
}

/// Resolved pixel widths for the visible result-table columns, shared by the
/// header, virtual rows and resize handles. Stock widths stay responsive and
/// shrink toward readable minimums to fit the viewport (Path fills the
/// remainder); custom widths set by dragging a divider or editing Options keep
/// their values and widen the table for horizontal scrolling when needed.
#[derive(Clone, Debug, Default)]
pub(crate) struct ColumnLayout {
    widths: Vec<(String, f32)>,
    total_width: f32,
}

struct ColumnSpec<'a> {
    name: &'a str,
    pref: f32,
    min: f32,
    auto: bool,
}

const DEFAULT_COLUMN_WIDTHS: [(&str, u32); 7] = [
    ("Name", 230),
    ("Path", 0),
    ("Size", 96),
    ("Date Modified", 158),
    ("Date Created", 158),
    ("Date Accessed", 158),
    ("Type", 112),
];

/// Whether the configured column widths differ from the stock layout. Stock
/// widths remain responsive and squeeze into the viewport; custom widths keep
/// their values and let the result table scroll horizontally when they exceed
/// the visible width.
fn has_custom_column_widths(s: &SearchState) -> bool {
    DEFAULT_COLUMN_WIDTHS.iter().any(|&(name, default)| {
        s.config
            .view
            .column_widths
            .get(name)
            .copied()
            .unwrap_or(default)
            != default
    })
}

impl ColumnLayout {
    pub(crate) fn compute(s: &SearchState, available_width: f32) -> Self {
        let chrome = TABLE_PADDING_X * 2.0 + GLYPH_WIDTH;
        let content = (available_width - chrome).max(0.0);
        let specs: Vec<ColumnSpec<'_>> = s
            .config
            .view
            .columns
            .iter()
            .filter(|column| s.column_available(column))
            .map(|column| {
                let raw = s
                    .config
                    .view
                    .column_widths
                    .get(column)
                    .copied()
                    .unwrap_or_else(|| default_column_width_u32(column));
                let min = column_min_width(column);
                if raw == 0 {
                    ColumnSpec {
                        name: column.as_str(),
                        pref: min,
                        min,
                        auto: true,
                    }
                } else {
                    ColumnSpec {
                        name: column.as_str(),
                        pref: (raw as f32).max(min),
                        min,
                        auto: false,
                    }
                }
            })
            .collect();
        let mut widths: Vec<f32> = specs.iter().map(|spec| spec.pref).collect();
        let fixed: Vec<usize> = specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| !spec.auto)
            .map(|(i, _)| i)
            .collect();
        let autos: Vec<usize> = specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.auto)
            .map(|(i, _)| i)
            .collect();
        let fixed_min: f32 = fixed.iter().map(|&i| specs[i].min).sum();
        let fixed_pref: f32 = fixed.iter().map(|&i| specs[i].pref).sum();
        let auto_min: f32 = autos.iter().map(|&i| specs[i].min).sum();
        let custom = has_custom_column_widths(s);
        if custom {
            // Custom widths keep their configured values. An auto column still
            // absorbs spare room, otherwise the table widens past the viewport
            // and horizontal scrolling takes over.
            if fixed_pref > content {
                for &i in &autos {
                    widths[i] = specs[i].min;
                }
            } else {
                let leftover = (content - fixed_pref).max(0.0);
                if leftover >= auto_min {
                    let extra = leftover - auto_min;
                    let share = extra / autos.len().max(1) as f32;
                    for &i in &autos {
                        widths[i] = specs[i].min + share;
                    }
                } else {
                    for &i in &autos {
                        widths[i] = specs[i].min;
                    }
                }
            }
        } else {
            // Stock widths stay responsive: squeeze fixed columns toward their
            // minima first, then let flexible columns fill the remainder.
            if autos.is_empty() {
                if fixed_pref > content {
                    shrink_fixed(&mut widths, &specs, &fixed, content.max(fixed_min));
                }
            } else {
                let target_fixed = if fixed_pref + auto_min <= content {
                    fixed_pref
                } else {
                    (content - auto_min).max(fixed_min)
                };
                if target_fixed < fixed_pref {
                    shrink_fixed(&mut widths, &specs, &fixed, target_fixed);
                }
                let fixed_sum: f32 = fixed.iter().map(|&i| widths[i]).sum();
                let leftover = (content - fixed_sum).max(0.0);
                if leftover >= auto_min {
                    let extra = leftover - auto_min;
                    let share = extra / autos.len() as f32;
                    for &i in &autos {
                        widths[i] = specs[i].min + share;
                    }
                } else {
                    for &i in &autos {
                        widths[i] = specs[i].min;
                    }
                }
            }
        }
        // Always fill at least the viewport so the header/row backgrounds span
        // the full table area; wider content extends into horizontal scroll.
        let total_width = (chrome + widths.iter().sum::<f32>()).max(available_width);
        ColumnLayout {
            widths: specs
                .iter()
                .zip(widths)
                .map(|(spec, width)| (spec.name.to_owned(), width))
                .collect(),
            total_width,
        }
    }

    pub(crate) fn width(&self, column: &str) -> f32 {
        self.widths
            .iter()
            .find(|(name, _)| name == column)
            .map_or_else(|| column_min_width(column), |(_, width)| *width)
    }

    /// Total rendered table width, including chrome; larger than the viewport
    /// when custom columns overflow horizontally.
    pub(crate) fn total_width(&self) -> f32 {
        self.total_width
    }
}

fn default_column_width_u32(column: &str) -> u32 {
    DEFAULT_COLUMN_WIDTHS
        .iter()
        .find(|(name, _)| *name == column)
        .map_or(0, |(_, width)| *width)
}

fn shrink_fixed(widths: &mut [f32], specs: &[ColumnSpec<'_>], fixed: &[usize], target: f32) {
    let pref: f32 = fixed.iter().map(|&i| specs[i].pref).sum();
    let slack: f32 = fixed
        .iter()
        .map(|&i| (specs[i].pref - specs[i].min).max(0.0))
        .sum();
    let excess = (pref - target).max(0.0);
    if slack <= 0.0 || excess <= 0.0 {
        for &i in fixed {
            widths[i] = widths[i].max(specs[i].min);
        }
        return;
    }
    let factor = (excess / slack).min(1.0);
    for &i in fixed {
        let give = (widths[i] - specs[i].min).max(0.0) * factor;
        widths[i] = (widths[i] - give).max(specs[i].min);
    }
}

/// Width of the visible table columns' readable minimums, including chrome.
pub(crate) fn table_min_width(s: &SearchState) -> f32 {
    TABLE_PADDING_X * 2.0
        + GLYPH_WIDTH
        + s.config
            .view
            .columns
            .iter()
            .filter(|column| s.column_available(column))
            .map(|column| column_min_width(column))
            .sum::<f32>()
}

/// Resolves the result-table and preview widths for the current window.
pub(crate) fn table_and_preview_widths(s: &SearchState, window_width: f32) -> (f32, Option<f32>) {
    if !s.show_preview {
        return (window_width.max(0.0), None);
    }
    let min_table = table_min_width(s);
    if window_width - PREVIEW_WIDTH >= min_table {
        (window_width - PREVIEW_WIDTH, Some(PREVIEW_WIDTH))
    } else {
        let preview = (window_width - min_table).max(PREVIEW_MIN_WIDTH);
        let table = (window_width - preview).max(min_table);
        (table, Some(preview))
    }
}

fn tile_badge(kind: FileKind, name: &str) -> String {
    match kind {
        FileKind::Dir => "DIR".to_owned(),
        FileKind::Symlink => "LINK".to_owned(),
        FileKind::Other => "SPEC".to_owned(),
        FileKind::File => name
            .rsplit_once('.')
            .filter(|(stem, _)| !stem.is_empty())
            .map(|(_, ext)| ext.chars().take(4).collect::<String>().to_ascii_uppercase())
            .unwrap_or_else(|| "FILE".to_owned()),
    }
}

/// Formats a size according to the configured display mode.
#[must_use]
pub fn format_size_mode(bytes: u64, mode: SizeFormat) -> String {
    match mode {
        SizeFormat::AutoBinary => format_size(bytes),
        SizeFormat::Bytes => format!("{bytes} B"),
        SizeFormat::Kb => format!("{:.1} KB", bytes as f64 / 1024.0),
        SizeFormat::Mb => format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)),
    }
}

pub(crate) fn parse_hex_color(text: &str) -> Option<Color> {
    let hex = text.trim().strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(&hex[..6], 16).ok()?;
    let alpha = if hex.len() == 8 {
        u8::from_str_radix(&hex[6..], 16).ok()?
    } else {
        255
    };
    Some(Color::srgba_u8(
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
        alpha,
    ))
}

fn row_style(s: &SearchState, i: usize, t: tok::Theme) -> (Color, Color, bool) {
    use leapsearch_app::config::ItemStyleConfig;
    let selected = s.selected_rows.contains(&i) || s.selected_row == Some(i);
    let query = s.input_text().trim().to_ascii_lowercase();
    let highlighted = !query.is_empty()
        && s.rows
            .get(i)
            .is_some_and(|row| row.name.to_ascii_lowercase().contains(&query));
    let styles = &s.config.fonts_colors;
    let style: &ItemStyleConfig = if selected && !s.window_focused {
        if highlighted {
            &styles.inactive_selected_highlighted
        } else {
            &styles.inactive_selected
        }
    } else {
        match (selected, highlighted) {
            (true, true) => &styles.selected_highlighted,
            (true, false) => &styles.selected,
            (false, true) => &styles.highlighted,
            (false, false) => &styles.normal,
        }
    };
    let default_fill = if selected {
        match s.config.view.selection_rectangle {
            leapsearch_app::config::SelectionStyle::Outlined => t.bg,
            leapsearch_app::config::SelectionStyle::Blend => t.control_track.mix(t.bg, 0.45),
            _ => t.control_track,
        }
    } else if s.config.view.alternate_row_color && i % 2 == 1 {
        t.card
    } else {
        t.bg
    };
    let fill = style
        .background
        .as_deref()
        .and_then(parse_hex_color)
        .unwrap_or(default_fill);
    let foreground = style
        .foreground
        .as_deref()
        .and_then(parse_hex_color)
        .unwrap_or_else(|| {
            if selected {
                crate::themes::readable_text_on(fill, t.text)
            } else {
                t.text
            }
        });
    (fill, foreground, style.bold)
}

/// Style for the cell in the currently sorted column.
fn sorted_cell_style(s: &SearchState, i: usize, column: &str) -> Option<(Color, Color, bool)> {
    let sorted_column = match s.sort_key {
        leapsearch_app::workers::SortKey::Name => "Name",
        leapsearch_app::workers::SortKey::Path => "Path",
        leapsearch_app::workers::SortKey::Size => "Size",
        leapsearch_app::workers::SortKey::Modified => "Date Modified",
        leapsearch_app::workers::SortKey::Created => "Date Created",
        leapsearch_app::workers::SortKey::Accessed => "Date Accessed",
        leapsearch_app::workers::SortKey::Type | leapsearch_app::workers::SortKey::Extension => {
            "Type"
        }
        _ => return None,
    };
    if sorted_column != column {
        return None;
    }
    let selected = s.selected_rows.contains(&i) || s.selected_row == Some(i);
    if selected {
        return None;
    }
    let query = s.input_text().trim().to_ascii_lowercase();
    let highlighted = !query.is_empty()
        && s.rows
            .get(i)
            .is_some_and(|row| row.name.to_ascii_lowercase().contains(&query));
    let style = if highlighted {
        &s.config.fonts_colors.current_sort_highlighted
    } else {
        &s.config.fonts_colors.current_sort
    };
    let fg = style.foreground.as_deref().and_then(parse_hex_color);
    let bg = style.background.as_deref().and_then(parse_hex_color);
    if fg.is_none() && bg.is_none() && !style.bold {
        return None;
    }
    Some((
        bg.unwrap_or(Color::TRANSPARENT),
        fg.unwrap_or(Color::TRANSPARENT),
        style.bold,
    ))
}

fn row_fill(s: &SearchState, i: usize, t: tok::Theme) -> Color {
    row_style(s, i, t).0
}

fn apply_row_highlights(mut el: El, s: &SearchState, t: tok::Theme) -> El {
    let terms = s.highlight_terms();
    if terms.is_empty() {
        return el;
    }
    el = el.highlight_texts(move |content| {
        let lower = content.to_ascii_lowercase();
        let mut ranges = Vec::new();
        for term in &terms {
            if term.is_empty() || lower.len() != content.len() {
                continue;
            }
            let mut offset = 0usize;
            while offset + term.len() <= lower.len() {
                let Some(pos) = lower[offset..].find(term.as_str()) else {
                    break;
                };
                let start = offset + pos;
                let end = start + term.len();
                if content.is_char_boundary(start) && content.is_char_boundary(end) {
                    ranges.push(TextHighlight::new(start..end, t.indicator.alpha(0.24)));
                }
                offset = start + term.len().max(1);
            }
        }
        ranges
    });
    el
}

/// Horizontal extent of the Path cell in row-local coordinates, used for
/// path double-click. The active layout makes hit testing match responsive
/// widths, custom resizes and horizontally scrolled rows.
fn path_column_bounds(s: &SearchState, layout: &ColumnLayout) -> Option<(f32, f32)> {
    let mut x = TABLE_PADDING_X + GLYPH_WIDTH;
    for column in &s.config.view.columns {
        if !s.column_available(column) {
            continue;
        }
        let width = layout.width(column);
        if column == "Path" {
            return Some((x, x + width));
        }
        x += width;
    }
    None
}

/// Horizontal extent of the icon + Name cell in row-local coordinates. Used
/// when Full row select is off.
fn name_select_bounds(s: &SearchState, layout: &ColumnLayout) -> Option<(f32, f32)> {
    let mut x = TABLE_PADDING_X;
    for column in &s.config.view.columns {
        if !s.column_available(column) {
            continue;
        }
        let width = layout.width(column);
        if column == "Name" {
            return Some((x, x + GLYPH_WIDTH + width));
        }
        x += width;
    }
    None
}

/// Whether a primary/ctrl/shift press at the row-local pointer position may
/// select the row.
fn row_press_allowed(s: &SearchState, layout: &ColumnLayout, tx: &rune::Tx) -> bool {
    if s.config.ui.full_row_select {
        return true;
    }
    match tx.press_point() {
        None => true,
        Some(point) => name_select_bounds(s, layout)
            .is_some_and(|(left, right)| point.x >= left && point.x <= right),
    }
}

fn icon_title_underlined(s: &SearchState) -> bool {
    match s.config.ui.underline_icon_titles {
        IconTitleStyle::Always => true,
        // Linux desktop default: icon titles are not underlined.
        IconTitleStyle::System | IconTitleStyle::Never => false,
    }
}

/// One virtualised result row using the configured visible columns and widths.
///
/// Fixed columns carry their configured width as the preferred size but are
/// allowed to shrink down to a readable minimum, so opening the preview pane
/// (or narrowing the window) compresses the table instead of collapsing Path
/// to a few points.
pub fn result_row(s: &SearchState, i: usize, layout: &ColumnLayout, t: tok::Theme) -> El {
    let item: &Row = &s.rows[i];
    let selected = s.selected_rows.contains(&i) || s.selected_row == Some(i);
    let (base_fill, fg, bold) = row_style(s, i, t);
    let bold_font = tok::TextStyle {
        weight: 700.0,
        ..type_::LABEL
    };
    let name_font = if bold { bold_font } else { type_::LABEL };
    let tabular = tok::TextStyle {
        features: "'tnum' 1",
        ..type_::LABEL
    };
    let row_label = format!(
        "{} {} {} {} {} {}",
        item.name,
        item.path,
        format_size_mode(item.size, s.config.view.size_format),
        format_timestamp(item.mtime),
        format_timestamp(item.btime),
        format_timestamp(item.atime)
    );
    let mut row_el = row()
        .key(format!("row-{i}"))
        .w_full()
        .h(ROW_HEIGHT)
        .px(TABLE_PADDING_X)
        .gap(0.0)
        .center_y()
        .fill(base_fill)
        .role("row")
        .label(row_label)
        .row_index(i + 2)
        .a11y_selected(selected)
        .drag_out(move |s: &SearchState| s.drag_item_for_row(i))
        .on_press({
            let layout = layout.clone();
            move |s: &mut SearchState, tx: &mut rune::Tx| {
                if row_press_allowed(s, &layout, tx) {
                    s.select_row(i, false, false);
                    if s.single_click_opens() {
                        s.open_row_from_single_click(i);
                    }
                }
            }
        })
        .on_press_with(Mods::CTRL, {
            let layout = layout.clone();
            move |s: &mut SearchState, tx: &mut rune::Tx| {
                if row_press_allowed(s, &layout, tx) {
                    s.select_row(i, true, false);
                }
            }
        })
        .on_press_with(Mods::SHIFT, {
            let layout = layout.clone();
            move |s: &mut SearchState, tx: &mut rune::Tx| {
                if row_press_allowed(s, &layout, tx) {
                    s.select_row(i, false, true);
                }
            }
        })
        .on_secondary_press(move |s: &mut SearchState, p, _tx| {
            s.open_context_menu(Some(i), p.x, p.y);
        })
        .on_double_press({
            let layout = layout.clone();
            move |s: &mut SearchState, tx: &mut rune::Tx| {
                if !s.selected_rows.contains(&i) {
                    s.select_single(i);
                }
                let in_path_column = tx.press_point().is_some_and(|point| {
                    path_column_bounds(s, &layout)
                        .is_some_and(|(left, right)| point.x >= left && point.x <= right)
                });
                if in_path_column && s.config.results.open_path_double_click {
                    s.reveal_selected_items();
                } else if s.config.ui.single_click_open != SingleClickOpen::Open {
                    s.open_selected_items();
                }
            }
        });
    if s.config.view.row_mouseover && !selected {
        row_el = row_el.hover(t.hover);
    }
    row_el = row_el.child(
        row()
            .key(format!("row-icon-{i}"))
            .w(GLYPH_WIDTH)
            .center_y()
            .justify_start()
            .a11y_hidden()
            .child(icon(entry_icon(item.kind, &item.name), 15.0)),
    );
    let tooltips = s.config.view.show_tooltips;
    let mut column_index = 0usize;
    for column in &s.config.view.columns {
        if !s.column_available(column) {
            continue;
        }
        column_index += 1;
        let width = layout.width(column);
        let sorted_style = sorted_cell_style(s, i, column);
        let cell_fg = sorted_style
            .and_then(|(_, fg, _)| (fg != Color::TRANSPARENT).then_some(fg))
            .unwrap_or(fg);
        let cell_bold = bold || sorted_style.is_some_and(|(_, _, bold)| bold);
        let cell_font = if cell_bold { bold_font } else { type_::LABEL };
        let cell_bg = sorted_style.and_then(|(bg, _, _)| (bg != Color::TRANSPARENT).then_some(bg));
        let with_sorted_style = |mut cell: El| {
            if let Some(bg) = cell_bg {
                cell = cell.fill(bg);
            }
            cell.role("gridcell").column_index(column_index)
        };
        row_el = match column.as_str() {
            "Name" => {
                let cell = text(item.name.as_str())
                    .key(format!("row-name-{i}"))
                    .font(if cell_bold { bold_font } else { name_font })
                    .color(cell_fg)
                    .w(width)
                    .px(6.0)
                    .truncate();
                let cell = if tooltips {
                    cell.help_when_truncated(item.name.clone())
                } else {
                    cell
                };
                row_el.child(with_sorted_style(cell))
            }
            "Path" => {
                let cell = text(item.path.as_str())
                    .font(cell_font)
                    .color(cell_fg)
                    .w(width)
                    .px(6.0)
                    .truncate();
                let cell = if tooltips {
                    cell.help_when_truncated(item.path.clone())
                } else {
                    cell
                };
                row_el.child(with_sorted_style(cell))
            }
            "Size" => row_el.child(with_sorted_style(
                text(format_size_mode(item.size, s.config.view.size_format))
                    .font(if cell_bold { bold_font } else { tabular })
                    .color(cell_fg)
                    .w(width)
                    .align(Align::End)
                    .px(6.0),
            )),
            "Date Modified" => {
                let value = format_timestamp(item.mtime);
                let cell = text(value.clone())
                    .font(cell_font)
                    .color(cell_fg)
                    .w(width)
                    .px(6.0)
                    .truncate();
                let cell = if tooltips {
                    cell.help_when_truncated(value)
                } else {
                    cell
                };
                row_el.child(with_sorted_style(cell))
            }
            "Date Created" => {
                let value = if item.btime.is_some() {
                    format_timestamp(item.btime)
                } else {
                    "—".to_owned()
                };
                let cell = text(value.clone())
                    .font(cell_font)
                    .color(cell_fg)
                    .w(width)
                    .px(6.0)
                    .truncate();
                let cell = if tooltips {
                    cell.help_when_truncated(value)
                } else {
                    cell
                };
                row_el.child(with_sorted_style(cell))
            }
            "Date Accessed" => {
                let value = if item.atime.is_some() {
                    format_timestamp(item.atime)
                } else {
                    "—".to_owned()
                };
                let cell = text(value.clone())
                    .font(cell_font)
                    .color(cell_fg)
                    .w(width)
                    .px(6.0)
                    .truncate();
                let cell = if tooltips {
                    cell.help_when_truncated(value)
                } else {
                    cell
                };
                row_el.child(with_sorted_style(cell))
            }
            "Type" => {
                let value = type_label(item.kind, &item.name);
                let cell = text(value.clone())
                    .font(cell_font)
                    .color(cell_fg)
                    .w(width)
                    .px(6.0)
                    .truncate();
                let cell = if tooltips {
                    cell.help_when_truncated(value)
                } else {
                    cell
                };
                row_el.child(with_sorted_style(cell))
            }
            _ => row_el,
        };
    }
    if selected
        && s.config.view.selection_rectangle == leapsearch_app::config::SelectionStyle::Outlined
    {
        row_el = row_el.border(1.0, t.indicator);
    }
    apply_row_highlights(row_el, s, t)
}

/// One thumbnail-grid tile: a large centered preview/type icon above the
/// filename, with Everything-style metadata in a hover tooltip.
pub fn result_tile(s: &SearchState, i: usize, width: f32, height: f32, t: tok::Theme) -> El {
    let item: &Row = &s.rows[i];
    let selected = s.selected_rows.contains(&i) || s.selected_row == Some(i);
    let (_, fg, bold) = row_style(s, i, t);
    let name_font = if bold {
        tok::TextStyle {
            weight: 700.0,
            ..type_::LABEL
        }
    } else {
        type_::LABEL
    };
    let badge = tile_badge(item.kind, &item.name);
    let visual_h = (height - 56.0).max(48.0);
    let icon_size = (visual_h * 0.34).clamp(24.0, 56.0);
    let visual = if let Some(image) = s.thumbnail_for(item) {
        el().key(format!("tile-{i}"))
            .w_full()
            .h(visual_h)
            .radius(8.0)
            .fill(t.card)
            .border(1.0, t.card_border)
            .pixels_fit(image.pixels(), SurfaceFit::Fit)
    } else {
        col()
            .key(format!("tile-{i}"))
            .w_full()
            .h(visual_h)
            .center()
            .justify_center()
            .gap(6.0)
            .radius(8.0)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(icon(entry_icon(item.kind, &item.name), icon_size).color(t.text_secondary))
            .child(
                text(badge)
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .align(Align::Center),
            )
    };
    let name_el = text(item.name.as_str())
        .key(format!("tile-name-{i}"))
        .font(name_font)
        .color(fg)
        .w_full()
        .align(Align::Center)
        .wrap()
        .max_lines(2);
    let name_el = if icon_title_underlined(s) && !item.name.is_empty() {
        name_el.text_decoration(TextDecoration::underline(0..item.name.len()))
    } else {
        name_el
    };
    let help_title = item.name.clone();
    let help_path = format!("Path: {}", item.path);
    let help_size = format!(
        "Size: {} · Type: {}",
        format_size_mode(item.size, s.config.view.size_format),
        type_label(item.kind, &item.name)
    );
    let help_modified = format!("Modified: {}", format_timestamp(item.mtime));
    let mut tile_el = col()
        .key(format!("row-{i}"))
        .w(width)
        .h(height)
        .padding(8.0)
        .gap(6.0)
        .items_center()
        .radius(8.0)
        .fill(row_fill(s, i, t))
        .role("row")
        .label(format!("{} {}", item.name, item.path))
        .drag_out(move |s: &SearchState| s.drag_item_for_row(i));
    if s.config.view.row_mouseover && !selected {
        tile_el = tile_el.hover(t.hover);
    }
    if s.config.view.show_tooltips {
        tile_el = tile_el
            .help(help_title)
            .help_row(help_path)
            .help_row(help_size)
            .help_row(help_modified);
    }
    tile_el = tile_el
        .on_press(move |s: &mut SearchState| {
            s.select_row(i, false, false);
            if s.single_click_opens() {
                s.open_row_from_single_click(i);
            }
        })
        .on_press_with(Mods::CTRL, move |s: &mut SearchState| {
            s.select_row(i, true, false)
        })
        .on_press_with(Mods::SHIFT, move |s: &mut SearchState| {
            s.select_row(i, false, true)
        })
        .on_secondary_press(move |s: &mut SearchState, p, _tx| {
            s.open_context_menu(Some(i), p.x, p.y);
        })
        .on_double_press(move |s: &mut SearchState| {
            if !s.selected_rows.contains(&i) {
                s.select_single(i);
            }
            if s.config.ui.single_click_open != SingleClickOpen::Open {
                s.open_selected_items();
            }
        })
        .child(visual)
        .child(name_el);
    if selected {
        tile_el = tile_el.border(1.0, t.indicator);
    }
    apply_row_highlights(tile_el, s, t)
}

/// Right-hand preview pane: metadata for the focused result row.
pub fn preview_pane(s: &SearchState, t: tok::Theme, p: Paint, width: f32) -> El {
    let preview_index = s
        .selected_row
        .or_else(|| s.selected_rows.iter().next().copied())
        .filter(|&index| index < s.rows.len());
    let row_data = preview_index.and_then(|index| s.rows.get(index));
    let header = row()
        .key("preview-header")
        .w_full()
        .px(12.0)
        .pt(10.0)
        .pb(8.0)
        .gap(6.0)
        .center_y()
        .child(
            icon(&icons::OUTLINE_EYE, 14.0)
                .color(t.text_secondary)
                .a11y_hidden(),
        )
        .child(
            text("Preview")
                .key("preview-title")
                .font(tok::TextStyle {
                    weight: 600.0,
                    ..type_::LABEL
                })
                .color(t.text),
        );
    let pane = col()
        .key("preview-pane")
        .w(width)
        .h_full()
        .fill(t.card)
        .border_sides([0.0, 0.0, 0.0, 1.0], t.separator)
        .child(header);
    let mut body = col()
        .key("preview-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pb(12.0)
        .gap(10.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let Some(item) = row_data else {
        return pane.child(
            body.child(
                text("Select an item to preview.")
                    .key("preview-empty")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .wrap(),
            ),
        );
    };
    let ext = item
        .name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let is_image = matches!(
        ext.as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "avif")
    );
    let mut preview_visual = if is_image {
        if let Some(image) = s.thumbnail_for(item) {
            el().key("preview-image")
                .w_full()
                .h(148.0)
                .radius(p.m.radii.md)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .pixels_fit(image.pixels(), SurfaceFit::Fit)
        } else {
            col()
                .key("preview-image")
                .w_full()
                .h(132.0)
                .center()
                .justify_center()
                .gap(8.0)
                .radius(p.m.radii.md)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(icon(entry_icon(item.kind, &item.name), 40.0))
                .child(
                    text("Decoding preview…")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
        }
    } else {
        col()
            .key("preview-image")
            .w_full()
            .h(132.0)
            .center()
            .justify_center()
            .gap(8.0)
            .radius(p.m.radii.md)
            .fill(t.bg)
            .border(1.0, t.card_border)
            .child(icon(entry_icon(item.kind, &item.name), 40.0))
            .child(
                text(type_label(item.kind, &item.name))
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .align(Align::Center),
            )
    };
    if let Some(index) = preview_index {
        preview_visual = preview_visual.drag_out(move |s: &SearchState| s.drag_item_for_row(index));
    }
    body = body
        .child(preview_visual)
        .child(
            col()
                .key("preview-identity")
                .w_full()
                .gap(2.0)
                .child(
                    text(item.name.as_str())
                        .key("preview-name")
                        .font(tok::TextStyle {
                            weight: 600.0,
                            ..type_::BODY
                        })
                        .color(t.text)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(item.path.as_str())
                        .key("preview-path")
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(el().key("preview-rule").w_full().h(1.0).fill(t.separator))
        .child(preview_fact(
            "preview-size",
            "Size",
            format_size_mode(item.size, s.config.view.size_format),
            t,
        ))
        .child(preview_fact(
            "preview-type",
            "Type",
            type_label(item.kind, &item.name),
            t,
        ))
        .child(preview_fact(
            "preview-modified",
            "Modified",
            format_timestamp(item.mtime),
            t,
        ))
        .child(preview_fact(
            "preview-created",
            "Created",
            if item.btime.is_some() {
                format_timestamp(item.btime)
            } else {
                "—".to_owned()
            },
            t,
        ))
        .child(preview_fact(
            "preview-accessed",
            "Accessed",
            format_timestamp(item.atime),
            t,
        ))
        .child(preview_fact(
            "preview-changed",
            "Changed",
            format_timestamp(item.ctime),
            t,
        ));
    if let Some(mode) = item.mode {
        body = body.child(preview_fact(
            "preview-mode",
            "Mode",
            format!("{:04o}", mode & 0o7777),
            t,
        ));
    }
    if let Some(text_preview) = s.preview_text_for(item) {
        body = body.child(
            text(text_preview)
                .key("preview-text")
                .font(type_::MONO_CAPTION)
                .color(t.text_secondary)
                .w_full()
                .padding(8.0)
                .radius(p.m.radii.sm)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .wrap(),
        );
    }
    pane.child(body)
}

fn preview_fact(key: &str, label: &str, value: String, t: tok::Theme) -> El {
    col()
        .key(key)
        .role("group")
        .label(format!("{label}: {value}"))
        .w_full()
        .gap(1.0)
        .child(
            text(label.to_owned())
                .key(format!("{key}-label"))
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
        .child(
            text(value)
                .key(format!("{key}-value"))
                .font(type_::LABEL)
                .color(t.text)
                .truncate(),
        )
}

/// Height of the bottom status bar and the temporary menu help line.
pub(crate) const STATUS_BAR_HEIGHT: f32 = 26.0;

/// StatusPill draws a single intrinsic-width label; truncate its inner label
/// so the surrounding status row can shrink it with an ellipsis instead of
/// painting across neighbouring status items.
fn truncate_pill_label(mut pill: El) -> El {
    for child in &mut pill.children {
        if child.key_ref() == Some("label") {
            let label = std::mem::replace(child, el());
            *child = label.truncate();
        }
    }
    pill
}

/// The menu help line shown in place of the status metrics while a menu or
/// context menu is open, so opening a menu never resizes the result viewport.
pub(crate) fn menu_help_bar(help: &str, t: tok::Theme) -> El {
    row()
        .key("menu-help-bar")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .px(12.0)
        .center_y()
        .fill(t.card)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.separator)
        .role("status")
        .label(help)
        .child(
            text(help)
                .key("menu-help-text")
                .font(type_::LABEL)
                .color(t.text_secondary)
                .truncate(),
        )
}

/// Bottom status bar: item count, total size, selected path, engine status,
/// coverage and query errors. When `help` is present (a menu/context menu is
/// open), the bar displays that description in the same space.
pub fn status_bar(s: &SearchState, t: tok::Theme, p: Paint, help: Option<&str>) -> El {
    if let Some(help) = help {
        return row()
            .key("status-bar")
            .w_full()
            .h(STATUS_BAR_HEIGHT)
            .fill(t.card)
            .border_sides([1.0, 0.0, 0.0, 0.0], t.separator)
            .role("status")
            .label(help)
            .child(
                row()
                    .key("menu-help-bar")
                    .w_full()
                    .h_full()
                    .px(12.0)
                    .center_y()
                    .child(
                        text(help)
                            .key("menu-help-text")
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .truncate(),
                    ),
            );
    }
    let total_size: u64 = s.total_size.unwrap_or_else(|| {
        s.rows
            .iter()
            .filter(|row| row.kind != FileKind::Dir)
            .map(|row| row.size)
            .sum()
    });
    let selected_count = s.selected_count();
    let selected_path = s
        .selected_row
        .or_else(|| s.selected_rows.iter().next().copied())
        .and_then(|index| s.rows.get(index))
        .map(|row| row.path.clone())
        .or_else(|| {
            s.config
                .roots
                .first()
                .and_then(|root| root.raw_path().ok())
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        })
        .unwrap_or_else(|| "-".to_owned());
    let error_text = s.error.clone().unwrap_or_default();
    let progress_text = s.scan_progress_text();
    let count_text = if s.config.view.show_result_count_with_selection && selected_count > 0 {
        format!("{} items, {} selected", s.total_matches, selected_count)
    } else {
        format!("{} items", s.total_matches)
    };
    let mut bar = row()
        .key("status-bar")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .px(10.0)
        .gap(10.0)
        .center_y()
        .fill(t.card)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.separator)
        .role("status")
        .label(if s.error.is_some() {
            "Query error"
        } else {
            "Search status"
        })
        .child(
            truncate_pill_label(
                StatusPill::new(count_text.clone())
                    .key("status-items")
                    .tone(anomaly_rune_ui::Tone::Muted)
                    .tabular(true)
                    .build(p),
            )
            .shrink()
            .min_w(0.0)
            .role("status")
            .label(count_text),
        );
    let tooltips = s.config.view.show_tooltips;
    if s.config.view.show_size_in_status {
        let size_text = format!(
            "Size: {}",
            format_size_mode(total_size, s.config.view.size_format)
        );
        let mut size_el = text(size_text.clone())
            .key("status-size")
            .font(type_::LABEL)
            .color(t.text_secondary)
            .shrink()
            .min_w(0.0)
            .truncate();
        if tooltips {
            size_el = size_el.help_when_truncated(size_text);
        }
        bar = bar.child(size_el);
    }
    if s.config.view.show_selected_in_status {
        let path_text = format!("Path: {selected_path}");
        let mut path_el = text(path_text.clone())
            .key("status-path")
            .font(type_::LABEL)
            .color(t.text_secondary)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .truncate();
        if tooltips {
            path_el = path_el.help_when_truncated(path_text);
        }
        bar = bar.child(path_el);
    } else {
        bar = bar.child(row().grow(1.0).min_w(0.0));
    }
    if progress_text.is_empty() {
        bar = bar.child(
            el().key("scan-progress")
                .shrink()
                .min_w(0.0)
                .role("status")
                .label(""),
        );
    } else {
        let mut progress_el = truncate_pill_label(
            StatusPill::new(progress_text.clone())
                .key("scan-progress")
                .tone(anomaly_rune_ui::Tone::Warning)
                .dot(true)
                .build(p),
        )
        .shrink()
        .min_w(0.0)
        .clip_soft(0.0)
        .role("status")
        .label(progress_text.clone());
        if tooltips {
            progress_el = progress_el.help(progress_text);
        }
        bar = bar.child(progress_el);
    }
    let mut status_el = text(s.status.as_str())
        .key("status")
        .font(type_::LABEL)
        .color(t.text_secondary)
        .shrink()
        .min_w(0.0)
        .truncate();
    if tooltips {
        status_el = status_el.help_when_truncated(s.status.clone());
    }
    let mut indexed_el = text(s.indexed_text.as_str())
        .key("indexed-count")
        .font(type_::LABEL)
        .color(t.text_secondary)
        .shrink()
        .min_w(0.0)
        .truncate();
    if tooltips {
        indexed_el = indexed_el.help_when_truncated(s.indexed_text.clone());
    }
    let mut coverage_el = text(s.coverage.as_str())
        .key("coverage")
        .font(type_::LABEL)
        .color(t.text_secondary)
        .shrink()
        .min_w(0.0)
        .truncate();
    if tooltips {
        coverage_el = coverage_el.help_when_truncated(s.coverage.clone());
    }
    let mut error_el = text(error_text.as_str())
        .key("query-error")
        .role("alert")
        .label(error_text.as_str())
        .font(type_::LABEL)
        .color(if error_text.is_empty() {
            t.text_secondary
        } else {
            p.danger()
        })
        .shrink()
        .min_w(0.0)
        .truncate();
    if tooltips {
        error_el = error_el.help_when_truncated(error_text);
    }
    bar = bar
        .child(status_el)
        .child(indexed_el)
        .child(coverage_el)
        .child(error_el);
    bar
}

#[cfg(test)]
mod tests {
    use super::*;
    use leapsearch_types::Timestamp;

    #[test]
    fn type_labels_cover_common_files_and_folders() {
        assert_eq!(type_label(FileKind::Dir, "folder"), "File folder");
        assert_eq!(type_label(FileKind::File, "main.rs"), "Rust Source File");
        assert_eq!(type_label(FileKind::File, "notes.txt"), "Text Document");
        assert_eq!(type_label(FileKind::File, ".bashrc"), "File");
        assert_eq!(type_label(FileKind::Symlink, "link"), "Symlink");
    }

    #[test]
    fn empty_or_missing_timestamps_format_empty() {
        assert_eq!(format_timestamp(None), "");
        assert_eq!(
            format_timestamp(Some(Timestamp { sec: 0, nsec: 0 })),
            "1/1/1970 12:00 AM"
        );
    }

    #[test]
    fn size_format_modes_follow_settings() {
        assert_eq!(format_size_mode(2048, SizeFormat::Bytes), "2048 B");
        assert_eq!(format_size_mode(2048, SizeFormat::Kb), "2.0 KB");
        assert_eq!(format_size_mode(2 * 1024 * 1024, SizeFormat::Mb), "2.0 MB");
        assert_eq!(format_size_mode(2048, SizeFormat::AutoBinary), "2.00 KB");
    }

    #[test]
    fn default_column_widths_match_config_schema() {
        let config = leapsearch_app::config::AppConfig::default_with_home(b"/home/test").unwrap();
        assert_eq!(config.view.column_widths.len(), DEFAULT_COLUMN_WIDTHS.len());
        for (name, width) in DEFAULT_COLUMN_WIDTHS {
            assert_eq!(
                config.view.column_widths.get(name).copied(),
                Some(width),
                "column {name} drifts from config defaults"
            );
        }
    }
}
