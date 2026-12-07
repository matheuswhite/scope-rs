//! Unit tests for [`super::Screen`] and its helpers.
//!
//! They live in their own file rather than at the bottom of `screen.rs` so the
//! source file holds only the screen itself. Being a child module of `screen`,
//! this still reaches its private fields and associated functions, which is
//! what most of these tests assert on.

use super::{
    HexFormat, Screen, ScreenDecoder, ScreenMode, ScreenPosition, SearchHit, SearchMatcher,
};
use crate::graphics::buffer::{Buffer, BufferLine, BufferPosition};
use crate::graphics::selection::Selection;
use chrono::Local;
use ratatui::layout::Rect;
use ratatui::style::Color;
use std::collections::BTreeSet;

/// A buffer holding `n` lines at a capacity of `n` — so it is full, and the
/// next line evicts the oldest. Each line is labelled with its ordinal
/// (`L000`, `L001`, …) so a test can tell which lines it is looking at.
fn full_buffer(n: usize) -> Buffer {
    let mut buffer = Buffer::new(n.max(1));
    for i in 0..n {
        buffer += BufferLine::new_rx(Local::now(), format!("L{i:03}").into_bytes());
    }
    buffer
}

fn push(buffer: &mut Buffer, text: &str) {
    *buffer += BufferLine::new_rx(Local::now(), text.as_bytes().to_vec());
}

fn ids(buffer: &Buffer) -> Vec<u64> {
    buffer.iter().map(|line| line.id).collect()
}

/// A screen `height` rows tall (so `height - 2` content rows) sized for
/// `buffer`, with the viewport still at the top of the history — the state
/// right after a resize, before any line has landed.
fn sized_screen(buffer: &Buffer, height: u16) -> Screen {
    let mut screen = Screen::default();
    // A screen that follows the bottom would jump there on the resize; this one
    // is meant to still be at the top, as if the lines landed after it.
    screen.auto_scroll = false;
    screen.set_size(
        Rect {
            x: 0,
            y: 0,
            width: 80,
            height,
        },
        buffer,
    );
    screen.auto_scroll = true;
    screen
}

/// Like [`sized_screen`], but already reconciled with `buffer` and therefore
/// sitting at the bottom, following the newest line.
fn screen_on(buffer: &Buffer, height: u16) -> Screen {
    let mut screen = sized_screen(buffer, height);
    screen.update_after_new_lines(buffer);
    screen
}

/// The messages the viewport currently shows, top to bottom.
fn visible(screen: &Screen, buffer: &Buffer) -> Vec<String> {
    let start = screen.position.line;
    let rows = screen.size.height.saturating_sub(2) as usize;

    buffer
        .get_range(start, start + rows)
        .map(|line| String::from_utf8_lossy(&line.message).to_string())
        .collect()
}

fn hit(line: usize, line_id: u64) -> SearchHit {
    SearchHit {
        position: BufferPosition { line, column: 0 },
        line_id,
    }
}

/// A search over `hits`, sitting on the one given by `current`.
fn searching_on(current: usize, hits: &[SearchHit]) -> Screen {
    let mut screen = Screen::default();
    screen.change_mode_to_search("x".to_string(), true, false);
    for hit in hits {
        screen.mode_mut().add_entry(*hit);
    }
    if let ScreenMode::Search { current: c, .. } = screen.mode_mut() {
        *c = current;
    }
    screen
}

// ---------------------------------------------------------------------------
// Regex search on each line (issue #209).
// ---------------------------------------------------------------------------

#[test]
fn plain_case_sensitive_finds_all_occurrences() {
    let matcher = SearchMatcher::build("ab", true, false);
    assert_eq!(matcher.matches("ab_ab_AB"), vec![(0, 2), (3, 2)]);
}

#[test]
fn plain_case_insensitive_matches_regardless_of_case() {
    let matcher = SearchMatcher::build("ab", false, false);
    assert_eq!(matcher.matches("ab_ab_AB"), vec![(0, 2), (3, 2), (6, 2)]);
}

#[test]
fn hex_search_accepts_queries_with_or_without_spaces() {
    let spaced = SearchMatcher::build("68 65", true, false);
    let compact = SearchMatcher::build("6865", true, false);

    assert_eq!(spaced.matches_for_display("68 65 6C", true), [(0, 5)]);
    assert_eq!(compact.matches_for_display("68 65 6C", true), [(0, 5)]);
}

#[test]
fn columns_are_character_offsets_not_bytes() {
    // "á" is two bytes but one column; the two "X" matches must land on
    // char columns 1 and 3, not byte offsets 2 and 5.
    let matcher = SearchMatcher::build("X", true, false);
    assert_eq!(matcher.matches("áXbX"), vec![(1, 1), (3, 1)]);
}

#[test]
fn regex_matches_pattern_with_char_columns_and_lengths() {
    let matcher = SearchMatcher::build(r"\d+", true, true);
    assert_eq!(matcher.matches("ab12cde345"), vec![(2, 2), (7, 3)]);
}

#[test]
fn regex_case_insensitive_flag_is_honored() {
    let sensitive = SearchMatcher::build("ERR", true, true);
    assert!(sensitive.matches("an err happened").is_empty());

    let insensitive = SearchMatcher::build("ERR", false, true);
    assert_eq!(insensitive.matches("an err happened"), vec![(3, 3)]);
}

#[test]
fn regex_anchor_matches_only_at_line_start() {
    let matcher = SearchMatcher::build("^ab", true, true);
    assert_eq!(matcher.matches("abcab"), vec![(0, 2)]);
    assert!(matcher.matches("xabcab").is_empty());
}

#[test]
fn regex_zero_width_matches_are_skipped() {
    // A trailing `.*` and empty `a*` runs would otherwise inflate the match
    // count with nothing to highlight.
    let matcher = SearchMatcher::build("a*", true, true);
    assert_eq!(matcher.matches("baa"), vec![(1, 2)]);
}

