//! Live view of `!test` runs in the top-right corner of the scrollback: one
//! panel per plugin, one braille dot per test, raised in green once it passes.

use crate::graphics::{screen::ScreenPosition, theme::theme};
use ratatui::{
    Frame,
    layout::{Margin, Position, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState,
    },
};

const BRAILLE_BLANK: u32 = 0x2800;
/// Braille dot bits in the order tests fill a cell: left to right, then down.
const DOTS: [u8; 8] = [0x01, 0x08, 0x02, 0x10, 0x04, 0x20, 0x40, 0x80];
const TESTS_PER_CELL: usize = DOTS.len();
/// Caps the dots only: a longer title widens the panel up to the scrollback.
const MAX_WIDTH_PERCENT: u16 = 25;
const MAX_HEIGHT_PERCENT: u16 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestOutcome {
    Pending,
    Pass,
    Fail,
    Skip,
}

impl TestOutcome {
    /// Parses a result of `scope.lua`'s test runner (`pass`, `fail`, `skip`).
    pub fn from_result(result: &str) -> Option<Self> {
        match result {
            "pass" => Some(Self::Pass),
            "fail" => Some(Self::Fail),
            "skip" => Some(Self::Skip),
            _ => None,
        }
    }
}

/// Progress of a test suite, as the plugin engine reports it. `suite`, the id
/// of the suite's call, tells one run apart from the plugin's earlier ones.
#[derive(Clone, Debug, PartialEq)]
pub enum TestEvent {
    Started {
        suite: u64,
        plugin: String,
        total: usize,
    },
    Result {
        suite: u64,
        index: usize,
        outcome: TestOutcome,
    },
    Finished {
        suite: u64,
    },
}

#[derive(Debug, PartialEq)]
enum Cell {
    /// None of the cell's tests has run yet: every slot is raised, in gray.
    Pending(char),
    /// Only the slots of the tests that passed are raised, in green.
    Done(char),
}

/// What [`layout`] needs to size a panel.
#[derive(Clone, Copy, Debug)]
struct PanelSize {
    tests: usize,
    title_width: u16,
}

/// How a panel lays its cells out in rows.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Grid {
    /// Width of the number of each row's first test; 0 when one row holds
    /// every cell.
    label_width: usize,
    columns: usize,
}

impl Grid {
    fn new(tests: usize, inner_width: usize) -> Self {
        let cells = tests.div_ceil(TESTS_PER_CELL);
        if cells <= inner_width {
            return Self {
                label_width: 0,
                columns: inner_width.max(1),
            };
        }

        let label_width = tests.to_string().len();
        Self {
            label_width,
            columns: inner_width.saturating_sub(label_width + 1).max(1),
        }
    }

    fn rows(&self, tests: usize) -> usize {
        tests.div_ceil(TESTS_PER_CELL).max(1).div_ceil(self.columns)
    }

    /// The number of the first test in `row`, counting from 1.
    fn first_test(&self, row: usize) -> usize {
        row * self.columns * TESTS_PER_CELL + 1
    }
}

/// The test panels on screen, top to bottom in the order their plugins first
/// ran a suite.
#[derive(Debug, Default)]
pub struct TestPanels {
    panels: Vec<TestPanel>,
    /// The terminal and scrollback areas of the last draw, to find the panel
    /// under the mouse.
    viewport: Option<(Rect, Rect)>,
}

impl TestPanels {
    /// Applies `event`: a started suite replaces its plugin's panel, or opens
    /// a panel below the others.
    pub fn update(&mut self, event: TestEvent) {
        match event {
            TestEvent::Started {
                suite,
                plugin,
                total,
            } => {
                let panel = TestPanel::new(suite, plugin, total);
                match self.panels.iter_mut().find(|p| p.plugin == panel.plugin) {
                    Some(slot) => *slot = panel,
                    None => self.panels.push(panel),
                }
            }
            TestEvent::Result {
                suite,
                index,
                outcome,
            } => {
                if let Some(slot) = self
                    .panel_mut(suite)
                    .and_then(|panel| panel.outcomes.get_mut(index))
                {
                    *slot = outcome;
                }
            }
            TestEvent::Finished { suite } => {
                if let Some(panel) = self.panel_mut(suite) {
                    panel.finished = true;
                }
            }
        }
    }

