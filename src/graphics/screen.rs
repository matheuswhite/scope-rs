use crate::{
    graphics::{
        ansi::ANSI,
        buffer::{Buffer, BufferLine, BufferPosition, LineBytes, timestamp_fmt},
        graphics_task::SaveStats,
        palette::Palette,
        selection::{Selection, SelectionPosition},
        special_char::{SpecialCharItem, ToSpecialChar},
        theme::theme,
    },
    infra::{ByteFormat, LogLevel},
};
use chrono::{DateTime, Local};
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    },
};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::collections::BTreeSet;

pub struct Screen {
    /// Top of the viewport: `position.line` is the buffer line it starts on
    /// (`position.column` is unused, since lines wrap instead of scrolling
    /// sideways) and [`Screen::row`] how many of that line's wrapped rows are
    /// scrolled off above it.
    position: BufferPosition,
    /// Wrapped rows of `position.line` that sit above the viewport. Nonzero
    /// only while reading a line taller than the screen, or when the bottom of
    /// the history is a line that wraps: the viewport then starts mid-line so
    /// the last row ends on the last line of the pane.
    row: usize,
    /// Mirror of the graphics task's log level: a log line above it is not
    /// drawn, so it must not take rows either.
    log_level: LogLevel,
    auto_scroll: bool,
    mode: ScreenMode,
    decoder: ScreenDecoder,
    size: Rect,
    selection: Option<Selection>,
    /// Bookmarked lines, tracked by their stable [`BufferLine::id`](crate::graphics::buffer::BufferLine)
    /// so they follow a line through capacity drops and filter changes rather
    /// than pinning to a positional index that shifts underneath them.
    bookmarks: BTreeSet<u64>,
    /// Id of the bookmark the last `Tab`/`Shift+Tab` jump landed on, so repeated
    /// presses advance from where the user is instead of re-deriving an anchor
    /// from the (possibly clamped) scroll offset. Cleared when that bookmark is
    /// removed or the screen is cleared.
    current_bookmark: Option<u64>,
    /// Value of [`Buffer::evicted`](crate::graphics::buffer::Buffer::evicted)
    /// the last time the viewport was reconciled with the buffer. Its growth is
    /// how many lines have dropped off the front since, which is exactly how
    /// far a frozen viewport (and any selection) has to slide to stay on the
    /// same content — see [`Screen::update_after_new_lines`].
    evicted_seen: u64,
    /// Whether escaped control characters and other non-printable bytes are
    /// shown in the rendered view. History, filtering and search stay intact.
    special_characters_visible: bool,
}

pub struct ScreenPosition {
    pub x: u16,
    pub y: u16,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            position: Default::default(),
            row: 0,
            log_level: LogLevel::Debug,
            auto_scroll: true,
            mode: ScreenMode::Normal,
            decoder: ScreenDecoder::default(),
            size: Rect {
                x: 0,
                y: 0,
                width: u16::MAX,
                height: u16::MAX,
            },
            selection: None,
            bookmarks: BTreeSet::new(),
            current_bookmark: None,
            evicted_seen: 0,
            special_characters_visible: true,
        }
    }
}

impl Screen {
    pub fn new(hex_format: HexFormat) -> Self {
        Self {
            decoder: ScreenDecoder::new(hex_format),
            ..Self::default()
        }
    }

    const CONTENT_OFFSET_X: usize = 2 + 12; /* border space + timestamp space */
    const CONTENT_OFFSET_Y: usize = 1;

    /// Width of the border, the timestamp and the space after it, i.e. the
    /// first screen column of a line's text.
    const TIMESTAMP_WIDTH: usize = Self::CONTENT_OFFSET_X - 1;

    /// Rows of the pane that hold lines, border excluded.
    fn visible_height(&self) -> usize {
        self.size.height.saturating_sub(2) as usize
    }

    /// Columns a line's text can use before it wraps: what is left of the pane
    /// once the left border, the timestamp and the right border (which carries
    /// the scrollbar) are taken out.
    fn content_width(&self) -> usize {
        (self.size.width as usize)
            .saturating_sub(Self::CONTENT_OFFSET_X + 1)
            .max(1)
    }

    /// Splits `len` characters into rows of at most `width`, as `(start, end)`
    /// character ranges. An empty line is still one (blank) row.
    fn wrap(len: usize, width: usize) -> Vec<(usize, usize)> {
        if len == 0 {
            return vec![(0, 0)];
        }

        (0..len)
            .step_by(width.max(1))
            .map(|start| (start, (start + width.max(1)).min(len)))
            .collect()
    }

    /// Whether `line` is drawn at all: a log line above the log level is not.
    fn is_shown(&self, line: &BufferLine<LineBytes>) -> bool {
        line.level
            .is_none_or(|level| level as u32 <= self.log_level as u32)
    }

    fn decode_line(&self, line: &BufferLine<LineBytes>) -> BufferLine<String> {
        let decoder = if line.level.is_some() {
            ScreenDecoder::utf8(self.decoder.hex_format())
        } else {
            self.decoder
        };

        line.decode(decoder)
    }