#[test]
fn invalid_regex_matches_nothing() {
    let matcher = SearchMatcher::build("(unclosed", true, true);
    assert!(matcher.is_empty());
    assert!(matcher.matches("(unclosed group here").is_empty());
}

#[test]
fn empty_query_matches_nothing() {
    assert!(SearchMatcher::build("", false, false).is_empty());
    assert!(SearchMatcher::build("", false, true).is_empty());
}

// ---------------------------------------------------------------------------
// A viewport frozen by scrolling up must stay on its lines while the buffer
// rotates underneath it (issue #218).
// ---------------------------------------------------------------------------

#[test]
fn a_frozen_viewport_keeps_showing_the_same_lines() {
    // 20 lines over 7 content rows: the bottom offset is 13.
    let mut buffer = full_buffer(20);
    let mut screen = screen_on(&buffer, 9);
    assert!(screen.auto_scroll);

    // Scroll up into the middle of the history.
    screen.scroll_vertical(-8, &buffer);
    assert!(!screen.auto_scroll);
    let frozen = visible(&screen, &buffer);
    assert_eq!(frozen.first().unwrap(), "L005");

    // Three new lines evict L000..L002 and re-index the rest, so the
    // offset has to come down by three to stay on the same content.
    for text in ["N1", "N2", "N3"] {
        push(&mut buffer, text);
    }
    screen.update_after_new_lines(&buffer);

    assert_eq!(visible(&screen, &buffer), frozen);
    assert_eq!(screen.position.line, 2);
}

#[test]
fn auto_scroll_still_follows_the_bottom_through_evictions() {
    let mut buffer = full_buffer(20);
    let mut screen = screen_on(&buffer, 9);

    push(&mut buffer, "N1");
    screen.update_after_new_lines(&buffer);

    assert!(screen.auto_scroll);
    assert_eq!(visible(&screen, &buffer).last().unwrap(), "N1");
}

#[test]
fn the_top_of_the_history_is_the_floor() {
    // At offset 0 the lines on screen are the ones being evicted: there
    // is nothing above to slide to, so here the content does move.
    let mut buffer = full_buffer(20);
    let mut screen = screen_on(&buffer, 9);
    screen.disable_auto_scroll();
    screen.jump_to_start();

    push(&mut buffer, "N1");
    screen.update_after_new_lines(&buffer);

    assert_eq!(screen.position.line, 0);
    assert_eq!(visible(&screen, &buffer).first().unwrap(), "L001");
}

#[test]
fn a_selection_slides_with_the_content() {
    let mut buffer = full_buffer(20);
    let mut screen = screen_on(&buffer, 9);
    screen.selection = Some(Selection::new(
        BufferPosition {
            line: 10,
            column: 1,
        },
        BufferPosition {
            line: 12,
            column: 4,
        },
    ));

    push(&mut buffer, "N1");
    screen.update_after_new_lines(&buffer);

    let selection = screen.selection.expect("the selection is still valid");
    assert_eq!(selection.start, BufferPosition { line: 9, column: 1 });
    assert_eq!(
        selection.end,
        BufferPosition {
            line: 11,
            column: 4
        }
    );
}

#[test]
fn a_selection_whose_lines_are_all_evicted_is_dropped() {
    let mut buffer = full_buffer(20);
    let mut screen = screen_on(&buffer, 9);
    screen.selection = Some(Selection::new(
        BufferPosition { line: 0, column: 0 },
        BufferPosition { line: 1, column: 2 },
    ));

    for text in ["N1", "N2", "N3"] {
        push(&mut buffer, text);
    }
    screen.update_after_new_lines(&buffer);

    assert!(screen.selection.is_none());
}

#[test]
fn clearing_resets_the_eviction_bookkeeping() {
    let mut buffer = full_buffer(20);
    let mut screen = screen_on(&buffer, 9);
    push(&mut buffer, "N1");
    screen.update_after_new_lines(&buffer);
    assert_eq!(screen.evicted_seen, 1);

    buffer.clear();
    screen.clear();

    assert_eq!(screen.evicted_seen, 0);
    assert_eq!(buffer.evicted(), 0);
}

// ---------------------------------------------------------------------------
// The hit list is re-scanned whenever new lines land, and must come back
// pointing at the hit the user navigated to even though the buffer re-indexed
// its lines underneath it (issue #218).
// ---------------------------------------------------------------------------

#[test]
fn a_rescan_stays_on_the_same_hit_after_the_lines_slid_up() {
    let mut screen = searching_on(1, &[hit(4, 104), hit(9, 109), hit(15, 115)]);

    let previous = screen.mode_mut().take_hits_for_rescan();
    assert_eq!(screen.search_indexes(), Some((1, 0)));

    // Three lines were evicted, so every hit is three indices lower.
    for h in [hit(1, 104), hit(6, 109), hit(12, 115)] {
        screen.mode_mut().add_entry(h);
    }
    screen.mode_mut().restore_current(previous);

    assert_eq!(screen.search_indexes(), Some((1, 3)));
}

#[test]
fn new_hits_appended_below_do_not_move_the_position() {
    let mut screen = searching_on(1, &[hit(4, 104), hit(9, 109)]);

    let previous = screen.mode_mut().take_hits_for_rescan();
    for h in [hit(4, 104), hit(9, 109), hit(20, 130)] {
        screen.mode_mut().add_entry(h);
    }
    screen.mode_mut().restore_current(previous);

    assert_eq!(screen.search_indexes(), Some((1, 3)));
}

#[test]
fn a_hit_scrolled_out_of_the_history_falls_to_the_next_one_in_time() {
    let mut screen = searching_on(0, &[hit(0, 104), hit(5, 109)]);

    let previous = screen.mode_mut().take_hits_for_rescan();
    // L104 is gone; ids grow monotonically, so 109 is the next hit in
    // time and the closest thing to where the user was.
    for h in [hit(2, 109), hit(8, 115)] {
        screen.mode_mut().add_entry(h);
    }
    screen.mode_mut().restore_current(previous);

    assert_eq!(screen.search_indexes(), Some((0, 2)));
}

