//! Drawing. Only visible rows are drawn; covers come from the `Images` cache (a miss draws a
//! placeholder and starts the load), so a frame never waits on network or disk.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear};
use ratatui_image::Image;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{App, Help, Input, LyricsState, PickerEntry, Prompt};
use super::focus::Pane;
use super::images::Images;
use super::keys::{Action, format_keys};
use super::pages::{DataKey, Item, PageKind, Tab, TrackRole, format_age, format_ms};
use crate::covers::CoverSize;
use crate::models::{ContextRef, Track};
use crate::player::PlayState;
use crate::queue::Repeat;
use crate::remote::Target;

const ACCENT: Color = Color::Rgb(30, 215, 96);
const DIM: Color = Color::Rgb(140, 140, 150);
const FAINT: Color = Color::Rgb(90, 90, 100);
const BORDER: Color = Color::Rgb(70, 70, 80);
const SEL_FOCUSED: Color = Color::Rgb(52, 52, 66);
const SEL_UNFOCUSED: Color = Color::Rgb(34, 34, 42);
const PLACEHOLDER: Color = Color::Rgb(40, 40, 48);
const LIKED_BG: Color = Color::Rgb(80, 56, 170);
const ERROR: Color = Color::Rgb(240, 90, 90);
/// Remote control indicator (keys control another device / a Jam).
const REMOTE: Color = Color::Rgb(170, 150, 255);
const SIDEBAR_W: u16 = 30;
const BAR_H: u16 = 6;

pub fn draw(f: &mut Frame, app: &mut App, img: &mut Images) {
    img.begin_frame();
    let area = f.area();
    let [body, bar, status] = Layout::vertical([Constraint::Min(6), Constraint::Length(BAR_H), Constraint::Length(1)]).areas(area);
    let side_w = SIDEBAR_W.min(body.width / 3);
    let [side, main] = Layout::horizontal([Constraint::Length(side_w), Constraint::Min(10)]).areas(body);
    let nav_h = (Tab::ALL.len() as u16 + 2).min(side.height / 2);
    let [nav, lib] = Layout::vertical([Constraint::Length(nav_h), Constraint::Min(3)]).areas(side);
    app.panes = vec![(Pane::Nav, nav), (Pane::Library, lib), (Pane::Main, main), (Pane::Player, bar)];

    draw_nav(f, app, nav);
    draw_library(f, app, lib);
    draw_main(f, app, img, main);
    draw_bar(f, app, img, bar);
    draw_status(f, app, img, status);
    if app.picker.is_some() {
        draw_picker(f, app, area);
    }
    if app.playlist_picker.is_some() {
        draw_playlist_picker(f, app, area);
    }
    if let Some(help) = &app.help {
        draw_help(f, app, help, area);
    }
}

fn block(title: impl Into<Line<'static>>, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { ACCENT } else { BORDER }))
        .title(title.into().style(Style::default().fg(if focused { ACCENT } else { Color::Gray }).add_modifier(Modifier::BOLD)))
}