    /// Closes the panels of the suites that finished; a running suite keeps
    /// its panel.
    pub fn clear_finished(&mut self) {
        self.panels.retain(|panel| !panel.finished);
    }

    /// Draws the panels down the top-right corner of `screen`, the
    /// scrollback's area, border included.
    pub fn draw(&mut self, frame: &mut Frame, screen: Rect) {
        self.viewport = Some((frame.area(), screen));

        for (panel, area) in self.panels.iter().zip(self.areas()) {
            panel.draw(frame, area);
        }
    }

    /// Scrolls the panel under `position` by `rows`, up when negative; false
    /// when no panel is there.
    pub fn scroll(&mut self, position: ScreenPosition, rows: isize) -> bool {
        let position = Position::new(position.x, position.y);
        let areas = self.areas();
        let Some(index) = areas.iter().position(|area| area.contains(position)) else {
            return false;
        };

        self.panels[index].scroll(rows, areas[index]);
        true
    }

    fn areas(&self) -> Vec<Rect> {
        let Some((terminal, screen)) = self.viewport else {
            return vec![];
        };
        let sizes = self
            .panels
            .iter()
            .map(|panel| PanelSize {
                tests: panel.outcomes.len(),
                title_width: panel.title_width(),
            })
            .collect::<Vec<_>>();

        layout(terminal, screen, &sizes)
    }

    fn panel_mut(&mut self, suite: u64) -> Option<&mut TestPanel> {
        self.panels.iter_mut().find(|panel| panel.suite == suite)
    }
}

#[derive(Debug)]
struct TestPanel {
    suite: u64,
    plugin: String,
    outcomes: Vec<TestOutcome>,
    finished: bool,
    /// First cell of the top row the user scrolled to; `None` follows the
    /// running test.
    pinned_cell: Option<usize>,
}

impl TestPanel {
    fn new(suite: u64, plugin: String, total: usize) -> Self {
        Self {
            suite,
            plugin,
            outcomes: vec![TestOutcome::Pending; total],
            finished: false,
            pinned_cell: None,
        }
    }

    fn count(&self, outcome: TestOutcome) -> usize {
        self.outcomes.iter().filter(|o| **o == outcome).count()
    }

    fn cells(&self) -> Vec<Cell> {
        self.outcomes
            .chunks(TESTS_PER_CELL)
            .map(|chunk| {
                if chunk.iter().all(|o| *o == TestOutcome::Pending) {
                    Cell::Pending(braille(chunk.iter().map(|_| true)))
                } else {
                    Cell::Done(braille(chunk.iter().map(|o| *o == TestOutcome::Pass)))
                }
            })
            .collect()
    }

    /// The cell of the running test, or the last cell once none is pending.
    fn focus_cell(&self) -> usize {
        self.outcomes
            .iter()
            .position(|o| *o == TestOutcome::Pending)
            .unwrap_or(self.outcomes.len().saturating_sub(1))
            / TESTS_PER_CELL
    }

    fn title(&self) -> Line<'static> {
        let done = self.outcomes.len() - self.count(TestOutcome::Pending);