#[test]
fn a_hit_past_the_end_of_the_new_list_falls_back_to_the_first() {
    let mut screen = searching_on(1, &[hit(0, 104), hit(5, 109)]);

    let previous = screen.mode_mut().take_hits_for_rescan();
    // The filter changed and only an older line still matches.
    screen.mode_mut().add_entry(hit(0, 100));
    screen.mode_mut().restore_current(previous);

    assert_eq!(screen.search_indexes(), Some((0, 1)));
}

#[test]
fn a_rescan_that_finds_nothing_leaves_a_valid_position() {
    let mut screen = searching_on(1, &[hit(0, 104), hit(5, 109)]);

    let previous = screen.mode_mut().take_hits_for_rescan();
    screen.mode_mut().restore_current(previous);

    assert_eq!(screen.search_indexes(), Some((0, 0)));
}

#[test]
fn an_empty_query_is_not_worth_rescanning() {
    let mut screen = Screen::default();
    assert!(!screen.is_searching());

    screen.change_mode_to_search(String::new(), true, false);
    assert!(!screen.is_searching());

    screen.change_mode_to_search("x".to_string(), true, false);
    assert!(screen.is_searching());
}

// ---------------------------------------------------------------------------
// Bookmarks (issue #208).
// ---------------------------------------------------------------------------

#[test]
fn right_click_toggles_the_line_under_the_cursor() {
    let buffer = full_buffer(5);
    let ids = ids(&buffer);
    let mut screen = sized_screen(&buffer, 10);

    // Content starts one row below the top border, so line 2 is at y=3.
    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 3 });
    assert!(screen.bookmarks.contains(&ids[2]));

    // A second right-click on the same line removes it.
    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 3 });
    assert!(!screen.bookmarks.contains(&ids[2]));
}

#[test]
fn clicks_off_the_content_are_ignored() {
    let buffer = full_buffer(5);
    let mut screen = sized_screen(&buffer, 10);

    // Top border row.
    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 0 });
    // Well past the last line.
    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 50 });

    assert!(screen.bookmarks.is_empty());
}

#[test]
fn removing_the_current_bookmark_forgets_it() {
    let buffer = full_buffer(5);
    let ids = ids(&buffer);
    let mut screen = sized_screen(&buffer, 10);

    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 3 });
    screen.current_bookmark = Some(ids[2]);

    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 3 });
    assert_eq!(screen.current_bookmark, None);
}

#[test]
fn clear_drops_all_bookmarks() {
    let buffer = full_buffer(5);
    let mut screen = sized_screen(&buffer, 10);
    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 3 });
    screen.current_bookmark = Some(0);

    screen.clear();

    assert!(screen.bookmarks.is_empty());
    assert_eq!(screen.current_bookmark, None);
}

// A filter change re-derives the displayed buffer, which re-indexes every
// line. The viewport and the selection are positional and have to be
// re-anchored, but bookmarks pin to a line id and must survive — a bookmark
// hidden by a filter is supposed to come back with its line.
#[test]
fn a_rebuilt_buffer_keeps_bookmarks_but_re_anchors_the_viewport() {
    let buffer = full_buffer(5);
    let ids = ids(&buffer);
    let mut screen = sized_screen(&buffer, 10);
    screen.toggle_bookmark(&buffer, ScreenPosition { x: 0, y: 3 });
    screen.current_bookmark = Some(ids[2]);
    screen.disable_auto_scroll();
    screen.selection = Some(Selection::new(
        BufferPosition { line: 1, column: 0 },
        BufferPosition { line: 2, column: 1 },
    ));
    screen.evicted_seen = 7;

    screen.rebase_on_rebuilt_buffer();

    assert!(screen.bookmarks.contains(&ids[2]));
    assert_eq!(screen.current_bookmark, Some(ids[2]));
    // Positional state is reset: back to following the bottom, no
    // selection, and the eviction count restarts with the buffer's.
    assert!(screen.auto_scroll);
    assert!(screen.selection.is_none());
    assert_eq!(screen.evicted_seen, 0);
}

#[test]
fn next_index_without_current_anchors_to_the_viewport() {
    let positions = [(2, 100), (10, 101), (18, 102)];

    // Forward: first bookmark below the anchor line.
    assert_eq!(
        Screen::next_bookmark_index(&positions, None, 4, true),
        Some(1)
    );
    // Backward: last bookmark above the anchor line.
    assert_eq!(
        Screen::next_bookmark_index(&positions, None, 4, false),
        Some(0)
    );
    // Forward with nothing below wraps to the first.
    assert_eq!(
        Screen::next_bookmark_index(&positions, None, 100, true),
        Some(0)
    );
    // Backward with nothing above wraps to the last.
    assert_eq!(
        Screen::next_bookmark_index(&positions, None, 0, false),
        Some(2)
    );
}

#[test]
fn next_index_steps_and_wraps_from_the_current_bookmark() {
    let positions = [(2, 100), (10, 101), (18, 102)];

    assert_eq!(
        Screen::next_bookmark_index(&positions, Some(101), 999, true),
        Some(2)
    );
    // Forward off the end wraps to the first.
    assert_eq!(
        Screen::next_bookmark_index(&positions, Some(102), 999, true),
        Some(0)
    );
    // Backward off the front wraps to the last.
    assert_eq!(
        Screen::next_bookmark_index(&positions, Some(100), 999, false),
        Some(2)
    );
}

#[test]
fn next_index_falls_back_to_anchor_when_current_is_gone() {
    let positions = [(2, 100), (10, 101), (18, 102)];
    // Id 999 is not among the positions (its line was filtered out or
    // scrolled off), so navigation restarts from the viewport anchor.
    assert_eq!(
        Screen::next_bookmark_index(&positions, Some(999), 4, true),
        Some(1)
    );
}

#[test]
fn next_index_is_none_when_there_are_no_bookmarks() {
    assert_eq!(Screen::next_bookmark_index(&[], None, 4, true), None);
    assert_eq!(Screen::next_bookmark_index(&[], Some(1), 4, false), None);
}