/// Cut to `width` columns, with … when cut.
fn fit(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > width - 1 {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn put(buf: &mut Buffer, x: u16, y: u16, s: &str, width: u16, style: Style) -> u16 {
    if width == 0 {
        return x;
    }
    let s = fit(s, width as usize);
    buf.set_stringn(x, y, &s, width as usize, style).0
}

fn put_right(buf: &mut Buffer, right: u16, y: u16, s: &str, style: Style) -> u16 {
    let w = s.width() as u16;
    let x = right.saturating_sub(w);
    buf.set_stringn(x, y, s, w as usize, style);
    x
}

// --- sidebar ---

fn draw_nav(f: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Pane::Nav;
    let b = block(" fastui ", focused);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let root = app.root_tab();
    let buf = f.buffer_mut();
    for (i, tab) in Tab::ALL.iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        let row = Rect::new(inner.x, y, inner.width, 1);
        if focused && i == app.nav_sel {
            buf.set_style(row, Style::default().bg(SEL_FOCUSED));
        }
        let active = *tab == root;
        let style = if active { Style::default().fg(ACCENT).add_modifier(Modifier::BOLD) } else { Style::default() };
        let x = put(buf, inner.x + 1, y, &format!("{} ", i + 1), 2, Style::default().fg(FAINT));
        put(buf, x + 1, y, tab.title(), inner.width.saturating_sub(4), style);
    }
}

fn draw_library(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Pane::Library;
    let b = block(" Library ", focused);
    let mut inner = b.inner(area);
    f.render_widget(b, area);
    let view = app.library_view();
    if let Some(filter) = &app.lib_filter
        && inner.height > 1
    {
        inner.height -= 1;
        let editing = app.input == Some(Input::LibraryFilter);
        draw_filter_line(f.buffer_mut(), inner, inner.bottom(), filter, editing, view.len());
    }
    let h = inner.height as usize;
    if h == 0 {
        return;
    }
    if app.lib_sel < app.lib_offset {
        app.lib_offset = app.lib_sel;
    } else if app.lib_sel >= app.lib_offset + h {
        app.lib_offset = app.lib_sel + 1 - h;
    }
    let open = match &app.top().kind {
        PageKind::Context(i) => Some(i.context.clone()),
        PageKind::Tab(Tab::Liked) => Some(ContextRef::Liked),
        _ => None,
    };
    let playing = app.ctl.as_ref().and_then(|c| c.queue.context()).map(|c| c.context.clone());
    let lib = app.library();
    let buf = f.buffer_mut();
    for (row, (pos, &i)) in view.iter().enumerate().skip(app.lib_offset).take(h).enumerate() {
        let y = inner.y + row as u16;
        let (ctx, name) = if i == 0 {
            (ContextRef::Liked, "♥ Liked Songs".to_string())
        } else {
            (ContextRef::Playlist(lib[i - 1].id.clone()), lib[i - 1].name.clone())
        };
        if focused && pos == app.lib_sel {
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), Style::default().bg(SEL_FOCUSED));
        }
        let style = if open.as_ref() == Some(&ctx) { Style::default().fg(ACCENT).add_modifier(Modifier::BOLD) } else { Style::default() };
        let mark = if playing.as_ref() == Some(&ctx) { "♪" } else { " " };
        put(buf, inner.x, y, mark, 1, Style::default().fg(ACCENT));
        put(buf, inner.x + 1, y, &name, inner.width.saturating_sub(1), style);
    }
    if view.is_empty() {
        put(buf, inner.x + 1, inner.y, "no matches", inner.width.saturating_sub(1), Style::default().fg(DIM));
    } else if lib.is_empty() {
        let msg = if app.loading.contains(&DataKey::Playlists) {
            "loading playlists…".to_string()
        } else if let Some(e) = app.errors.get(&DataKey::Playlists) {
            format!("error: {e}")
        } else {
            String::new()
        };
        if inner.height > 1 {
            put(buf, inner.x + 1, inner.y + 1, &msg, inner.width.saturating_sub(1), Style::default().fg(DIM));
        }
    }
}

// --- main ---

fn page_state(app: &App) -> (Option<DataKey>, bool, Option<String>) {
    let key = match &app.top().kind {
        PageKind::Tab(Tab::Search) => (!app.search_query.is_empty()).then(|| DataKey::Search(app.search_query.clone())),
        _ => app.top().data_key(),
    };
    let loading = key.as_ref().is_some_and(|k| app.loading.contains(k));
    let error = key.as_ref().and_then(|k| app.errors.get(k).cloned());
    (key, loading, error)
}