    /// `line` as the screen shows it, timestamp included but not yet wrapped,
    /// with `selection` painted on it.
    fn styled_line(
        &self,
        line: &BufferLine<LineBytes>,
        selection: Option<&Selection>,
    ) -> Line<'static> {
        self.mode
            .to_lines(
                vec![self.decode_line(line)],
                selection,
                &self.bookmarks,
                self.current_bookmark,
                self.decoder.hex_format(),
                self.decoder.is_hex(),
                self.special_characters_visible,
            )
            .pop()
            .expect("one line in, one line out")
    }

    /// The rows `line` takes on screen, as character ranges of its text — empty
    /// when the line is not shown. This is the one place the wrapping is
    /// decided, so drawing, scrolling and the mouse can never disagree on it.
    fn layout(&self, line: &BufferLine<LineBytes>) -> Vec<(usize, usize)> {
        if !self.is_shown(line) {
            return vec![];
        }

        let styled = self.styled_line(line, None);
        let len = styled
            .spans
            .iter()
            .skip(2) // the timestamp and the space after it
            .map(|span| span.content.chars().count())
            .sum();

        Self::wrap(len, self.content_width())
    }

    fn rows_in(&self, buffer: &Buffer, line: usize) -> usize {
        buffer
            .get_range(line, line + 1)
            .next()
            .map_or(0, |line| self.layout(line).len())
    }

    /// The viewport one row up, or `None` at the very top of the history.
    fn step_up(&self, buffer: &Buffer, (line, row): (usize, usize)) -> Option<(usize, usize)> {
        if row > 0 {
            return Some((line, row - 1));
        }

        (0..line)
            .rev()
            .find_map(|prev| match self.rows_in(buffer, prev) {
                0 => None,
                rows => Some((prev, rows - 1)),
            })
    }

    /// The viewport one row down, or `None` when no line follows.
    fn step_down(&self, buffer: &Buffer, (line, row): (usize, usize)) -> Option<(usize, usize)> {
        if row + 1 < self.rows_in(buffer, line) {
            return Some((line, row + 1));
        }

        (line + 1..buffer.len())
            .find_map(|next| (self.rows_in(buffer, next) > 0).then_some((next, 0)))
    }

    /// Where the viewport starts when it sits at the bottom of the history: the
    /// last row of the last line is the last row of the pane. This is the
    /// largest valid scroll position, in `(line, row)`.
    fn max_scroll(&self, buffer: &Buffer) -> (usize, usize) {
        let height = self.visible_height();
        let mut below = 0;

        for line in (0..buffer.len()).rev() {
            let rows = self.rows_in(buffer, line);
            if rows == 0 {
                continue;
            }
            if below + rows >= height {
                return (line, below + rows - height);
            }
            below += rows;
        }

        (0, 0)
    }

    fn top(&self) -> (usize, usize) {
        (self.position.line, self.row)
    }

    fn set_top(&mut self, (line, row): (usize, usize)) {
        self.position.line = line;
        self.position.column = 0;
        self.row = row;
    }

    /// Whether there is anything to scroll to: false while the history fits.
    pub fn can_scroll(&self, buffer: &Buffer) -> bool {
        self.max_scroll(buffer) != (0, 0)
    }

    /// Moves the viewport back inside the valid range (and onto a row its line
    /// actually has). Landing on the bottom turns auto-scroll back on.
    fn clamp_position(&mut self, buffer: &Buffer) {
        let max = self.max_scroll(buffer);

        if self.top() >= max {
            self.set_top(max);
        } else {
            let rows = self.rows_in(buffer, self.position.line);
            self.row = self.row.min(rows.saturating_sub(1));
        }

        if self.top() == max {
            self.auto_scroll = true;
        }
    }

    /// The buffer position under a screen cell: the wrapped row it falls on,
    /// mapped back to its line and to the column in that line's text. Clicking
    /// the timestamp lands on column 0, and a click past the end of a row that
    /// wraps lands on its last character, never on the next row's. Cells below
    /// the last line map to lines past the end of the buffer.
    fn locate(&self, buffer: &Buffer, point: &ScreenPosition) -> BufferPosition {
        let mut remaining = (point.y as usize).saturating_sub(Self::CONTENT_OFFSET_Y);
        let x = (point.x as usize).saturating_sub(Self::CONTENT_OFFSET_X);
        let mut skip = self.row;

        for line in buffer.get_range(self.position.line, buffer.len()) {
            let rows = self.layout(line);
            let shown = rows.len().saturating_sub(skip);

            if remaining < shown {
                let index = skip + remaining;
                let (start, end) = rows[index];
                let column = start + x;
                let is_last = index + 1 == rows.len();

                return BufferPosition {
                    line: line.line,
                    column: if is_last { column } else { column.min(end) },
                };
            }

            remaining -= shown;
            skip = 0;
        }

        BufferPosition {
            line: buffer.len() + remaining,
            column: x,
        }
    }

    pub fn selection(&self) -> Option<&Selection> {
        self.selection.as_ref()
    }

    pub fn change_mode_to_normal(&mut self, buffer: &Buffer) {
        self.mode = ScreenMode::Normal;
        self.clamp_position(buffer);
    }

    pub fn change_mode_to_search(
        &mut self,
        query: String,
        is_case_sensitive: bool,
        is_regex: bool,
    ) {
        self.mode = ScreenMode::Search {
            current: 0,
            entries: vec![],
            matcher: SearchMatcher::build(&query, is_case_sensitive, is_regex),
        };
    }

    /// True while a non-empty search query is active — see
    /// [`ScreenMode::is_searching`].
    pub fn is_searching(&self) -> bool {
        self.mode.is_searching()
    }

    pub fn search_indexes(&self) -> Option<(usize, usize)> {
        let ScreenMode::Search {
            entries, current, ..
        } = &self.mode
        else {
            return None;
        };

        Some((*current, entries.len()))
    }

    pub fn size(&self) -> Rect {
        self.size
    }

    pub fn set_size(&mut self, size: Rect, buffer: &Buffer) {
        self.size = size;
        /* A resize changes how many rows fit and how lines wrap, which moves the
         * bottom of the history. Re-clamp the viewport so it never sits past the
         * new range; otherwise a stale offset would desync selection mapping and
         * scroll inputs (and the render path / scrollbar, which derive from it)
         * until the next event happens to re-clamp it. clamp_position also
         * re-enables auto-scroll when the clamp lands on the bottom, matching the
         * rest of the scroll logic. A viewport that follows the bottom has to
         * follow it through the resize too: a narrower pane wraps the last lines
         * over more rows, which moves the bottom further down. */
        if self.auto_scroll {
            let max = self.max_scroll(buffer);
            self.set_top(max);
        } else {
            self.clamp_position(buffer);
        }
    }

    pub fn set_log_level(&mut self, level: LogLevel) {
        self.log_level = level;
    }

    pub fn set_selection(&mut self, buffer: &Buffer, start_point: ScreenPosition) {
        let start_point = self.locate(buffer, &start_point);

        self.selection = Some(Selection::new(start_point, start_point));
    }

    pub fn set_selection_end(&mut self, buffer: &Buffer, end_point: ScreenPosition) {
        let end_point = self.locate(buffer, &end_point);

        if let Some(selection) = &mut self.selection {
            selection.update(end_point);
        }
    }

    pub fn clear(&mut self) {
        self.rebase_on_rebuilt_buffer();
        self.bookmarks.clear();
        self.current_bookmark = None;
    }

    pub fn toggle_special_characters(&mut self) {
        self.special_characters_visible = !self.special_characters_visible;
    }

    pub fn special_characters_visible(&self) -> bool {
        self.special_characters_visible
    }

    /// Re-anchors the viewport after the displayed buffer was re-derived from
    /// the full history — what a filter change does. Every line index changes,
    /// so the scroll offset goes back to the bottom, the positional selection is
    /// dropped, and the eviction bookkeeping restarts alongside the buffer's
    /// own counter.
    ///
    /// Bookmarks are deliberately *not* dropped here, which is the difference
    /// from [`Screen::clear`]: they pin to the stable
    /// [`BufferLine::id`](crate::graphics::buffer::BufferLine), so re-indexing
    /// cannot invalidate them and a bookmark hidden by a filter has to come back
    /// with its line. Only `Ctrl+L` clears them, together with the history they
    /// point into.
    pub fn rebase_on_rebuilt_buffer(&mut self) {
        self.auto_scroll = true;
        self.position = Default::default();
        self.row = 0;
        self.selection = None;
        // The buffer is rebuilt or cleared together with the screen, resetting
        // its own counter, so the two stay in step.
        self.evicted_seen = 0;
    }

    pub fn disable_auto_scroll(&mut self) {
        self.auto_scroll = false;
    }

    /// Reconciles the viewport with the buffer after new lines have landed.
    ///
    /// With auto-scroll on the viewport simply follows the bottom. With it off —
    /// the user scrolled up to read — the viewport has to stay on the *lines* it
    /// is showing, not on their indices: once the buffer is at capacity every
    /// new line evicts the oldest one and re-indexes the rest, so a fixed offset
    /// would let the content slide upwards under a frozen viewport, which is
    /// issue #218 (and why it only showed up after the first `--capacity` lines).
    /// Sliding the offset by the number of evictions keeps the same lines on
    /// screen.
    ///
    /// Offset 0 is the floor: from there the lines being read are themselves the
    /// ones being dropped, and no offset can hold content the buffer no longer
    /// has. That is the limit `--capacity` buys.
    pub fn update_after_new_lines(&mut self, buffer: &Buffer) {
        let evicted = buffer.evicted();
        // Saturating, so a buffer cleared without the screen (which resets the
        // counter) re-syncs instead of underflowing.
        let dropped = evicted.saturating_sub(self.evicted_seen) as usize;
        self.evicted_seen = evicted;

        // A selection is positional too, so it follows the same slide whether or
        // not the viewport is frozen; one whose every line is gone is dropped.
        if dropped > 0
            && let Some(selection) = &mut self.selection
            && !selection.shift_up(dropped)
        {
            self.selection = None;
        }

        if self.auto_scroll {
            let max = self.max_scroll(buffer);
            self.set_top(max);
        } else if dropped > self.position.line {
            // The line the viewport starts on is one of the evicted: what is
            // left of it is gone, so start at the top of the oldest survivor.
            self.set_top((0, 0));
        } else {
            self.position.line -= dropped;
        }
    }

    /// Scrolls by `vertical` wrapped rows (negative is up), not by buffer lines:
    /// a line that wraps over several rows is crossed one row at a time, which is
    /// what keeps a line taller than the screen readable to its end.
    pub fn scroll_vertical(&mut self, vertical: isize, buffer: &Buffer) {
        let mut top = self.top();

        if vertical < 0 {
            for _ in 0..vertical.unsigned_abs() {
                match self.step_up(buffer, top) {
                    Some(up) => top = up,
                    None => break,
                }
            }
            self.set_top(top);
            if top < self.max_scroll(buffer) {
                self.auto_scroll = false;
            }
        } else {
            for _ in 0..vertical.unsigned_abs() {
                match self.step_down(buffer, top) {
                    Some(down) => top = down,
                    None => break,
                }
            }
            self.set_top(top);
            self.clamp_position(buffer);
        }
    }

    pub fn jump_to_start(&mut self) {
        self.set_top((0, 0));
    }

    pub fn jump_to_end(&mut self, buffer: &Buffer) {
        let max = self.max_scroll(buffer);
        self.set_top(max);
        self.auto_scroll = true;
    }

    fn border_color(&self, save_stats: &SaveStats) -> Color {
        if save_stats.is_recording() {
            theme().recording
        } else if save_stats.is_saving() {
            save_stats.save_color()
        } else {
            self.mode.color()
        }
    }

    fn build_block(&self, buffer: &Buffer, save_stats: &SaveStats) -> Block<'_> {
        let file_size = ByteFormat::from(save_stats.file_size());
        let record_indicator = if save_stats.is_recording() {
            format!(" {}", theme().icons.recording)
        } else {
            String::new()
        };

        let border_color = self.border_color(save_stats);
        let border_style = Style::default().fg(border_color);
        let border_type = if self.auto_scroll {
            BorderType::Thick
        } else {
            BorderType::Double
        };

        Block::default()
            .title(format!(
                "[{:03}][{}]{} {}",
                buffer.len(),
                self.decoder.name(),
                record_indicator,
                save_stats.filename()
            ))
            .title(Line::from(format!("[{}]", file_size.0)).right_aligned())
            .borders(Borders::ALL)
            .border_type(border_type)
            .border_style(border_style)
    }

    pub fn draw(&self, buffer: &Buffer, save_stats: &SaveStats, frame: &mut Frame) {
        let block = self.build_block(buffer, save_stats);

        /* The viewport is kept within the scroll range by scroll/new-line events
         * and re-clamped on resize in set_size, so it is always a valid top. */
        let visible_height = self.visible_height();
        let width = self.content_width();
        let mut rows = Vec::<Line>::new();
        let mut skip = self.row;

        for buffer_line in buffer.get_range(self.position.line, buffer.len()) {
            if rows.len() >= visible_height {
                break;
            }
            if !self.is_shown(buffer_line) {
                continue;
            }

            let mut spans = self.styled_line(buffer_line, self.selection.as_ref()).spans;
            let content = spans.split_off(2);
            let timestamp = spans;
            let len = content
                .iter()
                .map(|span| span.content.chars().count())
                .sum();

            for (index, (start, end)) in Self::wrap(len, width).into_iter().enumerate().skip(skip) {
                /* The timestamp stays on the first row of its line; the rows
                 * that continue it are indented under the text instead. */
                let mut row = if index == 0 {
                    timestamp.clone()
                } else {
                    vec![Span::raw(" ".repeat(Self::TIMESTAMP_WIDTH))]
                };
                row.extend(Self::slice_spans(&content, start, end));
                rows.push(Line::from(row));
            }
            skip = 0;
        }

        rows.truncate(visible_height);
        let paragraph = Paragraph::new(rows).block(block);
        frame.render_widget(paragraph, self.size);

        self.draw_scrollbar(buffer, save_stats, frame, visible_height);
    }

    /// The part of `spans` between the characters `start` and `end`, keeping
    /// each span's style.
    fn slice_spans(spans: &[Span<'static>], start: usize, end: usize) -> Vec<Span<'static>> {
        let mut result = vec![];
        let mut index = 0;

        for span in spans {
            let width = span.content.chars().count();
            let (span_start, span_end) = (index, index + width);
            index = span_end;

            if span_end <= start {
                continue;
            }
            if span_start >= end {
                break;
            }

            let from = start.saturating_sub(span_start);
            let to = (end - span_start).min(width);
            if from == 0 && to == width {
                result.push(span.clone());
            } else {
                let content = span
                    .content
                    .chars()
                    .skip(from)
                    .take(to - from)
                    .collect::<String>();
                result.push(Span::styled(content, span.style));
            }
        }

        result
    }

    /// Draws a vertical scrollbar over the right border, indicating the current
    /// scroll position within the buffer. It is only shown when the buffer has
    /// more lines than fit in the viewport.
    fn draw_scrollbar(
        &self,
        buffer: &Buffer,
        save_stats: &SaveStats,
        frame: &mut Frame,
        visible_height: usize,
    ) {
        /* The thumb moves by buffer line, which is what the scroll range is
         * counted in; scrolling inside one tall line does not move it. */
        let max_offset = self.max_scroll(buffer).0;
        if visible_height == 0 || max_offset == 0 {
            return;
        }
        let top = self.position.line;

        /* ScrollbarState's content_length is the number of distinct scroll
         * positions, not the line count: the thumb only reaches the bottom when
         * `position` equals `content_length - 1`. Our top line maxes out at
         * `total - visible_height` (the last full screen), so content_length must
         * be `max_offset + 1`. Passing `total` here would cap the thumb partway
         * down the track. viewport_content_length keeps the thumb sized to the
         * visible fraction. `top` is the clamped top line shared with the rendered
         * content, so the thumb stays consistent with what is on screen. */
        let mut state = ScrollbarState::new(max_offset + 1)
            .position(top)
            .viewport_content_length(visible_height);

        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some(theme().icons.scroll_up.as_str()))
            .end_symbol(Some(theme().icons.scroll_down.as_str()))
            .thumb_style(Style::default().fg(self.border_color(save_stats)))
            .track_style(Style::default().fg(theme().hint));

        /* inset vertically so the arrows fall inside the block's borders */
        let area = self.size.inner(Margin {
            vertical: 1,
            horizontal: 0,
        });

        frame.render_stateful_widget(scrollbar, area, &mut state);
    }

    pub fn mode_mut(&mut self) -> &mut ScreenMode {
        &mut self.mode
    }

    pub fn decoder(&self) -> ScreenDecoder {
        self.decoder
    }

    pub fn is_hex_display(&self) -> bool {
        self.decoder.is_hex()
    }

    pub fn toggle_display_mode(&mut self) {
        self.decoder.toggle_charset();
    }

    fn screen_center_y(&self) -> u16 {
        self.size.height.saturating_sub(2) / 2
    }

    /// Scrolls so the row holding `column` of `line` sits in the middle of the
    /// pane. Going by the row, not just the line, is what brings a hit on the
    /// far end of a long wrapped line into view.
    fn jump_to_centered_position(
        &mut self,
        buffer: &Buffer,
        BufferPosition { line, column }: BufferPosition,
    ) {
        let row = buffer
            .get_range(line, line + 1)
            .next()
            .and_then(|buffer_line| {
                self.layout(buffer_line)
                    .iter()
                    .rposition(|(start, _)| *start <= column)
            })
            .unwrap_or(0);

        let mut top = (line, row);
        for _ in 0..self.screen_center_y() {
            match self.step_up(buffer, top) {
                Some(up) => top = up,
                None => break,
            }
        }
        self.set_top(top);

        self.clamp_position(buffer);
    }

    pub fn jump_to_current_search(&mut self, buffer: &Buffer) {
        let ScreenMode::Search {
            entries, current, ..
        } = &self.mode
        else {
            return;
        };

        let Some(hit) = entries.get(*current) else {
            return;
        };

        let position = hit.position;
        self.jump_to_centered_position(buffer, position);
        self.auto_scroll = false;
    }

    pub fn jump_to_next_search(&mut self, buffer: &Buffer) {
        let pos = {
            let ScreenMode::Search {
                current, entries, ..
            } = &mut self.mode
            else {
                return;
            };

            if entries.len() <= 1 {
                return;
            }

            *current = (*current + 1) % entries.len();
            entries[*current].position
        };

        self.jump_to_centered_position(buffer, pos);
    }

    pub fn jump_to_previous_search(&mut self, buffer: &Buffer) {
        let pos = {
            let ScreenMode::Search {
                current, entries, ..
            } = &mut self.mode
            else {
                return;
            };

            if entries.len() <= 1 {
                return;
            }

            if *current == 0 {
                *current = entries.len() - 1;
            } else {
                *current -= 1;
            }

            entries[*current].position
        };

        self.jump_to_centered_position(buffer, pos);
    }

    /// Toggle the bookmark on the line under `point` (a right-click). A click on
    /// the borders or the empty area past the last line is a no-op. The bookmark
    /// pins to the line's stable id, so it stays on the same line even after the
    /// buffer rotates or the filter is changed.
    pub fn toggle_bookmark(&mut self, buffer: &Buffer, point: ScreenPosition) {
        // Content starts one row below the top border; clicks on it (or above)
        // do not map to a line.
        if (point.y as usize) < Self::CONTENT_OFFSET_Y {
            return;
        }

        let line = self.locate(buffer, &point).line;
        let Some(buffer_line) = buffer.get_range(line, line + 1).next() else {
            return;
        };
        let id = buffer_line.id;

        if self.bookmarks.remove(&id) {
            if self.current_bookmark == Some(id) {
                self.current_bookmark = None;
            }
        } else {
            self.bookmarks.insert(id);
        }
    }

    /// The bookmarked lines currently present in the displayed buffer, as
    /// `(line index, id)` pairs ordered top-to-bottom. Derived on demand: a
    /// bookmark whose line is filtered out or has scrolled off simply does not
    /// appear here, and comes back if the line does.
    fn bookmark_positions(&self, buffer: &Buffer) -> Vec<(usize, u64)> {
        buffer
            .iter()
            .filter(|line| self.bookmarks.contains(&line.id))
            .map(|line| (line.line, line.id))
            .collect()
    }

    pub fn jump_to_next_bookmark(&mut self, buffer: &Buffer) {
        let positions = self.bookmark_positions(buffer);
        let anchor = self.position.line + self.screen_center_y() as usize;
        let Some(index) =
            Self::next_bookmark_index(&positions, self.current_bookmark, anchor, true)
        else {
            return;
        };
        self.focus_bookmark(buffer, positions[index]);
    }

    pub fn jump_to_previous_bookmark(&mut self, buffer: &Buffer) {
        let positions = self.bookmark_positions(buffer);
        let anchor = self.position.line + self.screen_center_y() as usize;
        let Some(index) =
            Self::next_bookmark_index(&positions, self.current_bookmark, anchor, false)
        else {
            return;
        };
        self.focus_bookmark(buffer, positions[index]);
    }

    /// Which bookmark to jump to next. When `current` is still in view, step one
    /// entry from it (wrapping around the ends); otherwise start from where the
    /// user is looking — the first bookmark past the `anchor` line when going
    /// forward, the last before it when going backward — wrapping if there is
    /// none on that side. Returns `None` only when there are no bookmarks.
    fn next_bookmark_index(
        positions: &[(usize, u64)],
        current: Option<u64>,
        anchor: usize,
        forward: bool,
    ) -> Option<usize> {
        let len = positions.len();
        if len == 0 {
            return None;
        }

        if let Some(current) = current
            && let Some(i) = positions.iter().position(|(_, id)| *id == current)
        {
            return Some(if forward {
                (i + 1) % len
            } else {
                (i + len - 1) % len
            });
        }

        Some(if forward {
            positions
                .iter()
                .position(|(line, _)| *line > anchor)
                .unwrap_or(0)
        } else {
            positions
                .iter()
                .rposition(|(line, _)| *line < anchor)
                .unwrap_or(len - 1)
        })
    }

    fn focus_bookmark(&mut self, buffer: &Buffer, (line, id): (usize, u64)) {
        self.current_bookmark = Some(id);
        self.jump_to_centered_position(buffer, BufferPosition { line, column: 0 });
        // Parking on a bookmark should hold that view; keep new lines from
        // yanking it back to the bottom even when the bookmark is the last line.
        self.auto_scroll = false;
    }
}

