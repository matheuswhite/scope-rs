//! End-to-end tests that drive the real `scope` TUI, the Rust equivalent of the
//! manual `test-tui` skill procedure.
//!
//! How it works (no `socat`/`tmux` required):
//!   * A virtual serial port is created with `openpty` (`VirtualSerial`); its
//!     slave path is handed to `scope serial <path> <baud>` so the app has a
//!     port to "connect" to.
//!   * The app is spawned inside a real PTY via `portable-pty`, which gives the
//!     controlling terminal that crossterm's raw mode needs.
//!   * Keystrokes are injected by writing to the PTY master.
//!   * A `vt100` parser consumes the PTY output and reconstructs the rendered
//!     screen — the equivalent of `tmux capture-pane -p`.
//!
//! These tests are Unix-only and spawn the built binary, so they are slower than
//! the unit tests. Run them with:
//!   cargo test --test tui_e2e

#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

const ROWS: u16 = 40;
const COLS: u16 = 160;
/// Rendered scrollback rows: the screen minus the 3-row command bar and the
/// output block's own top and bottom borders.
const CONTENT_ROWS: usize = ROWS as usize - 5;
const READY: Duration = Duration::from_secs(20);
const SETTLE: Duration = Duration::from_secs(10);

/// A PTY pair acting as a virtual serial port. `path` is the slave device path
/// given to `scope`; `master` is the other end of the wire used by the test.
struct VirtualSerial {
    master: File,
    /// Kept open so the pts persists and the test never steals scope's RX bytes.
    _slave: OwnedFd,
    path: PathBuf,
}

impl VirtualSerial {
    fn new() -> Self {
        let pty = nix::pty::openpty(None, None).expect("openpty for virtual serial");
        let path = nix::unistd::ttyname(&pty.slave).expect("ttyname of serial slave");
        VirtualSerial {
            master: File::from(pty.master),
            _slave: pty.slave,
            path,
        }
    }
}

/// A running `scope` instance with its rendered screen observable.
struct Tui {
    _master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    parser: Arc<Mutex<vt100::Parser>>,
    /// Every byte the app wrote to the PTY, in order. `parser` reconstructs the
    /// resulting *screen*; some assertions need the escape sequences themselves
    /// (issue #233: the periodic repaint must never erase the display).
    raw: Arc<Mutex<Vec<u8>>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    serial: VirtualSerial,
    _tmp: tempfile::TempDir,
}

/// Options for [`Tui::start_with`]. Defaults spawn a plain TUI `scope serial`
/// with no tags, config, or pre-installed plugins.
#[derive(Default)]
struct StartOpts<'a> {
    /// Tag file entries (`name`, `value`).
    tags: &'a [(&'a str, &'a str)],
    /// Contents of `config.toml`, or `None` for no config file.
    config_toml: Option<&'a str>,
    /// Launch with the `--headless` global flag.
    headless: bool,
    /// Plugins to pre-install as `(name, lua_source)`: each is written as
    /// `<plugins_dir>/<name>.lua` and listed in a generated `installed.toml`.
    installed_plugins: &'a [(&'a str, &'a str)],
    /// Verbatim `installed.toml` contents, overriding the generated manifest.
    /// Use to seed a malformed manifest; the plugin `.lua` files (if any) still
    /// come from `installed_plugins`.
    raw_manifest: Option<&'a str>,
    /// Open this port instead of the virtual serial port.
    port: Option<&'a str>,
}

impl Tui {
    /// Launch `scope serial` connected to a fresh virtual serial port, with an
    /// optional tag file built from `tags`.
    fn start(tags: &[(&str, &str)]) -> Tui {
        Self::start_with(StartOpts {
            tags,
            ..Default::default()
        })
    }

    /// Launch `scope` under [`StartOpts`]. The config directory is always
    /// isolated to the temp tree (via `HOME`/`XDG_CONFIG_HOME`), so a real user
    /// config can never affect a test; `config_toml` (when set) is written to the
    /// location `dirs::config_dir()` resolves on each platform, and any
    /// pre-installed plugins / manifest are seeded into the plugins directory so
    /// the engine auto-loads them at start-up (issue #36).
    fn start_with(opts: StartOpts) -> Tui {
        let StartOpts {
            tags,
            config_toml,
            headless,
            installed_plugins,
            raw_manifest,
            port,
        } = opts;

        let serial = VirtualSerial::new();
        let tmp = tempfile::tempdir().expect("tempdir");

        let tags_path = tmp.path().join("tags.yml");
        // Always write valid YAML: an empty document deserializes to null and
        // would make TagList::new fail to build a map, so use `{}` when empty.
        let tags_yaml: String = if tags.is_empty() {
            "{}\n".to_string()
        } else {
            tags.iter().map(|(k, v)| format!("{k}: {v}\n")).collect()
        };
        std::fs::write(&tags_path, tags_yaml).expect("write tag file");

        // Config isolation. On Linux `dirs::config_dir()` honors
        // `XDG_CONFIG_HOME`; on macOS it uses `$HOME/Library/Application
        // Support` and ignores XDG. Point both at the temp tree, and (when a
        // config is given) write it to both candidate paths so whichever the
        // platform picks is present.
        let xdg = tmp.path().join("xdg");
        let mac_cfg = tmp.path().join("Library").join("Application Support");
        if let Some(cfg) = config_toml {
            for base in [xdg.join("scope"), mac_cfg.join("scope")] {
                std::fs::create_dir_all(&base).expect("create config dir");
                std::fs::write(base.join("config.toml"), cfg).expect("write config");
            }
        }

        // Pre-install plugins: write each `<name>.lua` into the plugins dir and
        // a manifest (either the verbatim `raw_manifest`, or one generated from
        // the plugin names), under both candidate config roots, so the engine
        // sees them at start-up regardless of platform.
        if !installed_plugins.is_empty() || raw_manifest.is_some() {
            let manifest = raw_manifest.map(str::to_string).unwrap_or_else(|| {
                format!(
                    "plugins = [{}]\n",
                    installed_plugins
                        .iter()
                        .map(|(name, _)| format!("\"{name}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
            for base in [xdg.join("scope"), mac_cfg.join("scope")] {
                let plugins = base.join("plugins");
                std::fs::create_dir_all(&plugins).expect("create plugins dir");
                for (name, source) in installed_plugins {
                    std::fs::write(plugins.join(format!("{name}.lua")), source)
                        .expect("write plugin");
                }
                std::fs::write(plugins.join("installed.toml"), &manifest).expect("write manifest");
            }
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty for app");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_scope"));
        cmd.args(["-t", tags_path.to_str().unwrap()]);
        if headless {
            cmd.arg("--headless"); // global flag, before the subcommand
        }
        cmd.arg("serial");
        cmd.arg(port.unwrap_or(serial.path.to_str().unwrap()));
        cmd.arg("115200");
        cmd.cwd(tmp.path()); // session log + .scope_history land here, cleaned with tmp
        cmd.env("TERM", "xterm-256color");
        cmd.env("HOME", tmp.path());
        cmd.env("XDG_CONFIG_HOME", &xdg);
        // `.scope_history` lives in `dirs::data_dir()`, which on Linux honors
        // `XDG_DATA_HOME` before falling back to `$HOME/.local/share`; pin it
        // so a runner exporting its own can't leak the test history out.
        cmd.env("XDG_DATA_HOME", xdg.join("data"));

        let child = pair.slave.spawn_command(cmd).expect("spawn scope");
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("clone reader");
        let writer = pair.master.take_writer().expect("take writer");
        let parser = Arc::new(Mutex::new(vt100::Parser::new(ROWS, COLS, 0)));
        let raw: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let parser = parser.clone();
            let raw = raw.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    // Record before parsing, so a mark taken after observing the
                    // screen is always at or past the bytes that produced it.
                    raw.lock().unwrap().extend_from_slice(&buf[..n]);
                    parser.lock().unwrap().process(&buf[..n]);
                }
            });
        }

        Tui {
            _master: pair.master,
            writer,
            parser,
            raw,
            child,
            serial,
            _tmp: tmp,
        }
    }