fn draw_main(f: &mut Frame, app: &mut App, img: &mut Images, area: Rect) {
    let focused = app.focus == Pane::Main;
    let (key, loading, error) = page_state(app);
    let page = app.top();
    let mut right = Vec::new();
    if loading {
        right.push(Span::styled(if page.has_data { " refreshing… " } else { " loading… " }, Style::default().fg(DIM)));
    }
    if error.is_some() {
        right.push(Span::styled(" error ", Style::default().fg(ERROR)));
    }
    let back = if app.stack.len() > 1 { "‹ " } else { "" };
    let saved = if matches!(&page.kind, PageKind::Context(i) if app.in_library(&i.context)) { " ♥" } else { "" };
    let b = block(format!(" {back}{}{saved} ", page.title()), focused).title_top(Line::from(right).alignment(Alignment::Right));
    let inner = b.inner(area);
    f.render_widget(b, area);
    if page.kind == PageKind::NowPlaying {
        draw_now_playing(f, app, img, inner);
        return;
    }
    let mut list = inner;
    // Search box.
    if page.kind == PageKind::Tab(Tab::Search) {
        let editing = app.input == Some(Input::Search);
        let style = if editing { Style::default().fg(Color::White) } else { Style::default().fg(DIM) };
        let text = if app.search_text.is_empty() && !editing { "press / to search".to_string() } else { app.search_text.clone() };
        let buf = f.buffer_mut();
        let x = put(buf, list.x + 1, list.y, "/ ", 2, Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
        let end = put(buf, x, list.y, &text, list.width.saturating_sub(4), style);
        if editing {
            put(buf, end, list.y, "█", 1, Style::default().fg(ACCENT));
        }
        list.y += 2;
        list.height = list.height.saturating_sub(2);
    } else if !page.subtitle.is_empty() && list.height > 4 {
        put(f.buffer_mut(), list.x + 1, list.y, &page.subtitle, list.width.saturating_sub(2), Style::default().fg(DIM));
        list.y += 1;
        list.height = list.height.saturating_sub(1);
    }
    // Filter line.
    if let Some(filter) = &page.filter {
        list.height = list.height.saturating_sub(1);
        let editing = app.input == Some(Input::Filter);
        draw_filter_line(f.buffer_mut(), list, list.bottom(), filter, editing, page.view.len());
    }
    if page.view.is_empty() {
        let (msg, style) = if let Some(e) = &error {
            (format!("error: {e}"), Style::default().fg(ERROR))
        } else if loading || (!page.has_data && key.is_some()) {
            (format!("loading {}…", key.as_ref().map(|k| k.label()).unwrap_or_default()), Style::default().fg(DIM))
        } else if page.kind == PageKind::Tab(Tab::Search) && app.search_query.is_empty() {
            ("Type a query, Enter searches (results also show while typing).".into(), Style::default().fg(DIM))
        } else if page.kind == PageKind::Tab(Tab::Queue) {
            ("Queue is empty: play a track or a playlist.".into(), Style::default().fg(DIM))
        } else if page.filter.is_some() {
            ("no matches".into(), Style::default().fg(DIM))
        } else {
            ("nothing here".into(), Style::default().fg(DIM))
        };
        if list.height > 0 {
            put(f.buffer_mut(), list.x + 1, list.y, &msg, list.width.saturating_sub(2), style);
        }
        return;
    }
    // Position on the bottom border.
    draw_list(f, app, img, list, focused, inner.bottom());
}

fn draw_filter_line(buf: &mut Buffer, area: Rect, y: u16, filter: &str, editing: bool, matches: usize) {
    let x = put(buf, area.x + 1, y, "filter: ", 8, Style::default().fg(ACCENT));
    let end = put(buf, x, y, filter, area.width.saturating_sub(12), Style::default());
    if editing {
        put(buf, end, y, "█", 1, Style::default().fg(ACCENT));
    }
    let n = format!("{matches} match{}", if matches == 1 { "" } else { "es" });
    if end + 3 + n.chars().count() as u16 <= area.right() {
        put_right(buf, area.right().saturating_sub(1), y, &n, Style::default().fg(DIM));
    }
}

fn draw_list(f: &mut Frame, app: &mut App, img: &mut Images, area: Rect, focused: bool, pos_y: u16) {
    let first = app.top_mut().scroll_into_view(area.height);
    let missing = draw_rows(f, app, img, area, focused, pos_y, first);
    app.want_mosaics(missing);
}

/// Draws the visible rows; returns the playlists among them whose mosaic isn't known yet.
fn draw_rows(f: &mut Frame, app: &App, img: &mut Images, area: Rect, focused: bool, pos_y: u16, first: usize) -> Vec<String> {
    let mut missing = Vec::new();
    let page = app.top();
    let playing_track = app.current_track();
    let playing_id = playing_track.as_ref().map(|t| t.id.as_str());
    // Every row there is liked: no hearts.
    let show_liked = page.kind != PageKind::Tab(Tab::Liked);
    let show_saved = !matches!(page.kind, PageKind::Tab(Tab::Albums | Tab::Artists));
    // Album pages: every row has the same album.
    let show_album = !matches!(&page.kind, PageKind::Context(i) if matches!(i.context, ContextRef::Album(_)));
    let mut y = area.y;
    for vi in first..page.view.len() {
        let item = &page.items[page.view[vi]];
        let h = item.height();
        if y + h > area.bottom() {
            break;
        }
        let row = Rect::new(area.x, y, area.width, h);
        let selected = vi == page.sel;
        match item {
            Item::Header(t) => {
                put(f.buffer_mut(), row.x + 1, y, t, row.width.saturating_sub(2), Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
            }
            Item::Info(t) => {
                put(f.buffer_mut(), row.x + 1, y, t, row.width.saturating_sub(2), Style::default().fg(DIM));
            }
            Item::Track { track, role, note } => {
                let playing = playing_id == Some(track.id.as_str()) && !matches!(role, TrackRole::Queued(_) | TrackRole::Upcoming(_) | TrackRole::RemoteNext(_));
                let liked = show_liked && app.liked.contains(&track.id);
                draw_track_row(f, img, row, track, RowFlags { selected, focused, playing, liked, album: show_album }, *note);
            }
            Item::Context { info, played_at } => {
                if info.image_url.is_none()
                    && img.active()
                    && let ContextRef::Playlist(id) = &info.context
                    && !app.mosaics.contains_key(id)
                {
                    missing.push(id.clone());
                }
                let cover = Cover { url: app.context_cover(info), liked: info.context == ContextRef::Liked };
                let text = draw_row_base(f, img, row, cover, selected, focused);
                let buf = f.buffer_mut();
                let age = played_at.map(format_age);
                let right = match &age {
                    Some(a) => put_right(buf, text.right().saturating_sub(1), y, a, Style::default().fg(FAINT)).saturating_sub(1),
                    None => text.right(),
                };
                let w = right.saturating_sub(text.x);
                let saved = show_saved && app.in_library(&info.context);
                let end = put(buf, text.x, y, &info.title, w.saturating_sub(if saved { 2 } else { 0 }), Style::default().add_modifier(Modifier::BOLD));
                if saved {
                    put(buf, end + 1, y, "♥", 1, Style::default().fg(ACCENT));
                }
                put(buf, text.x, y + 1, &info.subtitle, w, Style::default().fg(DIM));
            }
        }
        y += h;
    }
    // Scroll position.
    if page.view.len() > 1 && area.height > 2 {
        let pos = format!("{}/{}", page.sel + 1, page.view.len());
        let buf = f.buffer_mut();
        if pos_y < buf.area.bottom() {
            put_right(buf, area.right().saturating_sub(1), pos_y, &format!(" {pos} "), Style::default().fg(FAINT));
        }
    }
    missing
}

struct Cover<'a> {
    url: Option<&'a str>,
    liked: bool,
}

/// Selection background, cover (or placeholder); returns the text area.
fn draw_row_base(f: &mut Frame, img: &mut Images, row: Rect, cover: Cover<'_>, selected: bool, focused: bool) -> Rect {
    let cols = if img.enabled { img.row_cols } else { 0 };
    let text = Rect::new(row.x + cols + 2, row.y, row.width.saturating_sub(cols + 2), row.height);
    if selected {
        let bg = if focused { SEL_FOCUSED } else { SEL_UNFOCUSED };
        f.buffer_mut().set_style(Rect::new(text.x.saturating_sub(1), row.y, text.width + 1, row.height), Style::default().bg(bg));
        if focused {
            let buf = f.buffer_mut();
            for dy in 0..row.height {
                buf.set_stringn(row.x, row.y + dy, "▌", 1, Style::default().fg(ACCENT));
            }
        }
    }
    if cols > 0 {
        let rect = Rect::new(row.x + 1, row.y, cols, row.height);
        draw_cover(f, img, rect, cover, img.row_size);
    }
    text
}

fn draw_cover(f: &mut Frame, img: &mut Images, rect: Rect, cover: Cover<'_>, size: CoverSize) {
    if let Some(url) = cover.url
        && let Some(p) = img.get(url, size, rect.width, rect.height)
    {
        let s = p.size();
        let x = rect.x + rect.width.saturating_sub(s.width) / 2;
        let y = rect.y + rect.height.saturating_sub(s.height) / 2;
        f.render_widget(Image::new(p), Rect::new(x, y, s.width.min(rect.width), s.height.min(rect.height)));
        return;
    }
    let (bg, glyph, fg) = if cover.liked { (LIKED_BG, "♥", Color::White) } else { (PLACEHOLDER, "♪", FAINT) };
    let buf = f.buffer_mut();
    buf.set_style(rect, Style::default().bg(bg));
    let cy = rect.y + rect.height.saturating_sub(1) / 2;
    buf.set_stringn(rect.x + rect.width.saturating_sub(1) / 2, cy, glyph, 1, Style::default().fg(fg).bg(bg));
}

struct RowFlags {
    selected: bool,
    focused: bool,
    playing: bool,
    liked: bool,
    album: bool,
}

fn draw_track_row(f: &mut Frame, img: &mut Images, row: Rect, t: &Track, flags: RowFlags, note: Option<&str>) {
    let RowFlags { selected, focused, playing, liked, album } = flags;
    let text = draw_row_base(f, img, row, Cover { url: t.image_url.as_deref(), liked: false }, selected, focused);
    let buf = f.buffer_mut();
    let y = row.y;
    let dur = if t.duration_ms > 0 { format_ms(t.duration_ms) } else { String::new() };
    let right = put_right(buf, text.right().saturating_sub(1), y, &dur, Style::default().fg(DIM));
    let mut avail = right.saturating_sub(text.x + 1);
    // Wide: album as a column on the first line.
    if album && text.width >= 70 {
        let album_w = text.width * 30 / 100;
        let ax = right.saturating_sub(album_w + 2);
        put(buf, ax, y, &t.album, album_w, Style::default().fg(DIM));
        avail = ax.saturating_sub(text.x + 2);
    }
    let mut x = text.x;
    let title_style = if playing { Style::default().fg(ACCENT).add_modifier(Modifier::BOLD) } else { Style::default().add_modifier(Modifier::BOLD) };
    if playing {
        x = put(buf, x, y, "▶ ", 2, Style::default().fg(ACCENT));
        avail = avail.saturating_sub(2);
    }
    let heart = if liked { 2 } else { 0 };
    let end = put(buf, x, y, t.display_title(), avail.saturating_sub(heart), title_style);
    if liked {
        put(buf, end + 1, y, "♥", 1, Style::default().fg(ACCENT));
    }
    let mut second = t.artists.clone();
    if album && text.width < 70 && !t.album.is_empty() {
        second.push_str(" · ");
        second.push_str(&t.album);
    }
    let mut w = text.width.saturating_sub(1);
    if let Some(n) = note {
        let nx = put_right(buf, text.right().saturating_sub(1), y + 1, n, Style::default().fg(FAINT));
        w = nx.saturating_sub(text.x + 1);
    }
    put(buf, text.x, y + 1, &second, w, Style::default().fg(DIM));
}

// --- now playing ---

fn draw_now_playing(f: &mut Frame, app: &App, img: &mut Images, area: Rect) {
    let Some(t) = app.current_track() else {
        put(f.buffer_mut(), area.x + 1, area.y, "Nothing playing.", area.width.saturating_sub(2), Style::default().fg(DIM));
        return;
    };
    // Big cover: as tall as fits, at most ~half the width.
    let mut text = area;
    if img.enabled && area.width >= 50 && area.height >= 6 {
        let per_row = img.row_cols as f32 / 2.0;
        let mut rows = area.height.saturating_sub(1);
        let mut cols = (rows as f32 * per_row).round() as u16;
        let max_cols = area.width * 55 / 100;
        if cols > max_cols {
            cols = max_cols;
            rows = (cols as f32 / per_row).floor() as u16;
        }
        let rect = Rect::new(area.x + 1, area.y, cols, rows);
        draw_cover(f, img, rect, Cover { url: t.image_url.as_deref(), liked: false }, CoverSize::Large);
        text = Rect::new(rect.right() + 3, area.y, area.width.saturating_sub(cols + 4), area.height);
    }
    let buf = f.buffer_mut();
    let w = text.width.saturating_sub(1);
    let mut y = text.y;
    put(buf, text.x, y, t.display_title(), w, Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));
    y += 1;
    put(buf, text.x, y, &t.artists, w, Style::default());
    y += 1;
    put(buf, text.x, y, &t.album, w, Style::default().fg(DIM));
    y += 2;
    let lyr = Rect::new(text.x, y, text.width, text.bottom().saturating_sub(y));
    if lyr.height == 0 {
        return;
    }
    match app.lyrics.get(&t.id) {
        None | Some(LyricsState::Loading) => {
            put(buf, lyr.x, lyr.y, "loading lyrics…", w, Style::default().fg(DIM));
        }
        Some(LyricsState::Failed(e)) => {
            put(buf, lyr.x, lyr.y, &format!("lyrics: {e}"), w, Style::default().fg(ERROR));
        }
        Some(LyricsState::Ready(None)) => {
            put(buf, lyr.x, lyr.y, "No lyrics for this track.", w, Style::default().fg(DIM));
        }
        Some(LyricsState::Ready(Some(l))) => {
            let pos = app.position_ms();
            let current = if l.synced { l.lines.iter().rposition(|x| x.start_ms <= pos) } else { None };
            let h = lyr.height as usize;
            let start = match current {
                Some(c) => c.saturating_sub(h / 3),
                None => 0,
            };
            for (i, line) in l.lines.iter().enumerate().skip(start).take(h) {
                let style = match current {
                    Some(c) if c == i => Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    Some(c) if i < c => Style::default().fg(FAINT),
                    _ => Style::default(),
                };
                let words = if line.words.trim().is_empty() { "♪" } else { line.words.as_str() };
                put(buf, lyr.x, lyr.y + (i - start) as u16, words, w, style);
            }
            if !l.synced {
                put_right(buf, lyr.right().saturating_sub(1), lyr.bottom().saturating_sub(1), "(not synced)", Style::default().fg(FAINT));
            }
        }
    }
}