/// Turns a search query into the positions it matches on a line. Built once
/// per search change (not per rendered line) so a regex compiles only once.
pub enum SearchMatcher {
    /// Empty query, or a regex that failed to compile: matches nothing.
    Empty,
    /// Literal substring search, with case folding when not case-sensitive.
    Plain {
        needle: String,
        is_case_sensitive: bool,
    },
    /// The query compiled as a regular expression (case folding is baked into
    /// the compiled regex).
    Regex(Regex),
}

impl SearchMatcher {
    fn build(query: &str, is_case_sensitive: bool, is_regex: bool) -> Self {
        if query.is_empty() {
            return Self::Empty;
        }

        if is_regex {
            match RegexBuilder::new(query)
                .case_insensitive(!is_case_sensitive)
                .build()
            {
                Ok(regex) => Self::Regex(regex),
                // An in-progress or otherwise invalid pattern matches nothing;
                // the search bar turning red (0 matches) signals it to the user.
                Err(_) => Self::Empty,
            }
        } else {
            Self::Plain {
                needle: query.to_string(),
                is_case_sensitive,
            }
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Non-overlapping matches within `line`, each as `(char_start, char_len)`.
    /// The offsets are in characters (not bytes) so they line up with the
    /// screen columns used for highlighting and navigation.
    fn matches(&self, line: &str) -> Vec<(usize, usize)> {
        match self {
            Self::Empty => vec![],
            Self::Plain {
                needle,
                is_case_sensitive,
            } => {
                let (haystack, needle) = if *is_case_sensitive {
                    (line.to_string(), needle.clone())
                } else {
                    (line.to_ascii_lowercase(), needle.to_ascii_lowercase())
                };
                let needle_chars = needle.chars().count();

                let mut result = vec![];
                let mut start_byte = 0;
                while let Some(rel_byte) = haystack[start_byte..].find(&needle) {
                    let abs_byte = start_byte + rel_byte;
                    let column = haystack[..abs_byte].chars().count();
                    result.push((column, needle_chars));
                    start_byte = abs_byte + needle.len();
                }
                result
            }
            Self::Regex(regex) => {
                let mut result = vec![];
                for m in regex.find_iter(line) {
                    // Skip zero-width matches (e.g. a trailing `.*` or `a*`):
                    // there is nothing to highlight and they only inflate the
                    // match count.
                    if m.start() == m.end() {
                        continue;
                    }
                    let column = line[..m.start()].chars().count();
                    let len = line[m.start()..m.end()].chars().count();
                    result.push((column, len));
                }
                result
            }
        }
    }

    fn matches_for_display(&self, line: &str, hex_display: bool) -> Vec<(usize, usize)> {
        if !hex_display || !matches!(self, Self::Plain { .. }) {
            return self.matches(line);
        }

        let Self::Plain {
            needle,
            is_case_sensitive,
        } = self
        else {
            unreachable!();
        };
        let compact = line
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect::<String>();
        let compact_needle = needle
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect::<String>();
        let compact_matches = Self::Plain {
            needle: compact_needle,
            is_case_sensitive: *is_case_sensitive,
        }
        .matches(&compact);
        let display_indices = line
            .char_indices()
            .filter(|(_, character)| !character.is_ascii_whitespace())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();

        compact_matches
            .into_iter()
            .filter_map(|(start, len)| {
                let display_start = *display_indices.get(start)?;
                let display_end = if len == 0 {
                    display_start
                } else {
                    let last = *display_indices.get(start + len - 1)?;
                    last + line[last..].chars().next()?.len_utf8()
                };
                Some((
                    line[..display_start].chars().count(),
                    line[display_start..display_end].chars().count(),
                ))
            })
            .collect()
    }
}

/// One hit of the active search: where it sits in the buffer right now
/// (`position`) and the stable id of the line it is on (`line_id`).
///
/// The hit list is re-scanned from the buffer whenever new lines land, and the
/// buffer re-indexes its lines as it rotates, so `position` alone cannot
/// identify the hit the user navigated to across a re-scan. The id can, because
/// it never changes for a given line (issue #218).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct SearchHit {
    pub position: BufferPosition,
    pub line_id: u64,
}

pub enum ScreenMode {
    Normal,
    Search {
        current: usize,
        entries: Vec<SearchHit>,
        matcher: SearchMatcher,
    },
}

impl ScreenMode {
    pub fn set_query(&mut self, query: String, is_case_sensitive: bool, is_regex: bool) {
        if let Self::Search {
            entries,
            matcher,
            current,
            ..
        } = self
        {
            *matcher = SearchMatcher::build(&query, is_case_sensitive, is_regex);
            *current = 0;
            entries.clear();
        }
    }