#[test]
fn navigation_cycles_through_bookmarks_by_id() {
    let buffer = full_buffer(20);
    let ids = ids(&buffer);
    let mut screen = sized_screen(&buffer, 10);
    for line in [2usize, 10, 18] {
        screen.bookmarks.insert(ids[line]);
    }

    // Fresh (no current): anchor is the screen centre (line 4), so the
    // first Tab lands on the first bookmark below it.
    screen.jump_to_next_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[10]));

    screen.jump_to_next_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[18]));

    // Wrap around to the top.
    screen.jump_to_next_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[2]));

    // Shift+Tab steps back, wrapping to the bottom.
    screen.jump_to_previous_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[18]));
}

#[test]
fn navigation_is_a_no_op_without_bookmarks() {
    let buffer = full_buffer(20);
    let mut screen = sized_screen(&buffer, 10);

    screen.jump_to_next_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, None);
}

// The `Tab`-focused bookmark must stand out from the others: it keeps the full
// yellow-background highlight, while every other bookmark drops to a subtler
// yellow foreground on the normal background.
#[test]
fn current_bookmark_is_highlighted_apart_from_other_bookmarks() {
    let ts = Local::now();
    let style_of = |is_bookmarked, is_current| {
        ScreenMode::timestamp_line(ts, false, is_bookmarked, is_current)[0].style
    };

    // A plain (non-bookmarked) line: dim gray text, no background.
    let plain = style_of(false, false);
    assert_eq!(plain.bg, None);
    assert_eq!(plain.fg, Some(Color::DarkGray));

    // A bookmark that isn't the current one: yellow text, normal background.
    let other = style_of(true, false);
    assert_eq!(other.bg, None);
    assert_eq!(other.fg, Some(Color::Yellow));

    // The current bookmark: full yellow-background highlight.
    let current = style_of(true, true);
    assert_eq!(current.bg, Some(Color::Yellow));
    assert_eq!(current.fg, Some(Color::Black));
}

// Issue #239: the display format of bytes with no text form.

#[test]
fn hex_format_rewrites_each_escape() {
    let text = "Hi\\xa5\\x0f!";
    assert_eq!(HexFormat::Escaped.apply(text), text);
    assert_eq!(HexFormat::PrefixedUpper.apply(text), "Hi0xA50x0F!");
    assert_eq!(HexFormat::PrefixedLower.apply(text), "Hi0xa50x0f!");
    assert_eq!(HexFormat::Bare.apply(text), "HiA50F!");
}

#[test]
fn hex_format_skips_what_is_not_an_escape() {
    // A `\x` without two hex digits is text; the escape after it still counts.
    assert_eq!(HexFormat::Bare.apply("\\xzz\\x01\\x+1"), "\\xzz01\\x+1");
    // Multi-byte text around an escape is kept intact.
    assert_eq!(HexFormat::PrefixedUpper.apply("é\\xffç"), "é0xFFç");
    // A truncated escape at the end of the line is left alone.
    assert_eq!(HexFormat::Bare.apply("ab\\x1"), "ab\\x1");
}

#[test]
fn plain_text_strips_ansi_before_formatting() {
    // The ANSI codes go first (they are parsed from the `\x1b[` form), then the
    // remaining escapes take the format; `\n`/`\r` keep their own form.
    let decoder = ScreenDecoder::new(HexFormat::PrefixedUpper);
    let text = decoder.plain_text(b"\x1b[31mok\xa5\x1b[0m\x1b\r\n");
    assert_eq!(text, "ok0xA50x1B\\r\\n");
}

/// The spans drawn for an RX line, without the timestamp in front.
fn rendered(bytes: &[u8], hex_format: HexFormat) -> Vec<ratatui::text::Span<'static>> {
    let decoder = ScreenDecoder::new(hex_format);
    let line = BufferLine::new_rx(Local::now(), bytes.to_vec()).decode(decoder);
    let lines = ScreenMode::Normal.to_lines(
        vec![line],
        None,
        &BTreeSet::new(),
        None,
        hex_format,
        false,
        true,
    );
    lines[0].spans[2..].to_vec()
}

#[test]
fn rendered_line_matches_plain_text_in_every_format() {
    // Selection columns come from the screen and the copy slices `plain_text`,
    // so the two must agree glyph for glyph — `AA` is shorter than `\xaa`.
    let bytes = b"\x1b[32mid:\x01\x1b[0m val=\xa5\xa6\r\n";
    for format in [
        HexFormat::Escaped,
        HexFormat::PrefixedUpper,
        HexFormat::PrefixedLower,
        HexFormat::Bare,
    ] {
        let drawn = rendered(bytes, format)
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(
            drawn,
            ScreenDecoder::new(format).plain_text(bytes),
            "{format:?}"
        );
    }
}

#[test]
fn formatted_bytes_keep_the_special_character_highlight() {
    let spans = rendered(b"a\xa5b", HexFormat::Bare);
    let texts = spans.iter().map(|s| s.content.as_ref()).collect::<Vec<_>>();
    assert_eq!(texts, ["a", "A5", "b"]);
    assert_ne!(spans[1].style, spans[0].style);
}

#[test]
fn hidden_special_characters_are_omitted_from_rendering() {
    let decoder = ScreenDecoder::ascii(HexFormat::default());
    let line = BufferLine::new_rx(Local::now(), b"a\x00b\r\n".to_vec()).decode(decoder);
    let lines = ScreenMode::Normal.to_lines(
        vec![line],
        None,
        &BTreeSet::new(),
        None,
        HexFormat::default(),
        false,
        false,
    );
    let drawn = lines[0].spans[2..]
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert_eq!(drawn, "ab");
    assert_eq!(decoder.plain_text(b"a\x00b\r\n"), "a\\x00b\\r\\n");
}