// --- bar ---

fn draw_bar(f: &mut Frame, app: &App, img: &mut Images, area: Rect) {
    let focused = app.focus == Pane::Player;
    let b = block(bar_title(app), focused);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let remote = app.remote.label();
    let Some(t) = app.current_track() else {
        let msg = match &remote {
            Some(on) => format!("Nothing playing on {on}. C: back to local playback."),
            None if app.ctl.is_none() => "starting the player…".into(),
            None => "Nothing playing. Enter plays a track, P plays a playlist/album.".into(),
        };
        put(f.buffer_mut(), inner.x + 1, inner.y, &msg, inner.width.saturating_sub(2), Style::default().fg(DIM));
        return;
    };
    let mut tx = inner.x + 1;
    if img.enabled && inner.height >= 2 {
        let rows = inner.height;
        let cols = img.row_cols * rows / 2;
        draw_cover(f, img, Rect::new(inner.x + 1, inner.y, cols, rows), Cover { url: t.image_url.as_deref(), liked: false }, CoverSize::Medium);
        tx = inner.x + cols + 3;
    }
    let w = inner.right().saturating_sub(tx + 1);
    let buf = f.buffer_mut();
    let y = inner.y;
    let liked = app.liked.contains(&t.id);
    let end = put(buf, tx, y, t.display_title(), w.saturating_sub(2), Style::default().add_modifier(Modifier::BOLD));
    if liked {
        put(buf, end + 1, y, "♥", 1, Style::default().fg(ACCENT));
    }
    put(buf, tx, y + 1, &format!("{} · {}", t.artists, t.album), w, Style::default().fg(DIM));
    if inner.height >= 3 {
        let pos = app.position_ms();
        let dur = app.playback().duration_ms;
        let (l, r) = (format_ms(pos), format_ms(dur));
        let bar_w = w.saturating_sub(l.width() as u16 + r.width() as u16 + 2) as usize;
        let done = if dur > 0 { ((pos as f64 / dur as f64) * bar_w as f64).round() as usize } else { 0 }.min(bar_w);
        let x = put(buf, tx, y + 2, &l, 10, Style::default().fg(DIM)) + 1;
        let x = put(buf, x, y + 2, &"━".repeat(done), done as u16, Style::default().fg(ACCENT));
        let x = put(buf, x, y + 2, &"─".repeat(bar_w - done), (bar_w - done) as u16, Style::default().fg(FAINT));
        put(buf, x + 1, y + 2, &r, 10, Style::default().fg(DIM));
    }
    if inner.height >= 4 && (app.ctl.is_some() || remote.is_some()) {
        let pb = app.playback();
        let state = match pb.state {
            PlayState::Playing => Span::styled("▶ playing", Style::default().fg(ACCENT)),
            PlayState::Paused => Span::styled("⏸ paused", Style::default().fg(Color::Yellow)),
            PlayState::Loading => Span::styled("… loading", Style::default().fg(DIM)),
            PlayState::Stopped => Span::styled("■ stopped", Style::default().fg(DIM)),
        };
        let on = |b: bool| if b { Style::default().fg(ACCENT) } else { Style::default().fg(FAINT) };
        let repeat = match pb.repeat {
            Repeat::Off => "repeat off",
            Repeat::Context => "repeat all",
            Repeat::Track => "repeat one",
        };
        let mut spans = vec![
            state,
            Span::raw("   "),
            Span::styled(if pb.shuffle { "shuffle on" } else { "shuffle off" }, on(pb.shuffle)),
            Span::raw("   "),
            Span::styled(repeat, on(pb.repeat != Repeat::Off)),
        ];
        if let Some(v) = pb.volume {
            spans.push(Span::raw("   "));
            spans.push(Span::styled(format!("vol {v}%"), Style::default().fg(DIM)));
        }
        if let Some(c) = pb.from {
            spans.push(Span::raw("   "));
            spans.push(Span::styled(format!("from {c}"), Style::default().fg(FAINT)));
        }
        if let Some(e) = &app.remote.error {
            spans.push(Span::raw("   "));
            spans.push(Span::styled(e.clone(), Style::default().fg(ERROR)));
        }
        buf.set_line(tx, y + 3, &Line::from(spans), w);
    }
}