        title_line(done, self.outcomes.len(), &self.plugin)
    }

    fn summary(&self) -> Line<'static> {
        summary_line(
            self.count(TestOutcome::Pass),
            self.count(TestOutcome::Fail),
            self.count(TestOutcome::Skip),
        )
    }

    /// The widest the title and summary get while the suite runs, so the panel
    /// keeps one width as the counts grow.
    fn title_width(&self) -> u16 {
        let total = self.outcomes.len();
        let width = title_line(total, total, &self.plugin)
            .width()
            .max(summary_line(total, total, total).width());

        u16::try_from(width).unwrap_or(u16::MAX)
    }

    fn border_color(&self) -> Color {
        if !self.finished {
            theme().border
        } else if self.count(TestOutcome::Fail) > 0 {
            theme().log_error
        } else {
            theme().log_success
        }
    }

    fn grid(&self, area: Rect) -> Grid {
        Grid::new(self.outcomes.len(), area.width.saturating_sub(2) as usize)
    }

    /// The row the running test keeps in view.
    fn followed_row(&self, grid: Grid, visible: usize) -> usize {
        let total = grid.rows(self.outcomes.len());

        first_row(total, visible, self.focus_cell() / grid.columns)
    }

    fn top_row(&self, grid: Grid, visible: usize) -> usize {
        let total = grid.rows(self.outcomes.len());

        match self.pinned_cell {
            Some(cell) => (cell / grid.columns).min(total.saturating_sub(visible)),
            None => self.followed_row(grid, visible),
        }
    }

    /// Scrolls the rows shown in `area` by `rows`; reaching the row of the
    /// running test (or the last row once the suite ended) follows it again.
    fn scroll(&mut self, rows: isize, area: Rect) {
        let grid = self.grid(area);
        let visible = area.height.saturating_sub(2) as usize;
        let total = grid.rows(self.outcomes.len());
        if total <= visible {
            return;
        }

        let top = self
            .top_row(grid, visible)
            .saturating_add_signed(rows)
            .min(total - visible);
        self.pinned_cell = (top < self.followed_row(grid, visible)).then_some(top * grid.columns);
    }

    /// Draws the panel in `area`, which [`layout`] made at least 3x3.
    fn draw(&self, frame: &mut Frame, area: Rect) {
        let cells = self.cells();
        let grid = self.grid(area);
        let rows = area.height.saturating_sub(2) as usize;
        let total_rows = grid.rows(self.outcomes.len());
        let top = self.top_row(grid, rows);
        let border_color = self.border_color();

        let block = Block::default()
            .title(self.title())
            .title_bottom(self.summary())
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color));

        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(dot_lines(&cells, grid, top, rows)).block(block),
            area,
        );

        if total_rows > rows {
            let mut state = ScrollbarState::new(total_rows - rows + 1)
                .position(top)
                .viewport_content_length(rows);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some(theme().icons.scroll_up.as_str()))
                .end_symbol(Some(theme().icons.scroll_down.as_str()))
                .thumb_style(Style::default().fg(border_color))
                .track_style(Style::default().fg(theme().hint));
            let track = area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            });

            frame.render_stateful_widget(scrollbar, track, &mut state);
        }
    }
}

fn title_line(done: usize, total: usize, plugin: &str) -> Line<'static> {
    Line::from(format!(" {done}/{total} {plugin} "))
}

fn summary_line(passed: usize, failed: usize, skipped: usize) -> Line<'static> {
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            format!("✓{passed}"),
            Style::default().fg(theme().log_success),
        ),
        Span::raw(" "),
        Span::styled(format!("✗{failed}"), Style::default().fg(theme().log_error)),
    ];

    if skipped > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("○{skipped}"),
            Style::default().fg(theme().log_warning),
        ));
    }
    spans.push(Span::raw(" "));

    Line::from(spans)
}

fn braille(slots: impl Iterator<Item = bool>) -> char {
    let bits = slots
        .zip(DOTS)
        .filter(|(raised, _)| *raised)
        .fold(0u32, |bits, (_, dot)| bits | dot as u32);

    char::from_u32(BRAILLE_BLANK + bits).expect("U+2800..=U+28FF are all braille characters")
}