    /// The staged-plugins directory the running app uses (`<config_dir>/scope/
    /// plugins`), resolved to the platform-correct root under the isolated temp
    /// config tree. Used to seed or inspect the install manifest.
    fn plugins_dir(&self) -> PathBuf {
        self.config_dir().join("plugins")
    }

    /// `<config_dir>/scope` under the isolated temp tree (config.toml, the
    /// crash-recovery `backup/`, the plugins).
    fn config_dir(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        let base = self._tmp.path().join("Library").join("Application Support");
        #[cfg(not(target_os = "macos"))]
        let base = self._tmp.path().join("xdg");
        base.join("scope")
    }

    /// `<data_dir>/scope` under the isolated temp tree (`.scope_history`). On
    /// macOS the data and config dirs are the same directory.
    fn data_dir(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        let base = self._tmp.path().join("Library").join("Application Support");
        #[cfg(not(target_os = "macos"))]
        let base = self._tmp.path().join("xdg").join("data");
        base.join("scope")
    }

    /// The currently rendered screen as plain text (like `tmux capture-pane -p`).
    fn screen(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    /// Block until the rendered screen contains `needle`, returning the screen.
    /// Panics (with the last screen) on timeout.
    fn wait_for(&self, needle: &str, timeout: Duration) -> String {
        let start = Instant::now();
        loop {
            let screen = self.screen();
            if screen.contains(needle) {
                return screen;
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for {needle:?}.\n--- screen ---\n{screen}\n--------------"
                );
            }
            thread::sleep(Duration::from_millis(80));
        }
    }

    /// Simulate the terminal emulator clearing its own grid (what Cmd+K does in
    /// Zed): wipe the parser screen directly, as the app receives no event for it.
    /// Returns the (blank) screen captured while holding the lock, so the reader
    /// thread can't refill it before the caller inspects it.
    fn simulate_external_clear(&self) -> String {
        let mut parser = self.parser.lock().unwrap();
        parser.process(b"\x1b[3J\x1b[2J\x1b[H");
        parser.screen().contents()
    }

    /// Damage the grid with *non-blank* content the app knows nothing about (a
    /// stray write to the tty, an emulator artifact). Unlike
    /// [`Tui::simulate_external_clear`], this cannot be healed by merely
    /// invalidating ratatui's diff buffer: the damaged cells are blank in the
    /// app's next frame, so they are only repaired if the periodic repaint really
    /// rewrites *every* cell. Returns the damaged screen, captured while holding
    /// the lock so the reader thread can't repaint it first.
    fn simulate_external_garbage(&self, marker: &str) -> String {
        let mut parser = self.parser.lock().unwrap();
        // Rows the app renders as blank interior (the empty scrollback area),
        // away from the borders and the command bar.
        for row in [10u16, 20, 30] {
            parser.process(format!("\x1b[{row};5H{marker}").as_bytes());
        }
        parser.screen().contents()
    }

    /// How many bytes the app has written to the PTY so far. Use it as a mark to
    /// scope a later [`Tui::raw_since`] read to one window in time.
    fn raw_len(&self) -> usize {
        self.raw.lock().unwrap().len()
    }

    /// The raw bytes the app wrote since `mark` (a previous [`Tui::raw_len`]).
    /// Unlike [`Tui::screen`], escape sequences are preserved, so a test can
    /// assert on what the app *told* the terminal to do, not just the result.
    fn raw_since(&self, mark: usize) -> Vec<u8> {
        self.raw.lock().unwrap()[mark..].to_vec()
    }

    /// Type text into the command bar (raw bytes to the PTY).
    fn type_text(&mut self, text: &str) {
        self.writer
            .write_all(text.as_bytes())
            .expect("write keystrokes");
        self.writer.flush().expect("flush keystrokes");
    }

    /// Press Enter (carriage return, as a terminal sends it).
    fn press_enter(&mut self) {
        self.type_text("\r");
    }

    /// Type `text` on the command bar and send it, which appends one TX line to
    /// the scrollback.
    fn send_line(&mut self, text: &str) {
        self.type_text(text);
        self.press_enter();
    }

    /// Right-click a rendered scrollback row (0-based: row 0 is the first line
    /// of history on screen), which toggles a bookmark on that line. Mouse
    /// reports are SGR (`ESC[<button;col;rowM`), 1-based, and the first history
    /// row sits one line below the block's top border — hence the `+ 2`.
    fn right_click_row(&mut self, row: usize) {
        let y = row + 2;
        self.type_text(&format!("\x1b[<2;3;{y}M"));
        self.type_text(&format!("\x1b[<2;3;{y}m"));
    }