/// " Now Playing " plus what the keys control: a remote device/Jam (highlighted), or a hint
/// when another device plays while the keys control local.
fn bar_title(app: &App) -> Line<'static> {
    let mut spans = vec![Span::raw(" Now Playing ")];
    if let Some(to) = app.remote.switching() {
        spans.push(Span::styled(format!("⇄ switching to {to}… "), Style::default().fg(Color::Black).bg(REMOTE)));
        return Line::from(spans);
    }
    match app.remote.label() {
        Some(on) => {
            spans.push(Span::styled(format!("⇄ on {on} "), Style::default().fg(Color::Black).bg(REMOTE)));
            spans.push(Span::styled(" c devices ", Style::default().fg(DIM).remove_modifier(Modifier::BOLD)));
        }
        None => {
            spans.push(Span::styled("on this computer ", Style::default().fg(DIM).remove_modifier(Modifier::BOLD)));
            if let Some(id) = app.remote.active_device() {
                let playing = app.remote.state().is_some_and(|s| s.is_playing);
                let what = if playing { "playing" } else { "active" };
                spans.push(Span::styled(format!("· {} {what} (c to control) ", app.remote.device_name(id)), Style::default().fg(FAINT).remove_modifier(Modifier::BOLD)));
            }
        }
    }
    Line::from(spans)
}