    pub fn add_entry(&mut self, entry: SearchHit) {
        if let Self::Search { entries, .. } = self {
            entries.push(entry);
        }
    }

    /// True while a non-empty query is active, i.e. the hit list means
    /// something and is worth re-scanning for.
    pub fn is_searching(&self) -> bool {
        matches!(self, Self::Search { matcher, .. } if !matcher.is_empty())
    }

    /// The hit the user is currently on.
    fn current_hit(&self) -> Option<SearchHit> {
        let Self::Search {
            entries, current, ..
        } = self
        else {
            return None;
        };

        entries.get(*current).copied()
    }

    /// Empties the hit list ahead of a re-scan, handing back the hit the user
    /// was on so [`ScreenMode::restore_current`] can find it again.
    pub fn take_hits_for_rescan(&mut self) -> Option<SearchHit> {
        let previous = self.current_hit();

        if let Self::Search { entries, .. } = self {
            entries.clear();
        }

        previous
    }

    /// Puts the navigation position back where the user left it after a
    /// re-scan: on the very same hit when it is still there, otherwise on the
    /// first hit at or after its line (ids grow monotonically, so that is the
    /// next hit in time), and on the first hit when neither applies.
    pub fn restore_current(&mut self, previous: Option<SearchHit>) {
        let Self::Search {
            entries, current, ..
        } = self
        else {
            return;
        };

        *current = previous
            .and_then(|prev| {
                entries
                    .iter()
                    .position(|hit| *hit == prev)
                    .or_else(|| entries.iter().position(|hit| hit.line_id >= prev.line_id))
            })
            .unwrap_or(0);
    }