#[test]
fn display_mode_cycles_ascii_utf8_and_hex() {
    let mut decoder = ScreenDecoder::default();

    assert_eq!(decoder.name(), "UTF-8");
    assert_eq!(decoder.plain_text(b"hello"), "hello");
    assert_eq!(decoder.plain_text(b"\x1b[31mhello\x1b[0m"), "hello");

    decoder.toggle_charset();
    assert_eq!(decoder.name(), "HEX");
    assert_eq!(decoder.plain_text(b"hello"), "68 65 6C 6C 6F");
    assert_eq!(
        decoder.plain_text(b"\x1b[31mhello\x1b[0m"),
        "68 65 6C 6C 6F"
    );

    decoder.toggle_charset();
    assert_eq!(decoder.name(), "ASCII");
}

// ---------------------------------------------------------------------------
// Long lines wrap onto further rows (issue #275). Scrolling, the mouse, search
// and bookmarks all work on buffer lines, so these pin that a line shown on
// several rows still maps back to itself and that the viewport crosses it one
// row at a time without skipping or repeating one.
// ---------------------------------------------------------------------------

use crate::graphics::graphics_task::SaveStats;
use crate::infra::LogLevel;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

/// The text width of the 80-column test screen: 80 minus the borders and the
/// timestamp.
const WIDTH: usize = 65;

/// `n` characters that tell the rows apart: `a` for the first `WIDTH`, `b` for
/// the next, and so on.
fn long_text(n: usize) -> String {
    (0..n)
        .map(|i| (b'a' + (i / WIDTH) as u8 % 26) as char)
        .collect()
}

/// Lines `L000`.. with the line at each index of `long` replaced by a text of
/// the given length.
fn buffer_with_long(total: usize, long: &[(usize, usize)]) -> Buffer {
    let mut buffer = Buffer::new(total.max(1));
    for i in 0..total {
        let text = match long.iter().find(|(line, _)| *line == i) {
            Some((_, len)) => long_text(*len),
            None => format!("L{i:03}"),
        };
        push(&mut buffer, &text);
    }
    buffer
}