fn draw_picker(f: &mut Frame, app: &App, area: Rect) {
    let Some(p) = &app.picker else { return };
    let entries = app.picker_entries();
    let w = area.width.saturating_sub(8).min(72);
    let h = (entries.len() as u16 + 4).min(area.height.saturating_sub(2));
    let rect = Rect::new(area.x + (area.width.saturating_sub(w)) / 2, area.y + (area.height.saturating_sub(h)) / 2, w, h);
    f.render_widget(Clear, rect);
    let b = block(" Play on (Enter move playback there · Esc close) ", true);
    let inner = b.inner(rect);
    f.render_widget(b, rect);
    let target = app.remote.target();
    let buf = f.buffer_mut();
    let tw = inner.width.saturating_sub(2);
    for (i, e) in entries.iter().enumerate().take(inner.height.saturating_sub(1) as usize) {
        let y = inner.y + i as u16;
        let (text, current, enabled) = match e {
            PickerEntry::Local => ("This fastui".to_string(), target == Target::Local, true),
            PickerEntry::Device { id, name, active, can_play } => {
                let state = if *active { if app.remote.state().is_some_and(|s| s.is_playing) { Some("playing") } else { Some("active") } } else if *can_play { None } else { Some("can't play") };
                let text = state.map_or_else(|| name.clone(), |s| format!("{name} · {s}"));
                (text, target == Target::Device(id.clone()), *active || *can_play)
            }
            PickerEntry::Jam => {
                let j = app.remote.jam();
                let host = j.map(|j| j.host_name.clone()).unwrap_or_default();
                let n = j.map_or(0, |j| j.members.len());
                (format!("Jam · {host}'s ({n} members)"), matches!(target, Target::Jam(_)), true)
            }
            PickerEntry::LeaveJam => ("Leave the Jam (this account leaves it)".to_string(), false, true),
        };
        let selected = i == p.sel;
        let mut style = if enabled { Style::default() } else { Style::default().fg(FAINT) };
        if selected {
            style = style.bg(SEL_FOCUSED);
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), Style::default().bg(SEL_FOCUSED));
        }
        let marker = if current { "▶ " } else { "  " };
        let x = put(buf, inner.x + 1, y, marker, 2, Style::default().fg(REMOTE));
        put(buf, x, y, &text, tw.saturating_sub(2), style);
    }
    if let Some(st) = &p.jam_status {
        put(buf, inner.x + 1, inner.bottom().saturating_sub(1), st, tw, Style::default().fg(DIM));
    }
}