    /// Match positions of the active search query within `line`, as
    /// `(char_start, char_len)`. Empty outside Search mode.
    pub fn search_matches(&self, line: &str, hex_display: bool) -> Vec<(usize, usize)> {
        match self {
            Self::Search { matcher, .. } => matcher.matches_for_display(line, hex_display),
            Self::Normal => vec![],
        }
    }

    fn color(&self) -> Color {
        match self {
            Self::Normal => theme().border,
            Self::Search { .. } => theme().search,
        }
    }

    fn to_lines(
        &self,
        cropped_lines: Vec<BufferLine<String>>,
        selection: Option<&Selection>,
        bookmarks: &BTreeSet<u64>,
        current_bookmark: Option<u64>,
        hex_format: HexFormat,
        hex_display: bool,
        special_characters_visible: bool,
    ) -> Vec<Line<'static>> {
        match self {
            Self::Normal => cropped_lines
                .into_iter()
                .map(|line| {
                    self.to_normal_line(
                        line,
                        selection,
                        bookmarks,
                        current_bookmark,
                        hex_format,
                        special_characters_visible,
                    )
                })
                .collect::<Vec<_>>(),
            Self::Search { .. } => cropped_lines
                .into_iter()
                .map(|line| {
                    self.to_search_line(
                        line,
                        selection,
                        bookmarks,
                        current_bookmark,
                        hex_format,
                        hex_display,
                        special_characters_visible,
                    )
                })
                .collect::<Vec<_>>(),
        }
    }