/// Areas of the panels, stacked down from the top-right corner inside
/// `screen`'s border with one shared width. The panels that do not fit get no
/// area.
fn layout(terminal: Rect, screen: Rect, panels: &[PanelSize]) -> Vec<Rect> {
    let inside = screen.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    let max_dots = (terminal.width * MAX_WIDTH_PERCENT / 100).saturating_sub(2) as usize;
    let max_height = terminal.height * MAX_HEIGHT_PERCENT / 100;

    let content_width = panels
        .iter()
        .map(|panel| {
            let dots = panel
                .tests
                .div_ceil(TESTS_PER_CELL)
                .clamp(1, max_dots.max(1));
            u16::try_from(dots)
                .unwrap_or(u16::MAX)
                .max(panel.title_width)
        })
        .max()
        .unwrap_or(1);
    let width = content_width.saturating_add(2).min(inside.width);

    if width < 3 {
        return vec![];
    }

    let mut areas = vec![];
    let mut y = inside.y;
    for panel in panels {
        let rows = Grid::new(panel.tests, (width - 2) as usize).rows(panel.tests);
        let height = u16::try_from(rows)
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(max_height)
            .min(inside.bottom().saturating_sub(y));
        if height < 3 {
            break;
        }

        areas.push(Rect {
            x: inside.right() - width,
            y,
            width,
            height,
        });
        y += height;
    }

    areas
}

/// The first of `total` rows to show in `visible` ones, keeping the `focus`
/// row in view.
fn first_row(total: usize, visible: usize, focus: usize) -> usize {
    if total <= visible {
        return 0;
    }

    (focus + 1).saturating_sub(visible).min(total - visible)
}