fn draw_playlist_picker(f: &mut Frame, app: &App, area: Rect) {
    let Some(p) = &app.playlist_picker else { return };
    let w = area.width.saturating_sub(8).min(72);
    let h = (p.playlists.len() as u16 + 4).min(area.height.saturating_sub(2));
    let rect = Rect::new(area.x + (area.width.saturating_sub(w)) / 2, area.y + (area.height.saturating_sub(h)) / 2, w, h);
    f.render_widget(Clear, rect);
    let b = block(format!(" Add {} to (Enter add · Esc close) ", fit(&p.track.title, w.saturating_sub(30) as usize)), true);
    let inner = b.inner(rect);
    f.render_widget(b, rect);
    let buf = f.buffer_mut();
    let tw = inner.width.saturating_sub(2);
    let rows = inner.height.saturating_sub(1) as usize;
    let first = (p.sel + 1).saturating_sub(rows);
    for (i, pl) in p.playlists.iter().enumerate().skip(first).take(rows) {
        let y = inner.y + (i - first) as u16;
        let has = p.containing.as_ref().is_some_and(|c| c.contains(&pl.id));
        let mut style = if has { Style::default().fg(FAINT) } else { Style::default() };
        if i == p.sel {
            style = style.bg(SEL_FOCUSED);
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), Style::default().bg(SEL_FOCUSED));
        }
        let x = put(buf, inner.x + 1, y, if has { "✓ " } else { "  " }, 2, Style::default().fg(ACCENT));
        let text = if has { format!("{} · has it", pl.name) } else { pl.name.clone() };
        put(buf, x, y, &text, tw.saturating_sub(2), style);
    }
    if p.containing.is_none() {
        put(buf, inner.x + 1, inner.bottom().saturating_sub(1), "checking which have it…", tw, Style::default().fg(DIM));
    }
}

// --- status line, help ---

fn draw_status(f: &mut Frame, app: &App, img: &Images, area: Rect) {
    let buf = f.buffer_mut();
    if let Some(prompt) = &app.prompt {
        let w = area.width.saturating_sub(2);
        put(buf, area.x + 1, area.y, &prompt_line(prompt, w as usize), w, Style::default().fg(ACCENT));
        return;
    }
    let mut right = String::from("? help");
    if let Some(u) = &app.username {
        right.push_str(&format!(" · {u}"));
    }
    if img.enabled {
        right.push_str(&format!(" · {}", img.protocol_name()));
    }
    let mut rx = put_right(buf, area.right().saturating_sub(1), area.y, &right, Style::default().fg(FAINT));
    if app.update_installed.is_some() {
        rx = put_right(buf, rx.saturating_sub(1), area.y, "new version installed: restart ·", Style::default().fg(ACCENT));
    }
    let w = rx.saturating_sub(area.x + 2);
    let pending = app.keymap.pending();
    if let Some(n) = &app.notice {
        put(buf, area.x + 1, area.y, &n.text, w, Style::default().fg(if n.error { ERROR } else { Color::Gray }));
    } else if !pending.is_empty() {
        put(buf, area.x + 1, area.y, &format!("{}…", format_keys(pending)), w, Style::default().fg(Color::Gray));
    } else if let Some(mode) = app.input {
        let hint = match mode {
            Input::Search => "typing: Enter search · Esc/↓ results · Ctrl+h/j/k/l move focus",
            Input::Filter | Input::LibraryFilter => "filter: Enter keep · Esc clear",
        };
        put(buf, area.x + 1, area.y, hint, w, Style::default().fg(DIM));
    } else if let Some(e) = &app.connect_error {
        put(buf, area.x + 1, area.y, &format!("offline: {e}"), w, Style::default().fg(ERROR));
    }
}