/// What the terminal shows for `screen`, one string per row, borders included.
fn render(screen: &Screen, buffer: &Buffer) -> Vec<String> {
    let backend = TestBackend::new(screen.size.width, screen.size.height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    let stats = SaveStats::new(0, "test.txt".to_string(), Color::Reset);
    terminal
        .draw(|frame| screen.draw(buffer, &stats, frame))
        .expect("draw");

    let rendered = terminal.backend().buffer();
    (0..screen.size.height)
        .map(|y| {
            (0..screen.size.width)
                .map(|x| rendered[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

/// The text of the content rows, without borders, the timestamp or trailing
/// blanks.
fn rows_text(screen: &Screen, buffer: &Buffer) -> Vec<String> {
    let rows = render(screen, buffer);
    rows[1..rows.len() - 1]
        .iter()
        .map(|row| {
            row.chars()
                .skip(Screen::CONTENT_OFFSET_X)
                .take(WIDTH)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn total_rows(screen: &Screen, buffer: &Buffer) -> usize {
    (0..buffer.len())
        .map(|line| screen.rows_in(buffer, line))
        .sum()
}

#[test]
fn text_is_cut_into_rows_of_the_width() {
    assert_eq!(Screen::wrap(0, 10), vec![(0, 0)]);
    assert_eq!(Screen::wrap(10, 10), vec![(0, 10)]);
    assert_eq!(Screen::wrap(11, 10), vec![(0, 10), (10, 11)]);
    assert_eq!(Screen::wrap(25, 10), vec![(0, 10), (10, 20), (20, 25)]);
}

#[test]
fn a_line_takes_as_many_rows_as_its_width_needs() {
    let buffer = buffer_with_long(3, &[(1, WIDTH * 3 + 1)]);
    let screen = sized_screen(&buffer, 10);

    assert_eq!(screen.rows_in(&buffer, 0), 1);
    assert_eq!(screen.rows_in(&buffer, 1), 4);
    // A line of exactly the width still fits on one row.
    let exact = buffer_with_long(1, &[(0, WIDTH)]);
    assert_eq!(screen.rows_in(&exact, 0), 1);
}

#[test]
fn a_long_line_is_drawn_on_consecutive_rows_with_one_timestamp() {
    let buffer = buffer_with_long(2, &[(0, WIDTH * 2 + 3)]);
    let screen = screen_on(&buffer, 10);
    let rows = render(&screen, &buffer);

    let text = rows_text(&screen, &buffer);
    assert_eq!(text[0], "a".repeat(WIDTH));
    assert_eq!(text[1], "b".repeat(WIDTH));
    assert_eq!(text[2], "ccc");
    assert_eq!(text[3], "L001");

    // The timestamp is on the first row of the line only: the others are
    // indented under the text.
    let stamp = |row: &str| {
        row.chars()
            .skip(1)
            .take(Screen::TIMESTAMP_WIDTH)
            .collect::<String>()
    };
    assert!(stamp(&rows[1]).contains(':'));
    assert!(stamp(&rows[2]).trim().is_empty());
    assert!(stamp(&rows[3]).trim().is_empty());
    assert!(stamp(&rows[4]).contains(':'));
}

#[test]
fn nothing_is_cut_at_the_right_edge() {
    // The whole point of #275: every character of a long line is on screen.
    let text = (0..300)
        .map(|i| char::from(b'0' + (i % 10) as u8))
        .collect::<String>();
    let mut buffer = Buffer::new(4);
    push(&mut buffer, &text);
    let screen = screen_on(&buffer, 12);

    assert_eq!(rows_text(&screen, &buffer).concat(), text);
}

#[test]
fn the_bottom_of_the_history_is_the_last_row_of_the_last_line() {
    // 7 content rows; the last line wraps over 4, so 3 short lines fit above it.
    let buffer = buffer_with_long(11, &[(10, WIDTH * 3 + 1)]);
    let screen = screen_on(&buffer, 9);

    assert_eq!(screen.max_scroll(&buffer), (7, 0));
    assert_eq!(screen.top(), (7, 0));
    let text = rows_text(&screen, &buffer);
    assert_eq!(text.len(), 7);
    assert_eq!(text[0], "L007");
    assert_eq!(text[6], "d");
}

#[test]
fn a_line_taller_than_the_screen_is_readable_to_its_end() {
    // 20 rows in a 7-row pane: the viewport has to be able to start inside it.
    let buffer = buffer_with_long(1, &[(0, WIDTH * 19 + 5)]);
    let mut screen = screen_on(&buffer, 9);

    assert_eq!(screen.max_scroll(&buffer), (0, 13));
    let text = rows_text(&screen, &buffer);
    assert_eq!(text.last().unwrap(), &"t".repeat(5));

    // Scrolling up walks back through the line a row at a time.
    screen.scroll_vertical(-3, &buffer);
    assert_eq!(screen.top(), (0, 10));
    assert!(!screen.auto_scroll);
    assert_eq!(rows_text(&screen, &buffer)[0], "k".repeat(WIDTH));

    // ... and the top of it is reachable.
    screen.scroll_vertical(-100, &buffer);
    assert_eq!(screen.top(), (0, 0));
    assert_eq!(rows_text(&screen, &buffer)[0], "a".repeat(WIDTH));
}

#[test]
fn scrolling_down_to_the_bottom_resumes_following_it() {
    let buffer = buffer_with_long(1, &[(0, WIDTH * 19 + 5)]);
    let mut screen = screen_on(&buffer, 9);
    screen.scroll_vertical(-5, &buffer);
    assert!(!screen.auto_scroll);

    screen.scroll_vertical(3, &buffer);
    assert!(!screen.auto_scroll, "two rows short of the bottom");

    screen.scroll_vertical(50, &buffer);
    assert_eq!(screen.top(), (0, 13), "never past the last row");
    assert!(screen.auto_scroll);
}

#[test]
fn scrolling_one_row_at_a_time_shows_every_row_exactly_once() {
    // A mix of short and wrapped lines: from the top to the bottom the viewport
    // moves `total - height` times, and each step reveals exactly one new row
    // at the bottom — no row is skipped or shown twice.
    let buffer = buffer_with_long(12, &[(2, WIDTH * 2 + 1), (5, WIDTH * 4), (11, WIDTH + 1)]);
    let mut screen = sized_screen(&buffer, 9);
    let height = 7;

    let mut seen = rows_text(&screen, &buffer);
    let mut steps = 0;
    loop {
        let before = screen.top();
        screen.scroll_vertical(1, &buffer);
        if screen.top() == before {
            break;
        }
        steps += 1;
        seen.push(rows_text(&screen, &buffer).pop().unwrap());
    }

    assert_eq!(steps, total_rows(&screen, &buffer) - height);
    let expected = buffer
        .iter()
        .flat_map(|line| {
            String::from_utf8_lossy(&line.message)
                .chars()
                .collect::<Vec<_>>()
                .chunks(WIDTH)
                .map(|chunk| chunk.iter().collect::<String>())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(seen, expected);
}

#[test]
fn scrolling_up_then_down_returns_to_the_same_place() {
    let buffer = buffer_with_long(30, &[(3, WIDTH * 3), (9, WIDTH * 2 + 2), (20, WIDTH * 6)]);
    let mut screen = screen_on(&buffer, 12);
    screen.scroll_vertical(-17, &buffer);
    let here = screen.top();

    for step in [1, 2, 3, 7, 11] {
        screen.scroll_vertical(-step, &buffer);
        screen.scroll_vertical(step, &buffer);
        assert_eq!(screen.top(), here, "up and down by {step}");
    }
}

#[test]
fn a_frozen_viewport_stays_put_while_wrapped_lines_rotate_out() {
    // #218 with wrapped lines: eviction slides the viewport by lines, and the
    // row inside the first line must survive it.
    let mut buffer = Buffer::new(20);
    for i in 0..20 {
        push(
            &mut buffer,
            &if i % 3 == 0 {
                long_text(WIDTH * 3)
            } else {
                format!("L{i:03}")
            },
        );
    }
    let mut screen = screen_on(&buffer, 9);
    screen.scroll_vertical(-12, &buffer);
    let (line, row) = screen.top();
    let frozen = rows_text(&screen, &buffer);
    assert!(
        line >= 2,
        "far enough from the top to survive two evictions"
    );

    push(&mut buffer, "N1");
    push(&mut buffer, "N2");
    screen.update_after_new_lines(&buffer);

    assert_eq!(screen.top(), (line - 2, row));
    assert_eq!(rows_text(&screen, &buffer), frozen);
}

#[test]
fn the_row_is_dropped_with_the_line_that_was_evicted_under_it() {
    let mut buffer = Buffer::new(6);
    for _ in 0..6 {
        push(&mut buffer, &long_text(WIDTH * 4));
    }
    let mut screen = sized_screen(&buffer, 9);
    screen.update_after_new_lines(&buffer);
    screen.disable_auto_scroll();
    screen.set_top((0, 2));

    push(&mut buffer, "N1");
    screen.update_after_new_lines(&buffer);

    assert_eq!(screen.top(), (0, 0));
}

#[test]
fn auto_scroll_follows_a_wrapped_line_arriving() {
    let mut buffer = buffer_with_long(10, &[]);
    let mut screen = screen_on(&buffer, 9);

    push(&mut buffer, &long_text(WIDTH * 3 + 1));
    screen.update_after_new_lines(&buffer);

    assert!(screen.auto_scroll);
    assert_eq!(rows_text(&screen, &buffer).last().unwrap(), "d");
    assert_eq!(screen.top(), screen.max_scroll(&buffer));
}

#[test]
fn a_resize_that_changes_the_wrapping_keeps_the_viewport_valid() {
    let buffer = buffer_with_long(20, &[(19, WIDTH * 2)]);
    let mut screen = screen_on(&buffer, 9);
    let wide = screen.max_scroll(&buffer);

    // A narrower pane wraps the last line over more rows.
    screen.set_size(
        Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 9,
        },
        &buffer,
    );

    assert!(screen.max_scroll(&buffer) > wide);
    assert_eq!(screen.top(), screen.max_scroll(&buffer));
    assert!(screen.auto_scroll);
}

#[test]
fn a_click_on_a_continuation_row_lands_on_its_line_and_column() {
    let buffer = buffer_with_long(3, &[(1, WIDTH * 3)]);
    let screen = screen_on(&buffer, 10);

    // Row 0 is L000, rows 1..=3 are line 1; y is one lower for the border.
    let on = |x: u16, y: u16| screen.locate(&buffer, &ScreenPosition { x, y });
    assert_eq!(on(14, 1), BufferPosition { line: 0, column: 0 });
    assert_eq!(on(14, 2), BufferPosition { line: 1, column: 0 });
    assert_eq!(
        on(19, 3),
        BufferPosition {
            line: 1,
            column: WIDTH + 5
        }
    );
    assert_eq!(
        on(14, 4),
        BufferPosition {
            line: 1,
            column: WIDTH * 2
        }
    );
    assert_eq!(on(14, 5), BufferPosition { line: 2, column: 0 });
    // Left of the text is the start of the row.
    assert_eq!(
        on(2, 3),
        BufferPosition {
            line: 1,
            column: WIDTH
        }
    );
}

#[test]
fn a_click_past_the_end_of_a_row_stays_on_that_row() {
    let buffer = buffer_with_long(1, &[(0, WIDTH * 2)]);
    let screen = screen_on(&buffer, 10);

    // The terminal is 80 wide but the text stops at column 14 + WIDTH.
    let first_row = screen.locate(&buffer, &ScreenPosition { x: 79, y: 1 });
    assert_eq!(
        first_row,
        BufferPosition {
            line: 0,
            column: WIDTH
        }
    );
}

#[test]
fn a_click_follows_the_viewport_into_a_line() {
    let buffer = buffer_with_long(1, &[(0, WIDTH * 19)]);
    let mut screen = screen_on(&buffer, 9);
    screen.scroll_vertical(-4, &buffer);
    let (line, row) = screen.top();

    let top_row = screen.locate(&buffer, &ScreenPosition { x: 14, y: 1 });
    assert_eq!(
        top_row,
        BufferPosition {
            line,
            column: row * WIDTH
        }
    );
}

#[test]
fn a_click_below_the_last_line_is_past_the_buffer() {
    let buffer = buffer_with_long(2, &[(0, WIDTH * 2)]);
    let screen = screen_on(&buffer, 20);

    // 3 rows of content: the 4th content row (y=4) is empty.
    let below = screen.locate(&buffer, &ScreenPosition { x: 20, y: 6 });
    assert!(below.line >= buffer.len());
}

#[test]
fn selecting_across_wrapped_rows_copies_the_text_without_breaks() {
    let buffer = buffer_with_long(2, &[(0, WIDTH * 3)]);
    let mut screen = screen_on(&buffer, 10);

    // From the 10th character of row 0 to the 5th of row 2.
    screen.set_selection(&buffer, ScreenPosition { x: 14 + 10, y: 1 });
    screen.set_selection_end(&buffer, ScreenPosition { x: 14 + 5, y: 3 });

    let selection = screen.selection().expect("a selection");
    let copied = buffer.get_selection_content(selection, ScreenDecoder::default());
    let expected = long_text(WIDTH * 3)
        .chars()
        .skip(10)
        .take(WIDTH * 2 + 5 - 10)
        .collect::<String>();
    assert_eq!(copied, expected);
}

#[test]
fn a_selection_spanning_wrapped_rows_is_highlighted_on_all_of_them() {
    let buffer = buffer_with_long(1, &[(0, WIDTH * 3)]);
    let mut screen = screen_on(&buffer, 10);
    screen.set_selection(&buffer, ScreenPosition { x: 14 + 62, y: 1 });
    screen.set_selection_end(&buffer, ScreenPosition { x: 14 + 3, y: 2 });

    let backend = TestBackend::new(80, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let stats = SaveStats::new(0, "t".to_string(), Color::Reset);
    terminal.draw(|f| screen.draw(&buffer, &stats, f)).unwrap();
    let cells = terminal.backend().buffer();
    let reversed = |x: u16, y: u16| {
        cells[(x, y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    };

    // Row 0: only the tail from column 62; row 1: only up to column 3.
    assert!(!reversed(14 + 61, 1));
    assert!(reversed(14 + 62, 1));
    assert!(reversed(14 + WIDTH as u16 - 1, 1));
    assert!(reversed(14, 2));
    assert!(reversed(14 + 2, 2));
    assert!(!reversed(14 + 4, 2));
}

#[test]
fn a_right_click_on_a_continuation_row_bookmarks_the_line() {
    let buffer = buffer_with_long(3, &[(1, WIDTH * 3)]);
    let ids = ids(&buffer);
    let mut screen = screen_on(&buffer, 10);

    screen.toggle_bookmark(&buffer, ScreenPosition { x: 20, y: 4 });

    assert!(screen.bookmarks.contains(&ids[1]));
    assert_eq!(screen.bookmarks.len(), 1);
}

#[test]
fn a_search_hit_deep_in_a_long_line_is_brought_into_view() {
    // 30 rows in a 7-row pane; the hit is on row 22.
    let buffer = buffer_with_long(1, &[(0, WIDTH * 30)]);
    let mut screen = sized_screen(&buffer, 9);
    screen.change_mode_to_search("x".to_string(), true, false);
    screen.mode_mut().add_entry(SearchHit {
        position: BufferPosition {
            line: 0,
            column: WIDTH * 22 + 4,
        },
        line_id: 0,
    });

    screen.jump_to_current_search(&buffer);

    let (_, row) = screen.top();
    assert!(
        (19..=22).contains(&row),
        "row {row} must show row 22 centred"
    );
    assert!(!screen.auto_scroll);
}

#[test]
fn search_jumps_cross_wrapped_lines() {
    let buffer = buffer_with_long(10, &[(2, WIDTH * 3), (7, WIDTH * 2)]);
    let mut screen = sized_screen(&buffer, 9);
    screen.change_mode_to_search("x".to_string(), true, false);
    for (line, column) in [(1, 0), (2, WIDTH * 2 + 1), (7, 3)] {
        screen.mode_mut().add_entry(SearchHit {
            position: BufferPosition { line, column },
            line_id: line as u64,
        });
    }

    screen.jump_to_next_search(&buffer);
    assert_eq!(screen.search_indexes(), Some((1, 3)));
    let (line, row) = screen.top();
    assert!(line <= 2 && (line < 2 || row <= 2));

    screen.jump_to_next_search(&buffer);
    screen.jump_to_next_search(&buffer);
    assert_eq!(screen.search_indexes(), Some((0, 3)), "wraps around");
}

#[test]
fn bookmark_navigation_works_with_wrapped_lines() {
    let buffer = buffer_with_long(20, &[(5, WIDTH * 4), (12, WIDTH * 3)]);
    let ids = ids(&buffer);
    let mut screen = sized_screen(&buffer, 10);
    for line in [3usize, 12, 18] {
        screen.bookmarks.insert(ids[line]);
    }

    // From the top the anchor is the pane centre, so the first Tab lands on the
    // first bookmark below it.
    screen.jump_to_next_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[12]));
    assert!(screen.top() <= screen.max_scroll(&buffer));
    screen.jump_to_next_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[18]));
    screen.jump_to_previous_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[12]));
    screen.jump_to_previous_bookmark(&buffer);
    assert_eq!(screen.current_bookmark, Some(ids[3]));
    assert!(screen.top() <= screen.max_scroll(&buffer));
}

#[test]
fn jump_to_start_and_end_with_wrapped_lines() {
    let buffer = buffer_with_long(15, &[(0, WIDTH * 3), (14, WIDTH * 3)]);
    let mut screen = screen_on(&buffer, 9);
    let bottom = screen.top();

    screen.disable_auto_scroll();
    screen.jump_to_start();
    assert_eq!(screen.top(), (0, 0));

    screen.jump_to_end(&buffer);
    assert_eq!(screen.top(), bottom);
    assert!(screen.auto_scroll);
}

#[test]
fn a_page_scroll_never_skips_rows() {
    let buffer = buffer_with_long(30, &[(4, WIDTH * 5), (13, WIDTH * 3), (22, WIDTH * 8)]);
    let mut screen = screen_on(&buffer, 12);
    let page = screen.size().height.saturating_sub(5) as isize;
    screen.jump_to_start();
    screen.disable_auto_scroll();

    let before = rows_text(&screen, &buffer);
    screen.scroll_vertical(page, &buffer);
    let after = rows_text(&screen, &buffer);

    // A page is smaller than the pane, so the two views overlap: the last rows
    // of the first one are the first rows of the second.
    let overlap = before.len() - page as usize;
    assert_eq!(before[before.len() - overlap..], after[..overlap]);
}

#[test]
fn a_log_line_does_not_show_its_break() {
    // A multi-line log reaches the buffer as one line per piece, each but the
    // last ending in `\r\n`; that ending must not be drawn.
    let mut buffer = Buffer::new(4);
    *&mut buffer += BufferLine::new_log(Local::now(), LogLevel::Info, b"first\r\n".to_vec());
    *&mut buffer += BufferLine::new_log(Local::now(), LogLevel::Info, b"  second".to_vec());
    let screen = screen_on(&buffer, 8);

    let text = rows_text(&screen, &buffer);
    assert_eq!(text[0], "first");
    assert_eq!(text[1], "  second");
}

#[test]
fn a_literal_break_in_the_middle_of_a_log_is_kept() {
    // Only the ending the split adds is hidden: a quoted value like
    // `"OK\r\n"` inside a message is data and stays visible.
    let mut buffer = Buffer::new(2);
    *&mut buffer += BufferLine::new_log(
        Local::now(),
        LogLevel::Info,
        b"got \"OK\r\n\" back".to_vec(),
    );
    let screen = screen_on(&buffer, 8);

    assert_eq!(rows_text(&screen, &buffer)[0], "got \"OK\\r\\n\" back");
}

#[test]
fn a_long_log_line_wraps_and_a_hidden_level_takes_no_rows() {
    let mut buffer = Buffer::new(4);
    *&mut buffer += BufferLine::new_log(
        Local::now(),
        LogLevel::Debug,
        long_text(WIDTH * 3).into_bytes(),
    );
    push(&mut buffer, "rx");
    let mut screen = screen_on(&buffer, 10);

    assert_eq!(screen.rows_in(&buffer, 0), 3);
    assert_eq!(rows_text(&screen, &buffer).len(), 8);

    screen.set_log_level(LogLevel::Error);
    assert_eq!(screen.rows_in(&buffer, 0), 0, "hidden, so no rows");
    assert_eq!(rows_text(&screen, &buffer)[0], "rx");
}

#[test]
fn an_empty_buffer_and_a_tiny_pane_do_not_panic() {
    let buffer = Buffer::new(4);
    let mut screen = screen_on(&buffer, 9);
    screen.scroll_vertical(-5, &buffer);
    screen.scroll_vertical(5, &buffer);
    screen.jump_to_start();
    screen.jump_to_end(&buffer);
    assert_eq!(screen.top(), (0, 0));
    assert!(!screen.can_scroll(&buffer));
    let _ = render(&screen, &buffer);

    let buffer = buffer_with_long(3, &[(1, WIDTH * 3)]);
    let mut tiny = Screen::default();
    tiny.set_size(
        Rect {
            x: 0,
            y: 0,
            width: 3,
            height: 2,
        },
        &buffer,
    );
    tiny.scroll_vertical(-3, &buffer);
    tiny.scroll_vertical(3, &buffer);
    let _ = render(&tiny, &buffer);
}