    fn reverse_forward_span(span: Span, span_column: usize, column_split: usize) -> Vec<Span> {
        let span_width = span.content.chars().count();

        if column_split <= span_column {
            vec![span.reversed()]
        } else if column_split >= span_column + span_width {
            vec![span]
        } else {
            let split_point = column_split.saturating_sub(span_column);

            let left_part = span.content.chars().take(split_point).collect::<String>();
            let left_part = Span::styled(left_part, span.style);

            let right_part = span.content.chars().skip(split_point).collect::<String>();
            let right_part = Span::styled(right_part, span.style.reversed());

            vec![left_part, right_part]
        }
    }

    fn reverse_backward_span(span: Span, span_column: usize, column_split: usize) -> Vec<Span> {
        let span_width = span.content.chars().count();

        if column_split <= span_column {
            vec![span]
        } else if column_split >= span_column + span_width {
            vec![span.reversed()]
        } else {
            let split_point = column_split.saturating_sub(span_column);

            let left_part = span.content.chars().take(split_point).collect::<String>();
            let left_part = Span::styled(left_part, span.style.reversed());

            let right_part = span.content.chars().skip(split_point).collect::<String>();
            let right_part = Span::styled(right_part, span.style);

            vec![left_part, right_part]
        }
    }

    fn reversed_middle_span(
        span: Span,
        span_column: usize,
        start_column: usize,
        end_column: usize,
    ) -> Vec<Span> {
        let span_width = span.content.chars().count();

        if end_column <= span_column || start_column >= span_column + span_width {
            vec![span]
        } else {
            let split_start = start_column.saturating_sub(span_column);
            let split_end = end_column.saturating_sub(span_column);

            let left_part = span.content.chars().take(split_start).collect::<String>();
            let left_part = Span::styled(left_part, span.style);

            let middle_part = span
                .content
                .chars()
                .skip(split_start)
                .take(split_end.saturating_sub(split_start))
                .collect::<String>();
            let middle_part = Span::styled(middle_part, span.style.reversed());

            let right_part = span.content.chars().skip(split_end).collect::<String>();
            let right_part = Span::styled(right_part, span.style);

            vec![left_part, middle_part, right_part]
        }
    }