    /// The rendered scrollback rows — what a frozen viewport has to keep
    /// showing verbatim. The left border and the right-most column are trimmed
    /// off: the scrollbar thumb is drawn over the right border and legitimately
    /// moves when the offset slides, so it is not part of the content.
    fn scrollback_rows(&self) -> Vec<String> {
        self.screen()
            .lines()
            .skip(1)
            .take(CONTENT_ROWS)
            .map(|row| {
                row.chars()
                    .skip(1)
                    .take(COLS as usize - 2)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// The output block's title row, which carries the session's byte counter.
    /// It is the only on-screen proof that lines landed while the viewport is
    /// scrolled away from them.
    fn title_row(&self) -> String {
        self.screen().lines().next().unwrap_or_default().to_string()
    }

    /// The search bar's `[n/m]` field as `(current, total)`, 1-based like the
    /// display. `None` while it reads `[--/--]`, i.e. nothing matches.
    fn search_counter(&self) -> Option<(usize, usize)> {
        let row = self
            .screen()
            .lines()
            .find(|row| row.contains("Search Mode"))?
            .to_string();
        let (current, total) = row
            .split(['[', ']'])
            .find(|field| field.contains('/'))?
            .split_once('/')?;

        Some((current.parse().ok()?, total.parse().ok()?))
    }

    /// Block until the search counter satisfies `predicate`, returning it.
    /// Panics (with the last screen) on timeout.
    fn wait_for_counter(
        &self,
        what: &str,
        predicate: impl Fn((usize, usize)) -> bool,
        timeout: Duration,
    ) -> (usize, usize) {
        let start = Instant::now();
        loop {
            if let Some(counter) = self.search_counter()
                && predicate(counter)
            {
                return counter;
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for the search counter to {what}, it reads {:?}.\n--- screen ---\n{}\n--------------",
                    self.search_counter(),
                    self.screen()
                );
            }
            thread::sleep(Duration::from_millis(80));
        }
    }

    /// Block until the title row differs from `before` — i.e. the app has taken
    /// in data that is not visible in the frozen viewport.
    fn wait_for_ingest(&self, before: &str, timeout: Duration) {
        let start = Instant::now();
        while self.title_row() == before {
            if start.elapsed() > timeout {
                panic!(
                    "timed out waiting for the new lines to be ingested.\n--- screen ---\n{}\n--------------",
                    self.screen()
                );
            }
            thread::sleep(Duration::from_millis(80));
        }
    }

    /// Block until the first render by waiting for the baud in the status bar,
    /// which (unlike `Connected at`) also shows for a port that never connects.
    fn wait_until_ready(&self) {
        self.wait_for("115200bps", READY);
    }

    /// [`Self::wait_until_ready`], plus the `Connected at` log, which lands
    /// after the first render, for tests that count the scrollback's lines.
    fn wait_until_settled(&self) {
        self.wait_until_ready();
        self.wait_for("Connected at", READY);
    }

    /// Headless counterpart of [`Self::wait_until_ready`]: press `Ctrl+K` until
    /// the command-bar prompt shows up. Headless draws nothing until then, so
    /// there is no banner to wait for, and a key typed before the app enables
    /// raw mode is just echoed by the PTY (`^K`) and never reaches it — which
    /// is what made the headless tests flaky on a busy CI runner. Resending is
    /// harmless: inside the command bar `Ctrl+K` is an unbound chord and is
    /// swallowed.
    fn open_headless_command_bar(&mut self) {
        let start = Instant::now();
        loop {
            self.type_text("\x0b");
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if self.screen().contains("> ") {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            if start.elapsed() > READY {
                panic!(
                    "headless command bar never opened.\n--- screen ---\n{}\n--------------",
                    self.screen()
                );
            }
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn hex_with_multiple_dollars_sends_correct_bytes() {
    // Regression for issue #178: `$01 $02` must render as `01 02`, not `01 $02`.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();
    tui.type_text("\x10"); // Ctrl+P: switch from the default UTF-8 view to HEX.
    tui.wait_for("HEX", SETTLE);

    tui.type_text("$01 $02");
    tui.press_enter();

    tui.wait_for("01 02 0D 0A", SETTLE);
}

#[test]
fn hex_dollars_no_separator_sends_correct_bytes() {
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();
    tui.type_text("\x10"); // Ctrl+P: switch from the default UTF-8 view to HEX.
    tui.wait_for("HEX", SETTLE);

    tui.type_text("$01$02");
    tui.press_enter();

    tui.wait_for("01 02 0D 0A", SETTLE);
}

#[test]
fn hex_mixed_with_plain_text_renders_correctly() {
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();
    tui.type_text("\x10"); // Ctrl+P: switch from the default UTF-8 view to HEX.
    tui.wait_for("HEX", SETTLE);

    tui.type_text("$01 $02 hello");
    tui.press_enter();

    tui.wait_for("01 02 68 65 6C 6C 6F 0D 0A", SETTLE);
}

#[test]
fn hex_format_from_config_changes_how_bytes_are_shown() {
    // Issue #239: `hex_format` restyles the escaped bytes; `\r\n` keep their
    // own form and plain text is untouched.
    let mut tui = Tui::start_with(StartOpts {
        config_toml: Some("hex_format = \"prefixed_upper\"\n"),
        ..Default::default()
    });
    tui.wait_until_ready();

    tui.type_text("$a5 $a6 hi");
    tui.press_enter();

    let screen = tui.wait_for("0xA50xA6hi\\r\\n", SETTLE);
    assert!(!screen.contains("\\xa5"), "{screen}");
}

#[test]
fn invalid_hex_format_is_a_fatal_config_error() {
    let tui = Tui::start_with(StartOpts {
        // A sample of the style instead of its name: the likely mistake.
        config_toml: Some("hex_format = \"0xAA\"\n"),
        ..Default::default()
    });

    tui.wait_for("unknown variant `0xAA`", SETTLE);
}

#[test]
fn double_dollar_sends_a_literal_dollar() {
    // Regression for issue #215: `$$` is the only way to send a raw `$`, since a
    // lone `$` is eaten as a hex marker (`$5` would be the byte 0x05).
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("cost: $$5");
    tui.press_enter();

    tui.wait_for("cost: $5\\r\\n", SETTLE);
}

#[test]
fn a_frozen_viewport_keeps_its_lines_while_the_buffer_rotates() {
    // Regression for issue #218: scrolling up freezes the view, but the scroll
    // offset is a buffer index, so once the scrollback is full (every new line
    // evicting the oldest and re-indexing the rest) the content used to slide
    // upwards under the frozen viewport — "scrolling doesn't stop the printing".
    let mut tui = Tui::start_with(StartOpts {
        config_toml: Some("capacity = 100\n"),
        ..Default::default()
    });
    tui.wait_until_settled();

    // Fill the scrollback exactly to capacity, so the next line evicts.
    for i in 1..=100 {
        tui.send_line(&format!("L{i:03}"));
    }
    tui.wait_for("L100", SETTLE);

    // Freeze the viewport one page up, well clear of both ends of the history.
    tui.type_text("\x1b[5~"); // PageUp
    tui.wait_for("L034", SETTLE);
    let frozen = tui.scrollback_rows();
    let title = tui.title_row();

    for i in 1..=3 {
        tui.send_line(&format!("NEW{i}"));
    }
    tui.wait_for_ingest(&title, SETTLE);

    assert_eq!(
        tui.scrollback_rows(),
        frozen,
        "the frozen viewport moved while the buffer rotated"
    );

    // And the new lines really are in the history: jumping back to the end
    // (Alt+PageDown) resumes following the newest line.
    tui.type_text("\x1b[6;3~"); // Alt+PageDown = jump_end
    tui.wait_for("NEW3", SETTLE);
}

/// A plugin whose commands only *log*: the long lines of the wrapping tests
/// come from here, not from the wire. Typing (or pasting) KBs through the
/// command bar and out to the virtual port depends on the PTY and on the runner's
/// speed, which is not what these tests are about.
const WRAPPER: &str = r#"local log = require("scope").log
local M = {}

local function line(tag, n)
    local body = {}
    for i = 1, n - #tag - 3 do
        body[i] = tostring((i - 1) % 10)
    end
    return tag .. table.concat(body) .. "END"
end

function M.long(tag, n)
    log.info(line(tag, tonumber(n)))
end

-- `count` lines, every 4th one long.
function M.fill(count)
    for i = 1, tonumber(count) do
        if i % 4 == 0 then
            log.info(line(string.format("W%03d-", i), 400))
        else
            log.info(string.format("L%03d", i))
        end
    end
end

return M
"#;

/// What every log line of [`WRAPPER`] starts with.
const WRAPPER_PREFIX: &str = "[wrapper:long] ";

fn wrapper_tui(config_toml: Option<&'static str>) -> Tui {
    let tui = Tui::start_with(StartOpts {
        config_toml,
        installed_plugins: &[("wrapper", WRAPPER)],
        ..Default::default()
    });
    tui.wait_until_settled();
    tui.wait_for("wrapper", SETTLE);
    tui
}

/// `n` characters that tell the rows apart, as [`WRAPPER`] builds them.
fn long_line(tag: &str, n: usize) -> String {
    let body = (0..n - tag.len() - 3)
        .map(|i| char::from(b'0' + (i % 10) as u8))
        .collect::<String>();
    format!("{tag}{body}END")
}

/// The rendered text of the scrollback rows, with the border, the timestamp and
/// the scrollbar column cut off, so the rows of a wrapped line read back as the
/// line itself.
fn scrollback_text(tui: &Tui) -> Vec<String> {
    tui.scrollback_rows()
        .iter()
        .map(|row| row.chars().skip(13).collect::<String>())
        .collect()
}

/// Waits until a scrollback row starts with `prefix`. `wait_for` would also
/// match the command still sitting in the command bar.
fn wait_for_row(tui: &Tui, prefix: &str) {
    let deadline = Instant::now() + SETTLE;
    while !scrollback_text(tui)
        .iter()
        .any(|row| row.starts_with(prefix))
    {
        assert!(
            Instant::now() < deadline,
            "no row starts with {prefix:?}.\n{}",
            tui.screen()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_long_line_wraps_instead_of_being_cut_at_the_edge() {
    // Issue #275: a line wider than the screen used to be cut at its right
    // edge, with no way to read the rest short of copying it out.
    let mut tui = wrapper_tui(None);

    tui.send_line("!wrapper long wide- 400");
    wait_for_row(&tui, WRAPPER_PREFIX);

    let shown = scrollback_text(&tui)
        .into_iter()
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>();
    assert!(
        shown
            .concat()
            .contains(&format!("{WRAPPER_PREFIX}{}", long_line("wide-", 400))),
        "every character of the line must be on screen, wrapped.\n{}",
        tui.screen()
    );
    assert_eq!(
        shown
            .iter()
            .filter(|row| row.starts_with(WRAPPER_PREFIX))
            .count(),
        1,
        "only the first row starts the line"
    );
}

#[test]
fn a_wrapped_line_moves_by_rows_with_the_mouse_wheel() {
    // The scroll is counted in screen rows, so a line over several rows is
    // crossed row by row: one wheel notch (3 rows) shifts the view by exactly
    // three rows, whether the rows belong to one line or to many.
    let mut tui = wrapper_tui(None);

    // 8 lines of 5 rows each overflow the 35-row pane.
    for i in 0..8 {
        tui.send_line(&format!("!wrapper long n{i}- 700"));
    }
    wait_for_row(&tui, &format!("{WRAPPER_PREFIX}n7-"));
    let bottom = scrollback_text(&tui);

    tui.type_text("\x1b[<64;20;10M"); // wheel up, SGR mouse report
    let up = loop {
        let now = scrollback_text(&tui);
        if now != bottom {
            break now;
        }
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        up[3..],
        bottom[..bottom.len() - 3],
        "one notch up must shift the view down by exactly three rows"
    );

    tui.type_text("\x1b[<65;20;10M"); // wheel down
    let deadline = Instant::now() + SETTLE;
    while scrollback_text(&tui) != bottom {
        assert!(
            Instant::now() < deadline,
            "wheel down must return to the same rows.\n{}",
            tui.screen()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_top_of_a_line_taller_than_the_screen_can_be_reached() {
    // 40 rows of a 35-row pane: the line has to be readable from its start to
    // its end, the viewport starting in the middle of it.
    let mut tui = wrapper_tui(None);

    tui.send_line("!wrapper long tall- 5800");
    // The command typed has no `END`; only the line it logs does.
    tui.wait_for("END", SETTLE);
    assert!(
        !tui.screen().contains("tall-"),
        "the pane follows the bottom, so the start is above the viewport"
    );

    tui.type_text("\x1b[5~\x1b[5~"); // PageUp x2 reaches the start
    tui.wait_for("tall-", SETTLE);
}

#[test]
fn a_frozen_viewport_of_wrapped_lines_keeps_its_rows_while_the_buffer_rotates() {
    // Issue #218 again, with lines of several rows: the viewport slides by
    // buffer lines while it is frozen, and must land on the same rows.
    let mut tui = wrapper_tui(Some("capacity = 100\n"));

    tui.send_line("!wrapper fill 100");
    wait_for_row(&tui, "[wrapper:fill] L099");

    tui.type_text("\x1b[5~"); // PageUp
    tui.type_text("\x1b[5~");
    let title = tui.title_row();
    tui.wait_for_ingest(&title, SETTLE);
    let frozen = tui.scrollback_rows();
    let title = tui.title_row();

    for i in 1..=3 {
        tui.send_line(&format!("!wrapper long NEW{i}- 20"));
    }
    tui.wait_for_ingest(&title, SETTLE);

    assert_eq!(
        tui.scrollback_rows(),
        frozen,
        "the frozen viewport moved while wrapped lines rotated out"
    );

    tui.type_text("\x1b[6;3~"); // Alt+PageDown = jump_end
    wait_for_row(&tui, &format!("{WRAPPER_PREFIX}NEW3-"));
}

/// Injects three lines that do not match the test's search query, but only
/// after a delay — long enough for the test to arm the search and navigate
/// first, so the lines land while the view is frozen on a match.
const LATECOMER: &str = r#"local scope = require("scope")
local M = {}

function M.send()
    scope.sys.sleep_ms(6000)
    for i = 1, 3 do
        scope.serial.send(scope.fmt.to_bytes(string.format("NEW%d", i)))
    end
end

return M
"#;

#[test]
fn a_search_hit_stays_put_while_the_buffer_rotates_under_it() {
    // The search half of issue #218: jumping to a match freezes the view on it,
    // and the hit list is re-scanned whenever new lines land. Re-scanning used
    // to re-arm the query, which reset the position to the first hit and
    // re-centred the viewport on it — so under a live stream the freeze was
    // undone on every batch and the match keys could not advance at all.
    let mut tui = Tui::start_with(StartOpts {
        config_toml: Some("capacity = 100\n"),
        installed_plugins: &[("latecomer", LATECOMER)],
        ..Default::default()
    });
    tui.wait_until_settled();
    tui.wait_for("latecomer", SETTLE);

    // Fill the scrollback to capacity: the start-up logs are pushed out, so the
    // history is exactly L001..L100 and the next line evicts L001.
    for i in 1..=100 {
        tui.send_line(&format!("L{i:03}"));
    }
    tui.wait_for("L100", SETTLE);

    // Arm the delayed injection, then search while it sleeps.
    tui.send_line("!latecomer send");

    tui.type_text("\x06"); // Ctrl+F
    tui.type_text("L0"); // matches L001..L099, so every line that gets evicted
    tui.wait_for_counter("find the matches", |(_, total)| total == 99, SETTLE);

    // Walk down to the 50th match, freezing the view centred on it — halfway
    // down the history, clear of the offset-0 floor where the lines on screen
    // are the ones being evicted and the content has to move.
    tui.type_text(&"\x1b[B".repeat(49)); // Down
    tui.wait_for_counter("reach the 50th match", |(current, _)| current == 50, SETTLE);
    let frozen = tui.scrollback_rows();

    // The three injected lines evict L001..L003, dropping three matches from
    // above the one the user is on. The hit itself must not move: it is simply
    // three places closer to the top of the history now.
    let (current, _) = tui.wait_for_counter(
        "shed the evicted matches",
        |(_, total)| total == 96,
        Duration::from_secs(30),
    );

    assert_eq!(
        current, 47,
        "the search jumped to another match while the buffer rotated"
    );
    assert_eq!(
        tui.scrollback_rows(),
        frozen,
        "the view frozen on a match moved while the buffer rotated"
    );
}

#[test]
fn a_filter_change_keeps_the_bookmarks() {
    // Changing the filter re-derives the displayed buffer from the full history,
    // re-indexing every line. That went through `Screen::clear`, which took the
    // bookmarks with it — but a bookmark pins to a stable line id, so
    // re-indexing cannot invalidate it and it is documented to survive a filter
    // change (one hidden by a filter comes back with its line).
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    // More history than fits on screen, so a bookmark at the top is out of
    // sight once the rebuild re-anchors the viewport to the bottom.
    for i in 1..=60 {
        tui.send_line(&format!("L{i:03}"));
    }
    tui.wait_for("L060", SETTLE);

    tui.type_text("\x1b[5;3~"); // Alt+PageUp: jump to the start of the history
    tui.wait_for("L001", SETTLE);
    tui.right_click_row(0); // bookmark the oldest line

    tui.send_line("!filter .");
    tui.wait_for("Showing only received messages", SETTLE);
    assert!(
        !tui.screen().contains("L001"),
        "the rebuild should have re-anchored the viewport to the bottom"
    );

    // `Tab` jumps to the next bookmark, which can only bring the line back if
    // the bookmark outlived the rebuild.
    tui.type_text("\t");
    tui.wait_for("L001", SETTLE);
}

#[test]
fn adjacent_tags_both_resolve() {
    // Regression for the tag half of issue #178: `@tag1@tag2` must resolve both.
    let mut tui = Tui::start(&[("tag1", "hello"), ("tag2", "world")]);
    tui.wait_until_ready();

    tui.type_text("@tag1@tag2");
    tui.press_enter();

    tui.wait_for("helloworld\\r\\n", SETTLE);
}

#[test]
fn tag_autocomplete_lists_only_matching_tags() {
    let mut tui = Tui::start(&[("tag1", "hello"), ("tag2", "world"), ("temperature", "25")]);
    tui.wait_until_ready();

    tui.type_text("@ta");

    let screen = tui.wait_for("@tag1", SETTLE);
    assert!(
        screen.contains("@tag2"),
        "expected @tag2 in popup.\n{screen}"
    );
    assert!(
        !screen.contains("temperature"),
        "non-matching tag should be filtered out.\n{screen}"
    );
}

#[test]
fn regex_search_toggles_with_ctrl_e_and_matches_each_line() {
    // Issue #209: Ctrl+E toggles regex mode in search. As a literal string
    // `err \d+` matches nothing; as a regex it matches the digit run on each
    // injected line.
    //
    // The pattern is anchored to `err ` on purpose: on Linux the PTY serial
    // port connects and adds a "Connected at .../dev/pts/N with 115200bps" log
    // line whose digits a bare `\d+` would also match (4 hits, not 2), while on
    // macOS the port never connects (2 hits). Requiring `err ` excludes that
    // connection line, so the match count is a deterministic 2 on both.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    // Two TX lines with digit runs give the regex something to match.
    tui.type_text("err 12");
    tui.press_enter();
    tui.wait_for("err 12\\r\\n", SETTLE);
    tui.type_text("err 345");
    tui.press_enter();
    tui.wait_for("err 345\\r\\n", SETTLE);

    // Enter search mode (Ctrl+F = 0x06) and type the pattern.
    tui.type_text("\x06");
    tui.type_text("err \\d+");
    // Wait until the pattern shows in the search bar (keystrokes landed). Regex
    // is off by default, so the literal `err \d+` matches nothing.
    let plain = tui.wait_for("err \\d+", SETTLE);
    assert!(
        plain.contains("[  ]"),
        "regex should start disabled ([  ]).\n{plain}"
    );
    assert!(
        plain.contains("[--/--]"),
        "literal `err \\d+` should match nothing.\n{plain}"
    );

    // Toggle regex on (Ctrl+E = 0x05): the two `err <digits>` lines now match.
    tui.type_text("\x05");
    let regex = tui.wait_for("[1/2]", SETTLE);
    assert!(
        regex.contains("[.*]"),
        "regex box should read [.*] once enabled.\n{regex}"
    );
}

#[test]
fn tag_autocomplete_down_arrow_then_tab_completes_selected_tag() {
    // Issue #177: the arrows move the highlight inside the pop-up and Tab
    // completes the *selected* entry, not just the first one. With the list
    // sorted [tag1, tag2], one Down selects tag2, so Tab must yield "@tag2"
    // (which resolves to tag2's value on Enter), never "@tag1".
    let mut tui = Tui::start(&[("tag1", "hello"), ("tag2", "world")]);
    tui.wait_until_ready();

    tui.type_text("@ta");
    tui.wait_for("@tag2", SETTLE);

    tui.type_text("\x1b[B"); // Down arrow: highlight tag2
    tui.type_text("\t"); // Tab: complete the highlighted entry
    tui.press_enter();

    tui.wait_for("world\\r\\n", SETTLE);
}

#[test]
fn bracketed_paste_inserts_into_command_bar() {
    // A terminal delivers a paste wrapped in the bracketed-paste markers
    // (ESC[200~ ... ESC[201~). It must land in the command bar and be sendable.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("\x1b[200~hello world\x1b[201~");
    tui.press_enter();

    tui.wait_for("hello world\\r\\n", SETTLE);
}

#[test]
fn bracketed_paste_strips_control_chars() {
    // A multi-line paste must not inject newlines into the single-line command
    // bar or submit on its own: the control chars are dropped, so "ab\ncd"
    // becomes "abcd" and is only sent on the explicit Enter.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("\x1b[200~ab\ncd\x1b[201~");
    tui.press_enter();

    tui.wait_for("abcd\\r\\n", SETTLE);
}

#[test]
fn screen_recovers_after_external_clear() {
    // Regression for issue #166: an external terminal clear (e.g. Cmd+K in Zed's
    // terminal) wipes the grid without notifying the app, leaving ratatui's diff
    // buffer stale so only changed cells repaint. The periodic full repaint must
    // restore the screen on its own.
    let tui = Tui::start(&[]);
    tui.wait_until_ready();

    let blanked = tui.simulate_external_clear();
    assert!(
        !blanked.contains("115200bps"),
        "screen should be blank right after the external clear.\n{blanked}"
    );

    // The periodic full repaint should redraw the whole status bar within a few
    // seconds (the period is 3s) without any input from the app's user.
    tui.wait_for("115200bps", Duration::from_secs(10));
}

#[test]
fn periodic_repaint_never_erases_the_display() {
    // Regression for issue #233 ("TUI is blinking"). The periodic full repaint
    // added for #166 must NOT go through `Terminal::clear()`: that reaches
    // `CrosstermBackend::clear_region`, which uses crossterm's `execute!` and so
    // flushes ESC[2J on a write of its own, leaving the screen blank for a couple
    // of milliseconds before the repaint bytes arrive — a 1Hz blink on emulators
    // that present per read. The repaint must invalidate the diff buffer and
    // rewrite every cell instead, emitting no erase at all.
    //
    // Only display erases are checked (not ESC[K): a genuine resize legitimately
    // clears inside ratatui's `Terminal::resize`, so this test never resizes.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    // Let the first frames and any start-up logs drain, so the measured window
    // holds nothing but idle repaints.
    thread::sleep(Duration::from_millis(500));
    let mark = tui.raw_len();

    // Idle across several repaint periods (the period is 3s), touching nothing:
    // no keystrokes, no wire traffic, no resize.
    thread::sleep(Duration::from_secs(7));
    let idle = tui.raw_since(mark);

    for (seq, name) in [
        (&b"\x1b[2J"[..], "ESC[2J (erase whole display)"),
        (&b"\x1b[3J"[..], "ESC[3J (erase scrollback)"),
        (&b"\x1b[1J"[..], "ESC[1J (erase to cursor)"),
        (&b"\x1b[0J"[..], "ESC[0J (erase from cursor)"),
        (&b"\x1b[J"[..], "ESC[J (erase from cursor)"),
    ] {
        let hits = count_bytes(&idle, seq);
        assert_eq!(
            hits,
            0,
            "idle TUI emitted {name} {hits}x in a 7s quiet window: the #233 blink \
             is back. The forced repaint must rewrite every cell instead of \
             clearing the terminal.\n--- first 600 chars of {} captured bytes ---\n{}",
            idle.len(),
            String::from_utf8_lossy(&idle)
                .replace('\x1b', "<ESC>")
                .chars()
                .take(600)
                .collect::<String>(),
        );
    }

    // Guard against a vacuous pass: a dead or wedged app emits no erases either.
    tui.type_text("still alive");
    tui.press_enter();
    tui.wait_for("still alive", SETTLE);
}

#[test]
fn periodic_repaint_overwrites_external_garbage() {
    // Companion to `screen_recovers_after_external_clear` (#166), which passes
    // even for a repaint that only rewrites non-blank cells. Damage the grid with
    // content the app cannot see, on cells that are blank in its next frame:
    // resetting ratatui's diff buffer is not enough there (a blank cell equals a
    // reset one, so the diff skips it and the garbage would stay on screen
    // forever) — the repaint must write every cell, blanks included.
    const GARBAGE: &str = "ZZ_EXTERNAL_GARBAGE_ZZ";

    let tui = Tui::start(&[]);
    tui.wait_until_ready();

    let dirty = tui.simulate_external_garbage(GARBAGE);
    assert!(
        dirty.contains(GARBAGE),
        "the injected garbage should be on screen to start with.\n{dirty}"
    );

    // A few repaint periods (the period is 3s) must scrub it, without any input.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let screen = tui.screen();
        if !screen.contains(GARBAGE) {
            assert!(
                screen.contains("115200bps"),
                "the repaint scrubbed the garbage but lost the real frame.\n{screen}"
            );
            break;
        }
        if Instant::now() > deadline {
            panic!(
                "external garbage survived the periodic full repaint: the repaint \
                 is not rewriting blank cells.\n--- screen ---\n{screen}\n--------------"
            );
        }
        thread::sleep(Duration::from_millis(80));
    }
}

/// Count occurrences of the byte substring `needle` in `haystack`.
fn count_bytes(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

#[test]
fn scrollbar_appears_only_when_buffer_overflows_viewport() {
    // Issue #134: a vertical scrollbar indicates scroll position. It must stay
    // hidden while the content fits and appear once the buffer overflows the
    // viewport. The ▲/▼ arrow heads are unique to the scrollbar on screen.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("first line");
    tui.press_enter();
    let screen = tui.wait_for("first line", SETTLE);
    assert!(
        !screen.contains('▲') && !screen.contains('▼'),
        "scrollbar must be hidden while content fits.\n{screen}"
    );

    // Overflow the viewport: ROWS lines always exceed the visible height, which
    // is ROWS minus the command bar and borders.
    for i in 1..=ROWS {
        tui.type_text(&format!("filler {i}"));
        tui.press_enter();
    }
    let screen = tui.wait_for(&format!("filler {ROWS}"), SETTLE);
    assert!(
        screen.contains('▲') && screen.contains('▼'),
        "scrollbar arrows must appear once content overflows.\n{screen}"
    );
}

#[test]
fn scrollbar_thumb_reaches_both_ends() {
    // Issue #134: the thumb must span the whole track, not stop partway. At the
    // bottom (auto-scroll) the thumb's last cell sits just above the ▼ arrow; at
    // the top its first cell sits just below ▲. The rightmost column of each
    // scrollbar row holds an arrow (▲/▼), the thumb (█) or the track, so we can
    // read the glyphs straight off the end of each rendered line.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    for i in 1..=ROWS {
        tui.type_text(&format!("row {i}"));
        tui.press_enter();
    }

    let rows_ending_with = |screen: &str, glyph: char| -> Vec<usize> {
        screen
            .lines()
            .enumerate()
            .filter(|(_, line)| line.ends_with(glyph))
            .map(|(i, _)| i)
            .collect()
    };

    // Auto-scroll pins us to the bottom: the thumb reaches the bottom of the track.
    let bottom = tui.wait_for(&format!("row {ROWS}\\r\\n"), SETTLE);
    assert!(
        !bottom.contains("row 1\\r\\n"),
        "oldest line should be off-screen at the bottom.\n{bottom}"
    );
    let down_arrow = rows_ending_with(&bottom, '▼');
    let thumb = rows_ending_with(&bottom, '█');
    let (Some(&arrow), Some(&last_thumb)) = (down_arrow.first(), thumb.last()) else {
        panic!("expected a thumb and a ▼ arrow at the bottom.\n{bottom}");
    };
    assert_eq!(
        last_thumb,
        arrow - 1,
        "thumb must reach the bottom of the track (just above ▼).\n{bottom}"
    );

    // PageUp scrolls a full page to the top: the thumb reaches the top of the track.
    tui.type_text("\x1b[5~");
    let top = tui.wait_for("row 1\\r\\n", SETTLE);
    let up_arrow = rows_ending_with(&top, '▲');
    let thumb = rows_ending_with(&top, '█');
    let (Some(&arrow), Some(&first_thumb)) = (up_arrow.first(), thumb.first()) else {
        panic!("expected a thumb and a ▲ arrow at the top.\n{top}");
    };
    assert_eq!(
        first_thumb,
        arrow + 1,
        "thumb must reach the top of the track (just below ▲).\n{top}"
    );
}

#[test]
fn received_bytes_are_displayed() {
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.serial
        .master
        .write_all(b"ping\r\n")
        .expect("write to wire");
    tui.serial.master.flush().expect("flush wire");

    tui.wait_for("ping", SETTLE);
}

#[test]
fn ctrl_h_toggles_special_character_visibility() {
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();
    tui.type_text("\x10\x10"); // Ctrl+P twice: use ASCII mode for escape assertions.
    tui.wait_for("ASCII", SETTLE);

    tui.serial
        .master
        .write_all(b"shown\x00hidden\r\n")
        .expect("write control characters to wire");
    tui.serial.master.flush().expect("flush wire");

    let visible = tui.wait_for("shown\\x00hidden\\r\\n", SETTLE);
    assert!(visible.contains(r"[\x]"), "{visible}");

    // Ctrl+H is decoded as 0x08 by the terminal input path.
    tui.type_text("\x08");
    let hidden = tui.wait_for("shownhidden", SETTLE);
    assert!(!hidden.contains("\\x00"), "{hidden}");
    assert!(!hidden.contains("\\r\\n"), "{hidden}");
    assert!(hidden.contains("[--]"), "{hidden}");

    tui.type_text("\x08");
    let visible_again = tui.wait_for("shown\\x00hidden\\r\\n", SETTLE);
    assert!(visible_again.contains(r"[\x]"), "{visible_again}");
}

#[test]
fn custom_shortcut_from_config_remaps_action() {
    // Issue #211: a `[shortcuts]` override both moves an action to a new key and
    // disables the built-in one. Move `record` from Ctrl+R to Ctrl+T.
    let mut tui = Tui::start_with(StartOpts {
        config_toml: Some("[shortcuts]\nrecord = \"Ctrl+T\"\n"),
        ..Default::default()
    });
    tui.wait_until_ready();

    // The old key is now unbound: Ctrl+R (0x12) must NOT start a recording. Use
    // a sent-text sentinel as an ordering barrier — the single input pipeline
    // guarantees Ctrl+R was processed by the time the sentinel is rendered.
    tui.type_text("\x12"); // Ctrl+R
    tui.type_text("probe");
    tui.press_enter();
    let screen = tui.wait_for("probe", SETTLE);
    assert!(
        !screen.contains("Recording content on"),
        "Ctrl+R must be unbound after remapping record to Ctrl+T.\n{screen}"
    );

    // The new key works: Ctrl+T (0x14) starts a recording.
    tui.type_text("\x14"); // Ctrl+T
    tui.wait_for("Recording content on", SETTLE);
}

/// Send one line, then report whether the command history and the
/// crash-recovery backup reached the disk within `grace` (issue #247).
fn autosaved_files(config_toml: Option<&'static str>, grace: Duration) -> (bool, bool) {
    let mut tui = Tui::start_with(StartOpts {
        config_toml,
        ..Default::default()
    });
    tui.wait_until_ready();

    tui.send_line("probe");
    tui.wait_for("probe", SETTLE);

    let history = tui.data_dir().join(".scope_history");
    let backup = tui.config_dir().join("backup");
    let has_backup = || {
        std::fs::read_dir(&backup).is_ok_and(|mut entries| {
            entries.any(|e| e.is_ok_and(|e| e.path().extension().is_some_and(|x| x == "bkp")))
        })
    };

    // The history is appended synchronously on Enter, but the backup is
    // written by its own worker thread, so give both the same grace period.
    let start = Instant::now();
    while start.elapsed() < grace && !(history.exists() && has_backup()) {
        thread::sleep(Duration::from_millis(50));
    }

    (history.exists(), has_backup())
}

#[test]
fn history_and_backup_are_autosaved_by_default() {
    // Control for the test below: proves the paths it checks are the ones the
    // app writes, so an absence there really means "not saved".
    assert_eq!(autosaved_files(None, SETTLE), (true, true));
}

#[test]
fn history_table_disables_autosave() {
    // A negative can only be observed by waiting; the control above shows the
    // backup lands well within this when it is enabled.
    let config = "[history]\nsave_commands = false\nsave_backup = false\n";
    assert_eq!(
        autosaved_files(Some(config), Duration::from_secs(2)),
        (false, false)
    );
}

#[test]
fn headless_ctrl_f_is_swallowed_in_command_bar() {
    // `search_toggle` (Ctrl+F) must be a no-op in headless mode: it must neither
    // flip into a Search mode the headless bridge cannot render, nor leave a
    // literal 'f' in the command bar. Enter the command bar with Ctrl+K, press
    // Ctrl+F, then type a sentinel 'Z'. The blinking prompt mirrors the command
    // line as `> <text>`, so a correct swallow shows `> Z`; a leaked 'f' would
    // show `> fZ` (and `> Z` would never appear).
    let mut tui = Tui::start_with(StartOpts {
        headless: true,
        ..Default::default()
    });

    tui.open_headless_command_bar(); // Ctrl+K
    tui.type_text("\x06"); // Ctrl+F -> must be swallowed
    tui.type_text("Z"); // sentinel

    let screen = tui.wait_for("> Z", SETTLE);
    assert!(
        !screen.contains("fZ"),
        "Ctrl+F must not be typed into the headless command bar.\n{screen}"
    );
}

#[test]
fn plugin_install_persists_to_manifest() {
    // Issue #36: `!plugin install <file>` loads the plugin and records it in the
    // manifest so future sessions auto-load it. Install a trivial plugin from an
    // absolute path (independent of the app's cwd), then assert the success log
    // and that `installed.toml` now lists it.
    let plugin_home = tempfile::tempdir().expect("plugin tempdir");
    let plugin_path = plugin_home.path().join("e2e_installed.lua");
    std::fs::write(&plugin_path, "local M = {}\nreturn M\n").expect("write plugin");

    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text(&format!(
        "!plugin install {}",
        plugin_path.to_str().unwrap()
    ));
    tui.press_enter();

    tui.wait_for("installed", SETTLE);

    let manifest = std::fs::read_to_string(tui.plugins_dir().join("installed.toml"))
        .expect("manifest written after install");
    assert!(
        manifest.contains("e2e_installed"),
        "manifest must list the installed plugin.\n{manifest}"
    );
}

#[test]
fn installed_plugin_autoloads_at_startup() {
    // A plugin recorded in the manifest is auto-loaded at start-up (the whole
    // point of install): no `!plugin load` is typed, yet the load log appears.
    let tui = Tui::start_with(StartOpts {
        installed_plugins: &[("autoloaded_plugin", "local M = {}\nreturn M\n")],
        ..Default::default()
    });

    tui.wait_for("autoloaded_plugin", SETTLE);
}

/// Logs every line and byte-count the new receive hooks see (issue #250), with
/// the terminator stripped so the log reads the same in the TUI (which shows
/// `\r\n` escaped) and in headless (which prints it raw).
const RECV_HOOKS_PLUGIN: &str = r#"local log = require("scope").log
local fmt = require("scope").fmt
local M = { bytes = 0 }
function M.on_serial_recv_line(line)
  log.info("LINE[" .. fmt.to_str(line):gsub("[\r\n]", "") .. "]")
end
function M.on_serial_recv_byte(byte)
  M.bytes = M.bytes + 1
  if byte == 10 then
    log.info("BYTES=" .. M.bytes)
  end
end
return M
"#;

/// Issue #250: the receive hooks get the same data in the TUI and in headless,
/// although the interface frames RX into lines only in the TUI. The line is
/// written in two halves with a pause longer than the TUI's 1s idle flush, so
/// the TUI publishes `hel` on its own first — the line hook must still see one
/// `hello`, and the byte hook all seven bytes.
fn recv_hooks_see_the_same_stream(headless: bool) {
    let mut tui = Tui::start_with(StartOpts {
        headless,
        installed_plugins: &[("recv_hooks", RECV_HOOKS_PLUGIN)],
        ..Default::default()
    });
    tui.wait_for("115200bps", READY);
    tui.wait_for("recv_hooks", SETTLE);

    tui.serial.master.write_all(b"hel").expect("write to wire");
    tui.serial.master.flush().expect("flush wire");
    thread::sleep(Duration::from_millis(1_500));
    tui.serial
        .master
        .write_all(b"lo\r\n")
        .expect("write to wire");
    tui.serial.master.flush().expect("flush wire");

    let screen = tui.wait_for("LINE[hello]", SETTLE);
    assert!(
        !screen.contains("LINE[hel]"),
        "a partial line must not reach the line hook.\n{screen}"
    );
    tui.wait_for("BYTES=7", SETTLE);
}

#[test]
fn recv_hooks_in_the_tui() {
    recv_hooks_see_the_same_stream(false);
}

#[test]
fn recv_hooks_in_headless() {
    recv_hooks_see_the_same_stream(true);
}

#[test]
fn legacy_recv_hook_warns_on_load() {
    // Issue #250: `on_serial_recv` still loads, but says what to use instead.
    let tui = Tui::start_with(StartOpts {
        installed_plugins: &[(
            "legacy_recv",
            "local M = {}\nfunction M.on_serial_recv(msg) end\nreturn M\n",
        )],
        ..Default::default()
    });

    tui.wait_for("on_serial_recv is deprecated", SETTLE);
}

#[test]
fn plugin_install_failure_does_not_persist() {
    // Safety invariant: a plugin that fails to load must NOT be recorded in the
    // manifest (else every future session would try to auto-load a broken
    // plugin). Install a path that doesn't exist and assert the error is logged
    // and the manifest never gains the name.
    let plugin_home = tempfile::tempdir().expect("plugin tempdir");
    let ghost = plugin_home.path().join("ghost_plugin.lua"); // deliberately not created

    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text(&format!("!plugin install {}", ghost.to_str().unwrap()));
    tui.press_enter();

    tui.wait_for("ghost_plugin.lua\" not found", SETTLE);

    let recorded =
        std::fs::read_to_string(tui.plugins_dir().join("installed.toml")).unwrap_or_default();
    assert!(
        !recorded.contains("ghost_plugin"),
        "a failed install must not persist to the manifest.\n{recorded}"
    );
}

#[test]
fn malformed_manifest_at_startup_is_non_fatal() {
    // A corrupt manifest must be logged and skipped, never abort start-up (it is
    // program-managed state, not the user's config.toml). The app must still
    // become interactive; the parse error being logged proves the engine handled
    // it gracefully (rather than the process aborting or the engine dying mute).
    let tui = Tui::start_with(StartOpts {
        raw_manifest: Some("plugins = not_a_list\n"),
        ..Default::default()
    });

    tui.wait_until_ready();
    tui.wait_for("Cannot parse plugin manifest", SETTLE);
}

#[test]
fn plugin_list_shows_installed_set() {
    // `!plugin list` reports the empty set and, after an install, the names.
    let plugin_home = tempfile::tempdir().expect("plugin tempdir");
    let plugin_path = plugin_home.path().join("listed_plugin.lua");
    std::fs::write(&plugin_path, "local M = {}\nreturn M\n").expect("write plugin");

    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("!plugin list");
    tui.press_enter();
    tui.wait_for("No plugins installed", SETTLE);

    tui.type_text(&format!(
        "!plugin install {}",
        plugin_path.to_str().unwrap()
    ));
    tui.press_enter();
    tui.wait_for("installed", SETTLE);

    tui.type_text("!plugin list");
    tui.press_enter();
    // The "Installed plugins:" prefix only comes from the list command's
    // non-empty branch (the name alone is already on screen from the install).
    tui.wait_for("Installed plugins:", SETTLE);
}

#[test]
fn help_lists_the_commands_and_a_plugin_s_commands() {
    // Issue #276: `!help` used to answer "Insufficient arguments".
    let plugin_home = tempfile::tempdir().expect("plugin tempdir");
    let plugin_path = plugin_home.path().join("helped.lua");
    std::fs::write(
        &plugin_path,
        "local M = {}\nfunction M.reboot() end\nfunction M.on_load() end\nM.help = { reboot = 'Reboot it' }\nreturn M\n",
    )
    .expect("write plugin");

    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("!help");
    tui.press_enter();
    tui.wait_for("Commands (type them", SETTLE);
    tui.wait_for("Stream a file", SETTLE);

    tui.type_text("!plugin --help");
    tui.press_enter();
    tui.wait_for("!plugin uninstall <name>", SETTLE);

    tui.type_text(&format!("!plugin load {}", plugin_path.to_str().unwrap()));
    tui.press_enter();
    tui.wait_for("loaded", SETTLE);

    tui.type_text("!help helped");
    tui.press_enter();
    tui.wait_for("!helped reboot: Reboot it", SETTLE);
}

#[test]
fn a_wrong_command_says_what_is_wrong_and_points_at_help() {
    // Every command-bar error is "<what is wrong> (see !<cmd> --help)".
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("!log");
    tui.press_enter();
    tui.wait_for("(see !log --help)", SETTLE);

    tui.type_text("!serial foo");
    tui.press_enter();
    tui.wait_for("Unknown subcommand \"foo\" (see !serial --help)", SETTLE);

    tui.type_text("!fliter x");
    tui.press_enter();
    tui.wait_for("did you mean !filter?", SETTLE);
}

#[test]
fn plugin_install_rejects_reserved_name() {
    // `scope`/`shell` are the bundled stdlib names; installing one must error and
    // not be persisted.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("!plugin install scope");
    tui.press_enter();
    tui.wait_for("reserved plugin name", SETTLE);

    let recorded =
        std::fs::read_to_string(tui.plugins_dir().join("installed.toml")).unwrap_or_default();
    assert!(
        !recorded.contains("scope"),
        "a reserved name must not be installed.\n{recorded}"
    );
}

#[test]
fn plugin_uninstall_removes_from_manifest_and_deletes_file() {
    // Issue #37: `!plugin uninstall <name>` drops the plugin from the manifest
    // (so it no longer auto-loads) and deletes its staged copy. Pre-install one,
    // uninstall it, and assert both are gone.
    let tui = {
        let mut tui = Tui::start_with(StartOpts {
            installed_plugins: &[("uninst_plugin", "local M = {}\nreturn M\n")],
            ..Default::default()
        });
        tui.wait_until_ready();

        tui.type_text("!plugin uninstall uninst_plugin");
        tui.press_enter();
        tui.wait_for("uninstalled", SETTLE);
        tui
    };

    let manifest =
        std::fs::read_to_string(tui.plugins_dir().join("installed.toml")).unwrap_or_default();
    assert!(
        !manifest.contains("uninst_plugin"),
        "manifest must no longer list the uninstalled plugin.\n{manifest}"
    );
    assert!(
        !tui.plugins_dir().join("uninst_plugin.lua").exists(),
        "the staged plugin file must be deleted on uninstall"
    );
}

#[test]
fn plugin_uninstall_of_not_installed_reports_error() {
    // Uninstalling something that was never installed is a clear error, not a
    // silent no-op.
    let mut tui = Tui::start(&[]);
    tui.wait_until_ready();

    tui.type_text("!plugin uninstall ghost");
    tui.press_enter();
    tui.wait_for("is not installed", SETTLE);
}

#[test]
fn uninstall_never_deletes_bundled_stdlib() {
    // Defense-in-depth: a hand-corrupted manifest that lists a reserved stdlib
    // name must never cause its file to be deleted. Seed a real plugin (so the
    // stdlib is provisioned at start-up) alongside a bogus `scope` manifest
    // entry, then uninstall `scope`: the manifest entry is cleaned but the
    // bundled `scope.lua` survives.
    let tui = {
        let mut tui = Tui::start_with(StartOpts {
            installed_plugins: &[("realplug", "local M = {}\nreturn M\n")],
            raw_manifest: Some("plugins = [\"realplug\", \"scope\"]\n"),
            ..Default::default()
        });
        tui.wait_until_ready();
        tui.wait_for("realplug", SETTLE); // real plugin auto-loaded -> stdlib staged

        tui.type_text("!plugin uninstall scope");
        tui.press_enter();
        tui.wait_for("uninstalled", SETTLE);
        tui
    };

    assert!(
        tui.plugins_dir().join("scope.lua").exists(),
        "uninstall must never delete the bundled scope.lua"
    );
    let manifest =
        std::fs::read_to_string(tui.plugins_dir().join("installed.toml")).unwrap_or_default();
    assert!(
        !manifest.contains("scope"),
        "the bogus scope entry should be cleaned from the manifest.\n{manifest}"
    );
    assert!(
        manifest.contains("realplug"),
        "a legitimately-installed plugin must stay installed.\n{manifest}"
    );
}

#[test]
fn a_message_sent_while_disconnected_is_dropped_with_one_warning() {
    let mut tui = Tui::start_with(StartOpts {
        port: Some("/nonexistent/scope-251-port"),
        ..Default::default()
    });
    tui.wait_until_ready();

    tui.send_line("AT+CFUN=0");
    tui.wait_for(
        "Not connected: messages are dropped",
        Duration::from_secs(10),
    );

    let title = tui.title_row();
    tui.send_line("AT+CFUN=1");
    tui.wait_for_ingest(&title, SETTLE);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        tui.screen().matches("Not connected").count(),
        1,
        "{}",
        tui.screen()
    );
}

/// Runs `scope --headless --plugin <suite.lua> --test <args> serial` as a CI
/// job would: no terminal at all, stdin empty and stdout a pipe. Returns the
/// exit code and stdout.
fn run_ci_suite(plugin: &str, test: &str) -> (Option<i32>, String) {
    run_ci(&[("ci", plugin)], test, &[])
}

/// [`run_ci_suite`] with every plugin of `plugins` (`name`, `lua_source`)
/// loaded, and `serial_args` after `serial`.
fn run_ci(plugins: &[(&str, &str)], test: &str, serial_args: &[&str]) -> (Option<i32>, String) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let tmp = tempfile::tempdir().expect("tempdir");
    let xdg = tmp.path().join("xdg");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_scope"));
    cmd.arg("--headless");
    for (name, source) in plugins {
        let path = tmp.path().join(format!("{name}.lua"));
        std::fs::write(&path, source).expect("write plugin");
        cmd.arg("--plugin").arg(path);
    }
    cmd.args(["--test", test, "serial"])
        .args(serial_args)
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", &xdg)
        .env("XDG_DATA_HOME", xdg.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A new session has no controlling terminal, so scope cannot fall back
    // to /dev/tty for its keyboard, as on a CI runner.
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(std::io::Error::from)
        });
    }

    let child = cmd.spawn().expect("spawn scope");
    let (done, output) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    let output = output
        .recv_timeout(Duration::from_secs(30))
        .expect("scope did not exit after its --test suite")
        .expect("wait for scope");

    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

const CI_SUITE: &str = r#"
local test = require("scope").test
local M = {}
function M.test_pass() test.assert(true) end
function M.test_maybe() test.assert(MAYBE) end
return M
"#;

#[test]
fn a_test_run_from_the_command_line_exits_with_the_suite_result() {
    let (code, stdout) = run_ci_suite(&CI_SUITE.replace("MAYBE", "true"), "ci");
    assert_eq!(code, Some(0), "{stdout}");
    assert!(stdout.contains("[ci:test] [2/2] maybe: pass"), "{stdout}");
    assert!(
        stdout.contains("Test suite: 2 passed, 0 failed, 0 skipped"),
        "{stdout}"
    );
    assert!(
        !stdout.contains('\x1b'),
        "ANSI escapes in a pipe: {stdout:?}"
    );

    let (code, stdout) = run_ci_suite(&CI_SUITE.replace("MAYBE", "false"), "ci");
    assert_eq!(code, Some(3), "{stdout}");
    assert!(
        stdout.contains("Test suite: 1 passed, 1 failed, 0 skipped"),
        "{stdout}"
    );
}

#[test]
fn the_example_suite_passes_against_the_simulated_modem() {
    let (code, stdout) = run_ci(
        &[
            ("modem_sim", include_str!("../plugins/modem_sim.lua")),
            ("auto_test", include_str!("../plugins/auto_test.lua")),
        ],
        "auto_test",
        &["sim", "115200"],
    );

    assert_eq!(code, Some(0), "{stdout}");
    assert!(
        stdout.contains("Connected at \"sim\" with 115200bps"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Test suite: 5 passed, 0 failed, 0 skipped"),
        "{stdout}"
    );
}

const SIM_ECHO: &str = r#"
local scope = require("scope")
local M = { config = { recv_as_string = true } }
function M.on_sim_recv(data)
    scope.sim.send("device got " .. data:gsub("[\r\n]", "") .. "\r\n")
end
return M
"#;

#[test]
fn a_line_typed_on_the_sim_port_reaches_the_simulated_device() {
    let mut tui = Tui::start_with(StartOpts {
        port: Some("sim"),
        installed_plugins: &[("sim_echo", SIM_ECHO)],
        ..Default::default()
    });
    tui.wait_until_settled();
    tui.wait_for("Plugin \"sim_echo\" loaded", READY);

    tui.send_line("ping");

    tui.wait_for("device got ping", SETTLE);
}

#[test]
fn a_test_run_that_cannot_start_exits_with_4() {
    let (code, stdout) = run_ci_suite(CI_SUITE, "nope");
    assert_eq!(code, Some(4), "{stdout}");
    assert!(
        stdout.contains("No loaded plugin has a test \"nope\""),
        "{stdout}"
    );
    assert!(
        stdout.contains("Test suite did not run to its end"),
        "{stdout}"
    );
}