/// The prompt in `width` columns: the end of what's typed (with the cursor) and y/n stay
/// visible; the key hint goes first, then the label is cut.
fn prompt_line(prompt: &Prompt, width: usize) -> String {
    let (label, typed, hint) = match prompt {
        Prompt::Name { text, rename: None } => ("New playlist: ".to_string(), format!("{text}█"), "   Enter create · Esc cancel"),
        Prompt::Name { text, rename: Some(p) } => (format!("Rename {}: ", p.name), format!("{text}█"), "   Enter rename · Esc cancel"),
        Prompt::Confirm(edit) => (edit.confirm().unwrap_or_default(), " y/n".to_string(), ""),
    };
    let (lw, tw) = (label.width(), typed.width());
    if lw + tw + hint.width() <= width {
        return format!("{label}{typed}{hint}");
    }
    if lw + tw <= width {
        return format!("{label}{typed}");
    }
    let label = fit(&label, width.saturating_sub(tw).max(width / 2));
    format!("{label}{}", fit_end(&typed, width.saturating_sub(label.width())))
}

/// Like `fit`, but keeps the end: "…" + the last columns.
fn fit_end(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut tail = Vec::new();
    let mut w = 0;
    for c in s.chars().rev() {
        let cw = c.width().unwrap_or(0);
        if w + cw > width - 1 {
            break;
        }
        tail.push(c);
        w += cw;
    }
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

pub enum HelpLine {
    Heading(&'static str),
    Key(String, &'static str),
    Gap,
}

/// The help overlay's rows: per category a heading and its keys, categories without a key
/// matching the filter left out.
pub fn help_lines(app: &App) -> Vec<HelpLine> {
    let mut lines = Vec::new();
    for &cat in Action::CATEGORIES {
        let keys: Vec<HelpLine> = Action::ALL
            .iter()
            .filter(|a| a.category() == cat)
            .map(|&a| {
                let keys = app.keymap.keys_for(a);
                (if keys.is_empty() { "(unbound)".to_string() } else { keys.join(" ") }, a.description())
            })
            .filter(|(keys, desc)| app.help.as_ref().is_none_or(|h| h.matches(cat, keys, desc)))
            .map(|(keys, desc)| HelpLine::Key(keys, desc))
            .collect();
        if keys.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(HelpLine::Gap);
        }
        lines.push(HelpLine::Heading(cat));
        lines.extend(keys);
    }
    lines
}

fn draw_help(f: &mut Frame, app: &App, help: &Help, area: Rect) {
    let w = area.width.saturating_sub(8).min(84);
    let h = area.height.saturating_sub(4);
    let rect = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    f.render_widget(Clear, rect);
    let title = match (help.typing, help.filter.is_empty()) {
        (true, _) => format!(" Keys /{}▏ ", help.filter),
        (false, false) => format!(" Keys /{} (Esc clear) ", help.filter),
        (false, true) => " Keys (j/k scroll, / search, Esc close) ".to_string(),
    };
    let b = block(title, true);
    let inner = b.inner(rect);
    f.render_widget(b, rect);
    let lines = help_lines(app);
    let buf = f.buffer_mut();
    if lines.is_empty() {
        put(buf, inner.x + 1, inner.y, "no matching keys", inner.width.saturating_sub(2), Style::default().fg(DIM));
        return;
    }
    let scroll = help.scroll.min(lines.len().saturating_sub(inner.height as usize));
    for (i, line) in lines.iter().skip(scroll).take(inner.height as usize).enumerate() {
        let y = inner.y + i as u16;
        match line {
            HelpLine::Heading(cat) => {
                put(buf, inner.x + 1, y, cat, inner.width.saturating_sub(2), Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED));
            }
            HelpLine::Key(keys, desc) => {
                put(buf, inner.x + 3, y, keys, 20, Style::default().fg(ACCENT));
                put(buf, inner.x + 25, y, desc, inner.width.saturating_sub(26), Style::default());
            }
            HelpLine::Gap => {}
        }
    }
}