    fn reverse_content<'a>(
        content: Vec<Span<'a>>,
        selection: Option<&Selection>,
        line_number: usize,
    ) -> Vec<Span<'a>> {
        if let Some(selection) = selection {
            let selection = selection.selection_position(line_number);

            match selection {
                super::selection::SelectionPosition::OneLine {
                    start_column,
                    end_column,
                } => {
                    let mut span_column = 0;
                    let mut result = vec![];

                    for span in content {
                        let span_width = span.content.chars().count();

                        let reversed_spans =
                            Self::reversed_middle_span(span, span_column, start_column, end_column);
                        result.extend(reversed_spans);

                        span_column += span_width;
                    }

                    result
                }
                SelectionPosition::Top { column } => {
                    let mut span_column = 0;
                    let mut result = vec![];

                    for span in content {
                        let span_width = span.content.chars().count();

                        let reversed_spans = Self::reverse_forward_span(span, span_column, column);
                        result.extend(reversed_spans);

                        span_column += span_width;
                    }

                    result
                }
                SelectionPosition::Middle => content
                    .into_iter()
                    .map(|span| Span::styled(span.content, span.style.reversed()))
                    .collect::<Vec<_>>(),
                SelectionPosition::Bottom { column } => {
                    let mut span_column = 0;
                    let mut result = vec![];

                    for span in content {
                        let span_width = span.content.chars().count();

                        let reversed_spans = Self::reverse_backward_span(span, span_column, column);
                        result.extend(reversed_spans);

                        span_column += span_width;
                    }

                    result
                }
                SelectionPosition::Outside => content,
            }
        } else {
            content
        }
    }

    fn to_normal_line(
        &self,
        line: BufferLine<String>,
        selection: Option<&Selection>,
        bookmarks: &BTreeSet<u64>,
        current_bookmark: Option<u64>,
        hex_format: HexFormat,
        special_characters_visible: bool,
    ) -> Line<'static> {
        let is_reversed = selection.is_some_and(|sel| sel.is_inside(line.line));
        let is_bookmarked = bookmarks.contains(&line.id);
        let is_current_bookmark = current_bookmark == Some(line.id);
        let timestamp = Self::timestamp_line(
            line.timestamp,
            is_reversed,
            is_bookmarked,
            is_current_bookmark,
        );

        let line_number = line.line;
        let content = if line.level.is_some() {
            self.log_line(line)
        } else if line.is_tx {
            self.tx_line(line)
        } else {
            self.rx_line(line)
        };

        let content = ANSI::decode(content)
            .into_iter()
            .flat_map(|span| {
                Self::highlight_special_characters(span, hex_format, special_characters_visible)
            })
            .collect::<Vec<_>>();
        let content = Self::reverse_content(content, selection, line_number);

        Line::from(timestamp.into_iter().chain(content).collect::<Vec<_>>())
    }

    fn to_search_line(
        &self,
        line: BufferLine<String>,
        selection: Option<&Selection>,
        bookmarks: &BTreeSet<u64>,
        current_bookmark: Option<u64>,
        hex_format: HexFormat,
        hex_display: bool,
        special_characters_visible: bool,
    ) -> Line<'static> {
        let is_reversed = selection.is_some_and(|sel| sel.is_inside(line.line));
        let is_bookmarked = bookmarks.contains(&line.id);
        let is_current_bookmark = current_bookmark == Some(line.id);
        let timestamp = Self::timestamp_line(
            line.timestamp,
            is_reversed,
            is_bookmarked,
            is_current_bookmark,
        );
        let line_number = line.line;
        let content = self.search_line(line, hex_format, hex_display, special_characters_visible);
        let content = Self::reverse_content(content, selection, line_number);

        Line::from(timestamp.into_iter().chain(content).collect::<Vec<_>>())
    }

    fn search_line(
        &self,
        line: BufferLine<String>,
        hex_format: HexFormat,
        hex_display: bool,
        special_characters_visible: bool,
    ) -> Vec<Span<'static>> {
        let Self::Search {
            current,
            entries,
            matcher,
            ..
        } = self
        else {
            unreachable!(
                "search_line should only be called in Search mode. This is a bug. Please, report it."
            );
        };

        let disable_style = Style::default().bg(Color::Reset).fg(theme().hint);
        // `ScreenDecoder::plain_text` of the line, from its already-decoded
        // message.
        let is_log = line.level.is_some();
        let message = hex_format.apply(&ANSI::remove_encoding(line.message));
        let message = if is_log {
            trim_log_break(&message).to_string()
        } else {
            message
        };

        if matcher.is_empty() {
            return Self::highlight_special_characters(
                Span::styled(message, disable_style),
                hex_format,
                special_characters_visible,
            );
        }

        // Match on the whole (decoded, ANSI-stripped) line so regex anchors like
        // `^`, `$` and `\b` behave against the real line boundaries. The same
        // `message` and matcher feed `update_search_state`, so the char columns
        // computed here line up with the navigation entries below.
        let matches = matcher.matches_for_display(&message, hex_display);
        if matches.is_empty() {
            return Self::highlight_special_characters(
                Span::styled(message, disable_style),
                hex_format,
                special_characters_visible,
            );
        }

        let highlighted_style = Style::default().bg(Color::Reset).fg(theme().search);
        let chosen_style = Style::default()
            .bg(theme().search)
            .fg(Palette::fg(theme().search));

        let chars = message.chars().collect::<Vec<_>>();
        let mut output = vec![];
        let mut cursor = 0;

        for (start, len) in matches {
            if start > cursor {
                let plain = chars[cursor..start].iter().collect::<String>();
                let plain = Span::styled(plain, disable_style);
                if special_characters_visible {
                    output.push(plain);
                } else {
                    output.extend(Self::highlight_special_characters(plain, hex_format, false));
                }
            }

            let matched = chars[start..start + len].iter().collect::<String>();
            // By line id, not index: the hit list is re-scanned as lines land
            // and the buffer re-indexes as it rotates.
            let is_chosen = entries
                .get(*current)
                .is_some_and(|hit| hit.line_id == line.id && hit.position.column == start);

            if is_chosen {
                let chosen = Span::styled(matched, chosen_style);
                output.extend(Self::highlight_special_characters(
                    chosen,
                    hex_format,
                    special_characters_visible,
                ));
            } else {
                let matched = Span::styled(matched, highlighted_style);
                if special_characters_visible {
                    output.push(matched);
                } else {
                    output.extend(Self::highlight_special_characters(
                        matched, hex_format, false,
                    ));
                }
            }

            cursor = start + len;
        }

        if cursor < chars.len() {
            let plain = chars[cursor..].iter().collect::<String>();
            let plain = Span::styled(plain, disable_style);
            if special_characters_visible {
                output.push(plain);
            } else {
                output.extend(Self::highlight_special_characters(plain, hex_format, false));
            }
        }

        output
    }

    fn rx_line(&self, line: BufferLine<String>) -> Span<'static> {
        let style = Style::default().bg(Color::Reset).fg(theme().text);
        Span::styled(line.message, style)
    }

    fn tx_line(&self, line: BufferLine<String>) -> Span<'static> {
        let style = Style::default()
            .bg(theme().tx_background)
            .fg(theme().tx_text);
        Span::styled(line.message, style)
    }

    fn log_line(&self, line: BufferLine<String>) -> Span<'static> {
        let level = line.level.unwrap();
        let bg = match level {
            LogLevel::Error => theme().log_error,
            LogLevel::Warning => theme().log_warning,
            LogLevel::Success => theme().log_success,
            LogLevel::Info => theme().log_info,
            LogLevel::Debug => theme().log_debug,
        };
        let fg = Palette::fg(bg);
        let style = Style::default().bg(bg).fg(fg);

        Span::styled(trim_log_break(&line.message).to_string(), style)
    }

    fn timestamp_line(
        timestamp: DateTime<Local>,
        is_reversed: bool,
        is_bookmarked: bool,
        is_current_bookmark: bool,
    ) -> Vec<Span<'static>> {
        let timestamp = timestamp_fmt(timestamp);
        // Two-tier bookmark styling so `Tab` navigation is legible: the bookmark
        // the cursor is parked on gets the full yellow-background highlight,
        // while every other bookmark keeps a subtler yellow foreground on the
        // normal background. Both win over the transient selection highlight, so
        // a bookmark stays marked even while a selection is dragged across it.
        let style = if is_current_bookmark {
            Style::default()
                .bg(theme().bookmark)
                .fg(Palette::fg(theme().bookmark))
        } else if is_bookmarked {
            Style::default().fg(theme().bookmark)
        } else if is_reversed {
            Style::default().bg(theme().selection).fg(theme().hint)
        } else {
            Style::default().fg(theme().hint)
        };

        vec![Span::styled(timestamp, style), Span::raw(" ")]
    }

    fn highlight_special_characters(
        span: Span,
        hex_format: HexFormat,
        special_characters_visible: bool,
    ) -> Vec<Span> {
        let mut result = vec![];

        let iter = span.content.to_special_char(|string| {
            let mut least_pos = usize::MAX;
            let mut found_pattern = None;

            if let Some((pos, _)) = find_escape(string) {
                least_pos = pos;
                let pos = string[..pos].chars().count();
                found_pattern = Some((pos, RAW_ESCAPE_LEN).into());
            }

            if let Some(start) = string.find("\\n")
                && start < least_pos
            {
                least_pos = start;
                let start = string[..start].chars().count();
                found_pattern = Some((start, "\\n".chars().count()).into());
            }

            if let Some(start) = string.find("\\r")
                && start < least_pos
            {
                let start = string[..start].chars().count();
                found_pattern = Some((start, "\\r".chars().count()).into());
            }

            found_pattern
        });

        for item in iter {
            match item {
                SpecialCharItem::Plain(plain) => {
                    result.push(Span::styled(plain, span.style));
                }
                SpecialCharItem::Special(special, _) if special_characters_visible => {
                    result.push(Span::styled(
                        hex_format.apply(&special),
                        span.style.fg(Palette::ascent_fg(
                            span.style.bg.unwrap_or(Color::Reset),
                            span.style.fg.unwrap_or(Color::Reset),
                        )),
                    ));
                }
                SpecialCharItem::Special(_, _) => {}
            }
        }

        result
    }
}