fn dot_lines(cells: &[Cell], grid: Grid, first_row: usize, rows: usize) -> Vec<Line<'static>> {
    cells
        .chunks(grid.columns)
        .enumerate()
        .skip(first_row)
        .take(rows)
        .map(|(row, cells)| {
            let mut spans = vec![];
            if grid.label_width > 0 {
                spans.push(Span::styled(
                    format!(
                        "{:>width$} ",
                        grid.first_test(row),
                        width = grid.label_width
                    ),
                    Style::default().fg(theme().hint),
                ));
            }
            spans.extend(cells.iter().map(|cell| match cell {
                Cell::Pending(dots) => {
                    Span::styled(dots.to_string(), Style::default().fg(theme().hint))
                }
                Cell::Done(dots) => {
                    Span::styled(dots.to_string(), Style::default().fg(theme().log_success))
                }
            }));

            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use TestOutcome::{Fail, Pass, Pending, Skip};
    use ratatui::{Terminal, backend::TestBackend};

    fn panel(outcomes: &[TestOutcome]) -> TestPanel {
        TestPanel {
            suite: 1,
            plugin: "demo".to_string(),
            outcomes: outcomes.to_vec(),
            finished: false,
            pinned_cell: None,
        }
    }

    fn size(tests: usize, title_width: u16) -> PanelSize {
        PanelSize { tests, title_width }
    }

    fn started(suite: u64, plugin: &str, total: usize) -> TestEvent {
        TestEvent::Started {
            suite,
            plugin: plugin.to_string(),
            total,
        }
    }

    fn result(suite: u64, index: usize, outcome: TestOutcome) -> TestEvent {
        TestEvent::Result {
            suite,
            index,
            outcome,
        }
    }

    fn plugins(panels: &TestPanels) -> Vec<(&str, u64)> {
        panels
            .panels
            .iter()
            .map(|panel| (panel.plugin.as_str(), panel.suite))
            .collect()
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    fn render(panels: &mut TestPanels, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let screen = Rect::new(0, 0, width, height - 3);
        terminal.draw(|f| panels.draw(f, screen)).unwrap();
        terminal
    }

    fn row(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn a_full_pending_cell_raises_all_eight_dots() {
        assert_eq!(panel(&[Pending; 8]).cells(), vec![Cell::Pending('⣿')]);
    }

    #[test]
    fn a_partial_pending_cell_raises_only_the_slots_it_holds() {
        assert_eq!(panel(&[Pending; 3]).cells(), vec![Cell::Pending('⠋')]);
    }

    #[test]
    fn tests_fill_a_cell_left_to_right_then_down() {
        let outcomes = [Pass, Fail, Pass, Fail, Pass, Fail, Pass, Fail];

        assert_eq!(panel(&outcomes).cells(), vec![Cell::Done('⡇')]);
    }

    #[test]
    fn a_cell_with_a_finished_test_shows_only_the_passed_ones() {
        assert_eq!(
            panel(&[Pass, Fail, Skip, Pass, Pending]).cells(),
            vec![Cell::Done('⠑')]
        );
    }

    #[test]
    fn a_finished_cell_without_passes_is_blank() {
        assert_eq!(panel(&[Fail, Skip]).cells(), vec![Cell::Done('⠀')]);
    }

    #[test]
    fn every_eight_tests_take_one_more_cell() {
        assert_eq!(panel(&[Pending; 17]).cells().len(), 3);
    }

    #[test]
    fn the_focus_is_the_cell_of_the_running_test() {
        let mut outcomes = vec![Pass; 20];
        outcomes.extend([Pending; 20]);

        assert_eq!(panel(&outcomes).focus_cell(), 2);
    }

    #[test]
    fn the_focus_is_the_last_cell_once_no_test_is_pending() {
        assert_eq!(panel(&[Pass; 40]).focus_cell(), 4);
    }

    #[test]
    fn a_single_row_has_no_labels() {
        assert_eq!(
            Grid::new(80, 10),
            Grid {
                label_width: 0,
                columns: 10
            }
        );
    }

    #[test]
    fn wrapped_rows_make_room_for_the_number_of_their_first_test() {
        let grid = Grid::new(4000, 38);

        assert_eq!(
            grid,
            Grid {
                label_width: 4,
                columns: 33
            }
        );
        assert_eq!(grid.rows(4000), 16);
        assert_eq!(grid.first_test(0), 1);
        assert_eq!(grid.first_test(2), 529);
    }

    #[test]
    fn the_panel_is_capped_at_a_quarter_of_the_width_and_30_percent_of_the_height() {
        let terminal = Rect::new(0, 0, 160, 40);
        let screen = Rect::new(0, 0, 160, 37);

        assert_eq!(
            layout(terminal, screen, &[size(8000, 10)]),
            [Rect::new(119, 1, 40, 12)]
        );
    }

    #[test]
    fn the_panel_shrinks_to_its_content_in_the_top_right_corner() {
        let terminal = Rect::new(0, 0, 160, 40);
        let screen = Rect::new(0, 0, 160, 37);

        assert_eq!(
            layout(terminal, screen, &[size(16, 12)]),
            [Rect::new(145, 1, 14, 3)]
        );
    }

    #[test]
    fn the_cells_wrap_into_more_rows_when_one_row_is_full() {
        let terminal = Rect::new(0, 0, 80, 24);
        let screen = Rect::new(0, 0, 80, 21);

        assert_eq!(
            layout(terminal, screen, &[size(320, 10)]),
            [Rect::new(59, 1, 20, 5)]
        );
    }

    #[test]
    fn a_title_wider_than_a_quarter_widens_the_panel() {
        let terminal = Rect::new(0, 0, 80, 24);
        let screen = Rect::new(0, 0, 80, 21);

        assert_eq!(
            layout(terminal, screen, &[size(320, 30)]),
            [Rect::new(47, 1, 32, 4)]
        );
    }

    #[test]
    fn the_panel_never_gets_wider_than_the_scrollback() {
        let terminal = Rect::new(0, 0, 80, 24);
        let screen = Rect::new(0, 0, 80, 21);

        assert_eq!(
            layout(terminal, screen, &[size(320, 100)]),
            [Rect::new(1, 1, 78, 3)]
        );
    }

    #[test]
    fn stacked_panels_share_the_widest_width() {
        let terminal = Rect::new(0, 0, 160, 40);
        let screen = Rect::new(0, 0, 160, 37);

        assert_eq!(
            layout(terminal, screen, &[size(16, 12), size(40, 16)]),
            [Rect::new(141, 1, 18, 3), Rect::new(141, 4, 18, 3)]
        );
    }

    #[test]
    fn each_stacked_panel_has_its_own_height_cap() {
        let terminal = Rect::new(0, 0, 160, 40);
        let screen = Rect::new(0, 0, 160, 37);

        assert_eq!(
            layout(terminal, screen, &[size(8000, 10), size(8000, 10)]),
            [Rect::new(119, 1, 40, 12), Rect::new(119, 13, 40, 12)]
        );
    }

    #[test]
    fn panels_below_the_scrollback_are_left_out() {
        let terminal = Rect::new(0, 0, 80, 24);
        let screen = Rect::new(0, 0, 80, 21);

        assert_eq!(
            layout(terminal, screen, &[size(8000, 10); 4]),
            [
                Rect::new(59, 1, 20, 7),
                Rect::new(59, 8, 20, 7),
                Rect::new(59, 15, 20, 5),
            ]
        );
    }

    #[test]
    fn no_panel_fits_a_tiny_terminal() {
        let terminal = Rect::new(0, 0, 10, 8);

        assert_eq!(layout(terminal, terminal, &[size(32, 4)]), []);
    }

    #[test]
    fn rows_that_fit_start_at_the_top() {
        assert_eq!(first_row(3, 5, 2), 0);
    }

    #[test]
    fn the_rows_scroll_once_the_focus_passes_the_last_visible_one() {
        assert_eq!(first_row(20, 5, 4), 0);
        assert_eq!(first_row(20, 5, 5), 1);
        assert_eq!(first_row(20, 5, 12), 8);
    }

    #[test]
    fn the_rows_stop_scrolling_at_the_last_page() {
        assert_eq!(first_row(20, 5, 19), 15);
        assert_eq!(first_row(20, 5, 30), 15);
    }

    #[test]
    fn only_the_rows_in_the_window_are_laid_out() {
        let cells = "abcdefg".chars().map(Cell::Done).collect::<Vec<_>>();
        let grid = Grid {
            label_width: 0,
            columns: 3,
        };

        assert_eq!(text(&dot_lines(&cells, grid, 0, 2)), vec!["abc", "def"]);
        assert_eq!(text(&dot_lines(&cells, grid, 1, 2)), vec!["def", "g"]);
    }

    #[test]
    fn each_row_starts_with_the_number_of_its_first_test() {
        let cells = "abcdefg".chars().map(Cell::Done).collect::<Vec<_>>();
        let grid = Grid {
            label_width: 2,
            columns: 3,
        };

        assert_eq!(
            text(&dot_lines(&cells, grid, 0, 3)),
            vec![" 1 abc", "25 def", "49 g"]
        );
    }

    #[test]
    fn a_suite_of_another_plugin_opens_a_panel_below() {
        let mut panels = TestPanels::default();

        panels.update(started(1, "modem", 4));
        panels.update(started(2, "gps", 3));

        assert_eq!(plugins(&panels), [("modem", 1), ("gps", 2)]);
    }

    #[test]
    fn a_new_suite_of_the_same_plugin_replaces_its_panel_in_place() {
        let mut panels = TestPanels::default();

        panels.update(started(1, "modem", 4));
        panels.update(started(2, "gps", 3));
        panels.update(result(1, 0, Pass));
        panels.update(started(3, "modem", 2));

        assert_eq!(plugins(&panels), [("modem", 3), ("gps", 2)]);
        assert_eq!(panels.panels[0].outcomes, [Pending; 2]);
    }

    #[test]
    fn events_go_to_the_panel_of_their_suite() {
        let mut panels = TestPanels::default();

        panels.update(started(1, "modem", 2));
        panels.update(started(2, "gps", 2));
        panels.update(result(2, 1, Fail));
        panels.update(TestEvent::Finished { suite: 2 });

        assert_eq!(panels.panels[0].outcomes, [Pending; 2]);
        assert!(!panels.panels[0].finished);
        assert_eq!(panels.panels[1].outcomes, [Pending, Fail]);
        assert!(panels.panels[1].finished);
    }

    #[test]
    fn a_result_out_of_range_is_ignored() {
        let mut panels = TestPanels::default();

        panels.update(started(1, "modem", 2));
        panels.update(result(1, 5, Pass));

        assert_eq!(panels.panels[0].outcomes, [Pending; 2]);
    }

    #[test]
    fn results_before_any_suite_are_ignored() {
        let mut panels = TestPanels::default();

        panels.update(result(1, 0, Pass));

        assert!(panels.panels.is_empty());
    }

    #[test]
    fn clearing_closes_only_the_finished_panels() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 2));
        panels.update(started(2, "gps", 2));
        panels.update(started(3, "wifi", 2));
        panels.update(TestEvent::Finished { suite: 1 });
        panels.update(TestEvent::Finished { suite: 3 });

        panels.clear_finished();

        assert_eq!(plugins(&panels), [("gps", 2)]);
    }

    #[test]
    fn a_running_panel_kept_by_clearing_still_takes_its_results() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 2));

        panels.clear_finished();
        panels.update(result(1, 0, Pass));

        assert_eq!(panels.panels[0].outcomes, [Pass, Pending]);
    }

    #[test]
    fn the_title_counts_the_finished_tests_before_the_plugin_name() {
        assert_eq!(
            panel(&[Pass, Fail, Pending]).title().to_string(),
            " 2/3 demo "
        );
    }

    #[test]
    fn the_title_width_does_not_grow_as_the_suite_runs() {
        let width = panel(&[Pending; 12]).title_width();

        assert_eq!(width, " ✓12 ✗12 ○12 ".chars().count() as u16);
        assert_eq!(panel(&[Pass; 12]).title_width(), width);
    }

    #[test]
    fn the_summary_shows_skips_only_when_there_are_any() {
        assert_eq!(panel(&[Pass, Fail]).summary().to_string(), " ✓1 ✗1 ");
        assert_eq!(
            panel(&[Pass, Skip, Skip]).summary().to_string(),
            " ✓1 ✗0 ○2 "
        );
    }

    #[test]
    fn the_border_shows_the_verdict_once_the_suite_finishes() {
        let mut running = panel(&[Pass, Fail]);
        assert_eq!(running.border_color(), theme().border);

        running.finished = true;
        assert_eq!(running.border_color(), theme().log_error);

        let mut passed = panel(&[Pass, Skip]);
        passed.finished = true;
        assert_eq!(passed.border_color(), theme().log_success);
    }

    #[test]
    fn two_suites_are_drawn_one_below_the_other() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 16));
        panels.update(started(2, "gps", 16));

        let terminal = render(&mut panels, 80, 24);

        assert!(
            row(&terminal, 1).ends_with("╭ 0/16 modem ─╮ "),
            "{}",
            row(&terminal, 1)
        );
        assert!(row(&terminal, 2).ends_with("│⣿⣿           │ "));
        assert!(
            row(&terminal, 4).ends_with("╭ 0/16 gps ───╮ "),
            "{}",
            row(&terminal, 4)
        );
    }

    #[test]
    fn a_long_plugin_name_is_not_cut() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "a_plugin_with_a_long_name", 300));

        let terminal = render(&mut panels, 80, 24);

        assert!(
            row(&terminal, 1).contains(" 0/300 a_plugin_with_a_long_name "),
            "{}",
            row(&terminal, 1)
        );
    }

    #[test]
    fn wrapped_rows_are_drawn_with_their_first_test() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 4000));

        let terminal = render(&mut panels, 160, 40);

        assert!(
            row(&terminal, 2).contains("│   1 ⣿"),
            "{}",
            row(&terminal, 2)
        );
        assert!(
            row(&terminal, 3).contains("│ 265 ⣿"),
            "{}",
            row(&terminal, 3)
        );
    }

    #[test]
    fn a_panel_too_short_for_its_rows_gets_a_scrollbar() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 4000));

        let terminal = render(&mut panels, 160, 40);

        assert_eq!(
            terminal.backend().buffer()[(158, 2)].symbol(),
            theme().icons.scroll_up
        );
    }

    #[test]
    fn a_panel_whose_rows_fit_has_no_scrollbar() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 16));

        let terminal = render(&mut panels, 160, 40);

        assert_eq!(terminal.backend().buffer()[(158, 2)].symbol(), "│");
    }

    fn pass(panels: &mut TestPanels, suite: u64, tests: std::ops::Range<usize>) {
        for index in tests {
            panels.update(result(suite, index, Pass));
        }
    }

    fn finished_suite(panels: &mut TestPanels, suite: u64, plugin: &str) {
        panels.update(started(suite, plugin, 4000));
        pass(panels, suite, 0..4000);
        panels.update(TestEvent::Finished { suite });
    }

    const OVER_THE_FIRST_PANEL: ScreenPosition = ScreenPosition { x: 130, y: 5 };

    #[test]
    fn the_wheel_over_a_panel_shows_earlier_rows() {
        let mut panels = TestPanels::default();
        finished_suite(&mut panels, 1, "modem");
        render(&mut panels, 160, 40);

        assert!(panels.scroll(OVER_THE_FIRST_PANEL, -2));

        let terminal = render(&mut panels, 160, 40);
        assert!(
            row(&terminal, 2).contains("│1057 ⣿"),
            "{}",
            row(&terminal, 2)
        );
    }

    #[test]
    fn scrolling_back_down_to_the_last_row_follows_again() {
        let mut panels = TestPanels::default();
        finished_suite(&mut panels, 1, "modem");
        render(&mut panels, 160, 40);

        panels.scroll(OVER_THE_FIRST_PANEL, -2);
        assert!(panels.panels[0].pinned_cell.is_some());

        panels.scroll(OVER_THE_FIRST_PANEL, 5);
        assert_eq!(panels.panels[0].pinned_cell, None);
    }

    #[test]
    fn a_scrolled_panel_stays_put_while_the_suite_runs() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 4000));
        pass(&mut panels, 1, 0..3000);
        render(&mut panels, 160, 40);

        panels.scroll(OVER_THE_FIRST_PANEL, -1);
        pass(&mut panels, 1, 3000..3600);

        let terminal = render(&mut panels, 160, 40);
        assert!(
            row(&terminal, 2).contains("│ 265 ⣿"),
            "{}",
            row(&terminal, 2)
        );
    }

    #[test]
    fn the_wheel_scrolls_only_the_panel_under_it() {
        let mut panels = TestPanels::default();
        finished_suite(&mut panels, 1, "modem");
        finished_suite(&mut panels, 2, "gps");
        render(&mut panels, 160, 40);

        assert!(panels.scroll(ScreenPosition { x: 130, y: 15 }, -1));

        assert_eq!(panels.panels[0].pinned_cell, None);
        assert!(panels.panels[1].pinned_cell.is_some());
    }

    #[test]
    fn the_wheel_away_from_every_panel_scrolls_the_scrollback() {
        let mut panels = TestPanels::default();
        finished_suite(&mut panels, 1, "modem");
        render(&mut panels, 160, 40);

        assert!(!panels.scroll(ScreenPosition { x: 10, y: 5 }, -1));
    }

    #[test]
    fn the_wheel_over_a_panel_that_fits_scrolls_nothing() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 16));
        render(&mut panels, 160, 40);

        assert!(panels.scroll(ScreenPosition { x: 150, y: 2 }, -1));
        assert_eq!(panels.panels[0].pinned_cell, None);
    }

    #[test]
    fn no_panel_takes_the_wheel_before_the_first_draw() {
        let mut panels = TestPanels::default();
        panels.update(started(1, "modem", 4000));

        assert!(!panels.scroll(OVER_THE_FIRST_PANEL, -1));
    }

    #[test]
    fn a_new_suite_follows_the_running_test_again() {
        let mut panels = TestPanels::default();
        finished_suite(&mut panels, 1, "modem");
        render(&mut panels, 160, 40);
        panels.scroll(OVER_THE_FIRST_PANEL, -2);

        panels.update(started(2, "modem", 4000));

        assert_eq!(panels.panels[0].pinned_cell, None);
    }
}