/// A log message with a line break in it reaches the buffer as one line per
/// piece, each but the last ending in `\r\n` (see `GraphicsTask`). The pieces
/// already sit on rows of their own, so that ending is hidden when drawing
/// instead of showing up as a literal `\r\n` at the end of the row. It is still
/// in the line, so saving and copying keep the break.
pub fn trim_log_break(message: &str) -> &str {
    message.strip_suffix("\\r\\n").unwrap_or(message)
}

#[derive(Clone, Copy, Default)]
enum Charset {
    Ascii,
    #[default]
    Utf8,
    Hex,
}

/// Turns a line's bytes into text. A byte with no text form is escaped as
/// `\xNN` by [`Self::decode`] — the form [`ANSI`] finds `\x1b[` sequences in —
/// and only rendered in the user's [`HexFormat`] once the ANSI codes are gone,
/// by [`Self::plain_text`].
#[derive(Clone, Copy, Default)]
pub struct ScreenDecoder {
    charset: Charset,
    hex_format: HexFormat,
}

impl ScreenDecoder {
    pub fn new(hex_format: HexFormat) -> Self {
        Self {
            charset: Charset::default(),
            hex_format,
        }
    }

    pub fn utf8(hex_format: HexFormat) -> Self {
        Self {
            charset: Charset::Utf8,
            hex_format,
        }
    }

    #[cfg(test)]
    fn ascii(hex_format: HexFormat) -> Self {
        Self {
            charset: Charset::Ascii,
            hex_format,
        }
    }

    fn name(&self) -> &str {
        match self.charset {
            Charset::Ascii => "ASCII",
            Charset::Utf8 => "UTF-8",
            Charset::Hex => "HEX",
        }
    }

    pub fn hex_format(&self) -> HexFormat {
        self.hex_format
    }

    fn is_hex(&self) -> bool {
        matches!(self.charset, Charset::Hex)
    }

    /// The line as the screen shows it: decoded, ANSI codes stripped and the
    /// escaped bytes in the configured [`HexFormat`]. Search, the filter and
    /// the clipboard all work on this, so their columns match what is drawn.
    pub fn plain_text(&self, data: &[u8]) -> String {
        self.hex_format
            .apply(&ANSI::remove_encoding(self.decode(data)))
    }

    pub fn decode(&self, data: &[u8]) -> String {
        match self.charset {
            Charset::Ascii => data
                .iter()
                .map(|&b| match b {
                    b'\n' => "\\n".to_string(),
                    b'\r' => "\\r".to_string(),
                    b'\x09' => "    ".to_string(),
                    b if (0x20..=0x7e).contains(&b) => (b as char).to_string(),
                    _ => format!("\\x{:02x}", b),
                })
                .collect::<Vec<_>>()
                .join(""),
            Charset::Utf8 => {
                let mut result = String::new();
                let mut i = 0;

                while i < data.len() {
                    match str::from_utf8(&data[i..]) {
                        Ok(valid_string) => {
                            result.push_str(valid_string);
                            break;
                        }
                        Err(e) => {
                            let valid_up_to = e.valid_up_to();

                            if valid_up_to > 0 {
                                let valid = str::from_utf8(&data[i..i + valid_up_to]).unwrap();
                                result.push_str(valid);
                                i += valid_up_to;
                            }

                            match e.error_len() {
                                Some(len) => {
                                    let end = (i + len).min(data.len());
                                    for b in &data[i..end] {
                                        result.push_str(&format!("\\x{:02x}", b))
                                    }
                                    i = end;
                                }
                                None => {
                                    for b in &data[i..] {
                                        result.push_str(&format!("\\x{:02x}", b))
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }

                result
                    .replace('\u{1b}', "\\x1b")
                    .replace("\n", "\\n")
                    .replace("\r", "\\r")
                    .replace("\t", "    ")
            }
            Charset::Hex => strip_ansi(data)
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }

    fn toggle_charset(&mut self) {
        self.charset = match self.charset {
            Charset::Ascii => Charset::Utf8,
            Charset::Utf8 => Charset::Hex,
            Charset::Hex => Charset::Ascii,
        };
    }
}

fn strip_ansi(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len());
    let mut index = 0;

    while index < data.len() {
        if data[index] == 0x1b && data.get(index + 1) == Some(&b'[') {
            index += 2;
            while index < data.len() {
                let byte = data[index];
                index += 1;
                if (0x40..=0x7e).contains(&byte) {
                    break;
                }
            }
        } else {
            result.push(data[index]);
            index += 1;
        }
    }

    result
}

/// How a byte with no text form is displayed (issue #239), chosen by
/// `hex_format` in config.toml by its snake_case name (`escaped`,
/// `prefixed_upper`, `prefixed_lower`, `bare`). Every format but the default
/// changes only the look of the escape, never what it stands for.
///
/// Deserialized straight from the config, so an unknown name is reported by
/// the TOML parser like any other typo: with the file, line and column, and
/// the list of valid names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HexFormat {
    /// `\xaa`, the form the decoder produces.
    #[default]
    Escaped,
    /// `0xAA`
    PrefixedUpper,
    /// `0xaa`
    PrefixedLower,
    /// `AA`
    Bare,
}

impl HexFormat {
    fn format(&self, byte: u8) -> String {
        match self {
            Self::Escaped => format!("\\x{byte:02x}"),
            Self::PrefixedUpper => format!("0x{byte:02X}"),
            Self::PrefixedLower => format!("0x{byte:02x}"),
            Self::Bare => format!("{byte:02X}"),
        }
    }

    /// Rewrite every `\xNN` escape in `text` in this format.
    pub fn apply(&self, text: &str) -> String {
        if *self == Self::Escaped {
            return text.to_string();
        }

        let mut result = String::with_capacity(text.len());
        let mut rest = text;
        while let Some((pos, byte)) = find_escape(rest) {
            result.push_str(&rest[..pos]);
            result.push_str(&self.format(byte));
            rest = &rest[pos + RAW_ESCAPE_LEN..];
        }
        result.push_str(rest);

        result
    }
}

/// Length of a `\xNN` escape as [`ScreenDecoder::decode`] emits it, in bytes
/// and in chars (it is all ASCII). This is the *input* side of every
/// [`HexFormat`]: the escape is always found in this form and only then
/// rewritten, so the formatted length (2 for `bare`, 4 for the others) never
/// enters the search — the rewritten text is measured afresh wherever it is
/// used.
const RAW_ESCAPE_LEN: usize = 4;

/// Byte offset and value of the first `\xNN` escape in `text`. Shared by the
/// highlighting and [`HexFormat::apply`], so the spans drawn and the text that
/// search and copy see agree on every escape.
fn find_escape(text: &str) -> Option<(usize, u8)> {
    let mut search_from = 0;

    while let Some(rel) = text[search_from..].find("\\x") {
        let pos = search_from + rel;
        if let Some(hex) = text.get(pos + 2..pos + RAW_ESCAPE_LEN)
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return u8::from_str_radix(hex, 16).ok().map(|byte| (pos, byte));
        }
        search_from = pos + 2;
    }

    None
}

#[cfg(test)]
mod tests;
