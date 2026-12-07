use crate::graphics::special_char::{SpecialCharItem, ToSpecialChar};
use crate::infra::tags::TagList;
use crate::inputs::help;
use crate::inputs::history::{AnyHistory, History, HistoryNavResult, PersistHistory};
use crate::inputs::key_decode;
use crate::inputs::key_encode;
use crate::inputs::keymap::{Action, Keymap};
use crate::interfaces::rtt_if::{RttCommand, RttSetup};
use crate::interfaces::{InterfaceCommand, InterfaceType};
use crate::{
    debug, error,
    graphics::{graphics_task::GraphicsCommand, screen::ScreenPosition},
    info,
    infra::{
        logger::{LogLevel, Logger},
        messages::TimedBytes,
        mpmc::Producer,
        session,
        task::Task,
    },
    interfaces::serial_if::{SerialCommand, SerialSetup},
    plugin::{PluginInterrupt, engine::PluginEngineCommand},
    success, warning,
};
use chrono::Local;
use crossterm::event::{self, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton};
use lipsum::lipsum;
use rand::{Rng, seq::SliceRandom};
use serialport::FlowControl;
use std::fs::File;
use std::io::{IsTerminal, Read};
use std::num::ParseIntError;
use std::ops::Range;
use std::sync::{
    Arc, RwLock,
    atomic::Ordering,
    mpsc::{Receiver, RecvTimeoutError, Sender, channel},
};
use std::time::Duration;

pub type InputsTask = Task<InputsShared, ()>;

#[derive(Default)]
pub struct InputsShared {
    pub search_cursor: usize,
    pub search_buffer: String,
    pub command_line: String,
    pub cursor: usize,
    pub history_len: usize,
    pub current_hint: Option<String>,
    pub mode: InputMode,
    pub is_case_sensitive: bool,
    /// Search mode only: when `true`, the search buffer is treated as a regular
    /// expression matched against each line instead of a literal substring.
    /// Toggled with `Ctrl+E`.
    pub is_regex: bool,
    pub tag_list: TagList,
    /// Headless raw passthrough: when `true`, keystrokes are encoded and sent
    /// straight to the wire and the display prints received bytes verbatim.
    /// `Ctrl+K` clears it to drop into the command bar (`InputMode::Normal`),
    /// and executing a command (or an empty `Enter`, or `Esc`) sets it back.
    /// Always `false` in the TUI.
    pub raw: bool,
    /// Ctrl+G command-history picker state.
    pub history_mode: bool,
    pub history_query: String,
    pub history_cursor: usize,
    pub history_selected: usize,
    pub history_matches: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    Search,
}

pub struct InputsConnections {
    logger: Logger,
    tx: Producer<Arc<TimedBytes>>,
    graphics_cmd_sender: Sender<GraphicsCommand>,
    interface_cmd_sender: Sender<InterfaceCommand>,
    plugin_engine_cmd_sender: Sender<PluginEngineCommand>,
    /// Breaks into a plugin's Lua code, which the plugin engine cannot do
    /// while that code never yields.
    plugin_interrupt: Arc<PluginInterrupt>,
    /// Keep the app running when every input source ended, until told to quit.
    stay_after_input_ends: bool,
    hints: Vec<&'static str>,
    history: AnyHistory,
    rx_channel: Producer<Arc<TimedBytes>>,
    has_tag_failed: bool,
    if_type: InterfaceType,
    headless: bool,
    /// Effective action→key bindings (built-in defaults merged with the
    /// optional `[shortcuts]` config section). Owned solely by this task.
    keymap: Keymap,
}

enum LoopStatus {
    Continue,
    Break,
}

/// What running a remapped [`Action`] did to the current key event: either the
/// action fully handled it, or it declined so the intrinsic key match should
/// still run (e.g. `Tab` bound to `next_bookmark` yields to `@tag` autocomplete
/// while the pop-up is up).
enum ActionOutcome {
    Handled,
    Fallthrough,
}

impl InputsTask {
    pub fn spawn_inputs_task(
        inputs_connections: InputsConnections,
        inputs_cmd_sender: Sender<()>,
        inputs_cmd_receiver: Receiver<()>,
        tag_list: TagList,
    ) -> Self {
        let shared = InputsShared {
            tag_list,
            ..Default::default()
        };

        Self::new(
            shared,
            inputs_connections,
            Self::task,
            inputs_cmd_sender,
            inputs_cmd_receiver,
        )
    }

    fn handle_key_input(
        private: &mut InputsConnections,
        shared: Arc<RwLock<InputsShared>>,
        key: KeyEvent,
    ) -> LoopStatus {
        #[cfg(windows)]
        const ACTION_MODIFIER: KeyModifiers = KeyModifiers::CONTROL;
        #[cfg(not(windows))]
        const ACTION_MODIFIER: KeyModifiers = KeyModifiers::ALT;

        // Headless raw passthrough short-circuits the whole command-bar match:
        // the key is encoded and sent to the wire. The read guard is released
        // at the end of this condition, before `shared` is moved.
        if shared.read().expect("Cannot get input lock for read").raw {
            return Self::handle_raw_key_input(private, shared, key);
        }

        if shared
            .read()
            .expect("Cannot get input lock for read")
            .history_mode
        {
            return Self::handle_history_key_input(private, shared, key);
        }

        // Remappable actions (see `keymap`) resolve first. A matched action
        // either fully handles the key or falls through to the intrinsic match
        // below (e.g. `Tab` bound to `next_bookmark` yields to `@tag`
        // autocomplete while the pop-up is up). Text-editing and control keys
        // are never in the keymap; they are handled by the match that follows.
        if let Some(action) = private.keymap.action_for(&key) {
            match Self::try_run_action(private, &shared, action, &key) {
                ActionOutcome::Handled => return LoopStatus::Continue,
                ActionOutcome::Fallthrough => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        // In headless, Esc backs the `Ctrl+K` command bar out to
                        // raw passthrough — it does not quit (that's `Ctrl+Q` or
                        // `!exit`). In the TUI, Esc in Normal mode quits.
                        if private.headless {
                            sw.command_line.clear();
                            sw.cursor = 0;
                            sw.raw = true;
                            return LoopStatus::Continue;
                        }
                        return LoopStatus::Break;
                    }
                    InputMode::Search => {
                        sw.mode = InputMode::Normal;
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ChangeToNormalMode);
                        return LoopStatus::Continue;
                    }
                }
            }
            // Headless: `Ctrl+K` then `Ctrl+Q` quits the app (picocom-style).
            // The TUI quits with Esc, so this is scoped to headless.
            KeyCode::Char('q') | KeyCode::Char('Q')
                if key.modifiers == KeyModifiers::CONTROL && private.headless =>
            {
                return LoopStatus::Break;
            }

            // A character that resolved to no action: insert it, unless it is a
            // lone `Ctrl+` or `Alt+` combo — a shortcut that happens to be
            // unbound (e.g. `Ctrl+C` after `copy` was remapped away), which is
            // swallowed rather than typed literally. See `char_is_literal_text`.
            KeyCode::Char(c) if Self::char_is_literal_text(key.modifiers) => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        sw.current_hint = None;

                        if sw.cursor >= sw.command_line.chars().count() {
                            sw.command_line.push(c);
                        } else {
                            sw.command_line = sw.command_line.chars().enumerate().fold(
                                "".to_string(),
                                |mut acc, (i, x)| {
                                    if i == sw.cursor {
                                        acc.push(c);
                                    }

                                    acc.push(x);
                                    acc
                                },
                            );
                        }

                        sw.cursor += 1;
                        Self::update_tag_list(&mut sw, private);
                        private.history.reset_index();
                    }
                    InputMode::Search => {
                        if sw.search_cursor >= sw.search_buffer.chars().count() {
                            sw.search_buffer.push(c);
                        } else {
                            sw.search_buffer = sw.search_buffer.chars().enumerate().fold(
                                "".to_string(),
                                |mut acc, (i, x)| {
                                    if i == sw.search_cursor {
                                        acc.push(c);
                                    }

                                    acc.push(x);
                                    acc
                                },
                            );
                        }

                        sw.search_cursor += 1;
                        Self::update_tag_list(&mut sw, private);

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::SearchChange);
                    }
                }
            }
            KeyCode::Backspace => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        if sw.command_line.chars().count() == 1 {
                            Self::set_hint(&mut sw.current_hint, &private.hints);
                        }

                        if sw.cursor > 0 {
                            sw.cursor -= 1;
                            sw.command_line = sw
                                .command_line
                                .chars()
                                .enumerate()
                                .filter_map(|(i, c)| if i != sw.cursor { Some(c) } else { None })
                                .collect();
                            Self::update_tag_list(&mut sw, private);
                        }

                        if sw.command_line.chars().count() > 0
                            && sw.command_line.chars().all(|x| x.is_whitespace())
                        {
                            sw.command_line.clear();
                            sw.cursor = 0;
                            Self::set_hint(&mut sw.current_hint, &private.hints);
                        }
                    }
                    InputMode::Search => {
                        if sw.search_cursor > 0 {
                            sw.search_cursor -= 1;
                            sw.search_buffer = sw
                                .search_buffer
                                .chars()
                                .enumerate()
                                .filter_map(
                                    |(i, c)| if i != sw.search_cursor { Some(c) } else { None },
                                )
                                .collect();
                            Self::update_tag_list(&mut sw, private);

                            let _ = private
                                .graphics_cmd_sender
                                .send(GraphicsCommand::SearchChange);
                        }

                        if sw.search_buffer.chars().count() > 0
                            && sw.search_buffer.chars().all(|x| x.is_whitespace())
                        {
                            sw.search_buffer.clear();
                            sw.search_cursor = 0;

                            let _ = private
                                .graphics_cmd_sender
                                .send(GraphicsCommand::SearchChange);
                        }
                    }
                }
            }
            KeyCode::Delete => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        sw.command_line = sw
                            .command_line
                            .chars()
                            .enumerate()
                            .filter_map(|(i, c)| if i != sw.cursor { Some(c) } else { None })
                            .collect();
                        Self::update_tag_list(&mut sw, private);

                        if sw.command_line.chars().count() > 0
                            && sw.command_line.chars().all(|x| x.is_whitespace())
                        {
                            sw.command_line.clear();
                            sw.cursor = 0;
                            Self::set_hint(&mut sw.current_hint, &private.hints);
                        }
                    }
                    InputMode::Search => {
                        sw.search_buffer = sw
                            .search_buffer
                            .chars()
                            .enumerate()
                            .filter_map(|(i, c)| if i != sw.search_cursor { Some(c) } else { None })
                            .collect();
                        Self::update_tag_list(&mut sw, private);

                        if sw.search_buffer.chars().count() > 0
                            && sw.search_buffer.chars().all(|x| x.is_whitespace())
                        {
                            sw.search_buffer.clear();
                            sw.search_cursor = 0;
                        }

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::SearchChange);
                    }
                }
            }
            KeyCode::Right => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        if sw.cursor < sw.command_line.chars().count() {
                            sw.cursor += 1;
                            Self::update_tag_list(&mut sw, private);
                        }
                    }
                    InputMode::Search => {
                        if sw.search_cursor < sw.search_buffer.chars().count() {
                            sw.search_cursor += 1;
                            Self::update_tag_list(&mut sw, private);
                        }
                    }
                }
            }
            KeyCode::Left => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        if sw.cursor > 0 {
                            sw.cursor -= 1;
                            Self::update_tag_list(&mut sw, private);
                        }
                    }
                    InputMode::Search => {
                        if sw.search_cursor > 0 {
                            sw.search_cursor -= 1;
                            Self::update_tag_list(&mut sw, private);
                        }
                    }
                }
            }
            KeyCode::End => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        sw.cursor = sw.command_line.chars().count();
                    }
                    InputMode::Search => {
                        sw.search_cursor = sw.search_buffer.chars().count();
                    }
                }
                Self::update_tag_list(&mut sw, private);
            }
            KeyCode::Home => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        sw.cursor = 0;
                    }
                    InputMode::Search => {
                        sw.search_cursor = 0;
                    }
                }
                Self::update_tag_list(&mut sw, private);
            }
            KeyCode::Up => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                // While the tag pop-up is up, the arrows drive its selection
                // instead of the command history (issue #177).
                if sw.mode == InputMode::Normal && sw.tag_list.has_suggestions() {
                    sw.tag_list.select_prev();
                    return LoopStatus::Continue;
                }

                match sw.mode {
                    InputMode::Normal => {
                        if let HistoryNavResult::Entry(entry) =
                            private.history.navigate_up(&sw.command_line)
                        {
                            sw.current_hint = None;
                            sw.command_line = entry.to_owned();
                            sw.cursor = sw.command_line.chars().count();
                            Self::update_tag_list(&mut sw, private);
                        }
                    }
                    InputMode::Search => {
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::PrevSearch);
                    }
                }
            }
            KeyCode::Down => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                if sw.mode == InputMode::Normal && sw.tag_list.has_suggestions() {
                    sw.tag_list.select_next();
                    return LoopStatus::Continue;
                }

                match sw.mode {
                    InputMode::Normal => {
                        if private.history.is_empty() {
                            return LoopStatus::Continue;
                        }

                        match private.history.navigate_down() {
                            HistoryNavResult::Entry(entry) => {
                                sw.command_line = entry.to_owned();
                            }
                            HistoryNavResult::RestoreBackup => {
                                sw.command_line = private.history.backup().to_owned();
                                if sw.command_line.is_empty() {
                                    Self::set_hint(&mut sw.current_hint, &private.hints);
                                }
                            }
                            HistoryNavResult::Empty => {}
                        }

                        sw.cursor = sw.command_line.chars().count();
                        Self::update_tag_list(&mut sw, private);
                    }
                    InputMode::Search => {
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::NextSearch);
                    }
                }
            }
            KeyCode::Tab => {
                // Tab now carries only `@tag` autocomplete (issue #177): while
                // the pop-up is up it confirms the highlighted entry. The
                // bookmark jump (issue #208) is the `next_bookmark` action
                // resolved above; when it is bound to Tab (its default) and the
                // pop-up is up, `try_run_action` falls through to here so
                // autocomplete wins.
                let (is_normal, has_suggestions) = {
                    let sr = shared.read().expect("Cannot get input lock for read");
                    (sr.mode == InputMode::Normal, sr.tag_list.has_suggestions())
                };

                if is_normal && has_suggestions {
                    Self::handle_tab_input(private, shared.clone());
                }
            }
            KeyCode::Enter if key.modifiers.contains(ACTION_MODIFIER) => {
                let sr = shared.read().expect("Cannot get input lock for read");

                if matches!(sr.mode, InputMode::Search) {
                    let _ = private
                        .graphics_cmd_sender
                        .send(GraphicsCommand::PrevSearch);
                }
            }
            KeyCode::Enter => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                match sw.mode {
                    InputMode::Normal => {
                        if sw.command_line.is_empty() {
                            if let KeyModifiers::ALT = key.modifiers {
                                private.tx.produce(Arc::new(TimedBytes {
                                    timestamp: Local::now(),
                                    message: b"\r\n".to_vec(),
                                }));
                            }

                            // An empty Enter in headless command mode is a
                            // clean cancel: drop straight back to raw.
                            if private.headless {
                                sw.raw = true;
                            }

                            return LoopStatus::Continue;
                        }

                        let command_line = std::mem::take(&mut sw.command_line);
                        Self::set_hint(&mut sw.current_hint, &private.hints);

                        if let Err(err) = private.history.push(&command_line) {
                            warning!(
                                private.logger,
                                "Failed to push input to history file [{}]",
                                err
                            );
                        };

                        sw.tag_list.clear();
                        private.history.reset_index();
                        sw.cursor = 0;

                        if command_line.starts_with("!") {
                            let command_line_split: Vec<String> = command_line
                                .strip_prefix('!')
                                .unwrap()
                                .split_whitespace()
                                .map(|arg| arg.to_string())
                                .collect();

                            // Headless: `!exit` / `!quit` quits the app — the
                            // discoverable companion to the `Ctrl+K` `Ctrl+Q`
                            // chord. In the TUI, Esc quits.
                            if private.headless
                                && matches!(
                                    command_line_split.first().map(String::as_str),
                                    Some("exit") | Some("quit")
                                )
                            {
                                return LoopStatus::Break;
                            }

                            Self::handle_user_command(command_line_split, private);
                        } else {
                            let command_line =
                                Self::replace_tag_sequence(command_line, &sw.tag_list);
                            let mut command_line = Self::replace_hex_sequence(command_line);

                            let end_bytes = if let KeyModifiers::ALT = key.modifiers {
                                b"".as_slice()
                            } else {
                                b"\r\n".as_slice()
                            };

                            command_line.extend_from_slice(end_bytes);

                            private.tx.produce(Arc::new(TimedBytes {
                                timestamp: Local::now(),
                                message: command_line,
                            }));
                        }

                        // Command executed: in headless, return to raw
                        // passthrough (in the TUI, `raw` is always false).
                        if private.headless {
                            sw.raw = true;
                        }
                    }
                    InputMode::Search => {
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::NextSearch);
                    }
                }
            }
            _ => {}
        }

        LoopStatus::Continue
    }

    fn handle_history_key_input(
        private: &mut InputsConnections,
        shared: Arc<RwLock<InputsShared>>,
        key: KeyEvent,
    ) -> LoopStatus {
        let mut sw = shared.write().expect("Cannot get input lock for write");
        if matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            sw.history_mode = false;
            return LoopStatus::Continue;
        }
        match key.code {
            KeyCode::Esc => sw.history_mode = false,
            KeyCode::Enter | KeyCode::Tab => {
                if let Some(entry) = sw.history_matches.get(sw.history_selected) {
                    sw.command_line = entry.clone();
                    sw.cursor = sw.command_line.chars().count();
                }
                sw.history_mode = false;
                Self::update_tag_list(&mut sw, private);
            }
            KeyCode::Up => sw.history_selected = sw.history_selected.saturating_sub(1),
            KeyCode::Down => {
                if !sw.history_matches.is_empty() {
                    sw.history_selected =
                        (sw.history_selected + 1).min(sw.history_matches.len() - 1);
                }
            }
            KeyCode::Left => {
                sw.history_cursor = sw.history_cursor.saturating_sub(1);
                sw.cursor = sw.history_cursor;
            }
            KeyCode::Right => {
                sw.history_cursor = (sw.history_cursor + 1).min(sw.history_query.chars().count());
                sw.cursor = sw.history_cursor;
            }
            KeyCode::Home => {
                sw.history_cursor = 0;
                sw.cursor = 0;
            }
            KeyCode::End => {
                sw.history_cursor = sw.history_query.chars().count();
                sw.cursor = sw.history_cursor;
            }
            KeyCode::Backspace => {
                if sw.history_cursor > 0 {
                    sw.history_cursor -= 1;
                    sw.cursor = sw.history_cursor;
                    let cursor = sw.history_cursor;
                    sw.command_line =
                        Self::replace_range_chars(&sw.command_line, cursor..cursor + 1, "");
                    sw.history_query = sw.command_line.clone();
                    sw.history_matches = private.history.search(&sw.command_line);
                    sw.history_selected = sw
                        .history_selected
                        .min(sw.history_matches.len().saturating_sub(1));
                }
            }
            KeyCode::Char(c) if Self::char_is_literal_text(key.modifiers) => {
                let cursor = sw.history_cursor;
                sw.command_line =
                    Self::replace_range_chars(&sw.command_line, cursor..cursor, &c.to_string());
                sw.history_cursor += 1;
                sw.cursor = sw.history_cursor;
                sw.history_query = sw.command_line.clone();
                sw.history_matches = private.history.search(&sw.command_line);
                sw.history_selected = sw
                    .history_selected
                    .min(sw.history_matches.len().saturating_sub(1));
            }
            _ => {}
        }
        LoopStatus::Continue
    }

    /// Headless raw passthrough: encode the keystroke and send it straight to
    /// the wire, with no command-bar buffering. `Ctrl+K` is the one exception —
    /// it leaves raw mode and opens the scope command bar (`InputMode::Normal`),
    /// which the `handle_key_input` path then drives: running a command (or an
    /// empty `Enter`, or `Esc`) returns to raw, while `Ctrl+Q` / `!exit` quits
    /// the app.
    fn handle_raw_key_input(
        private: &mut InputsConnections,
        shared: Arc<RwLock<InputsShared>>,
        key: KeyEvent,
    ) -> LoopStatus {
        if matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            let mut sw = shared.write().expect("Cannot get input lock for write");
            sw.raw = false;
            sw.command_line.clear();
            sw.cursor = 0;
            drop(sw);

            let _ = private.graphics_cmd_sender.send(GraphicsCommand::Redraw);
            return LoopStatus::Continue;
        }

        let bytes = key_encode::encode_key(key);
        if !bytes.is_empty() {
            private.tx.produce(Arc::new(TimedBytes {
                timestamp: Local::now(),
                message: bytes,
            }));
        }

        LoopStatus::Continue
    }

    /// Whether a `Char` key event with these modifiers is literal text to be
    /// inserted, as opposed to a `Ctrl+`/`Alt+` shortcut that resolved to no
    /// action and must be swallowed. A lone `Ctrl` or lone `Alt` (i.e. exactly
    /// one of them) marks a shortcut; neither — or *both together*, which is the
    /// AltGr signature on Windows international layouts (`@ { } [ ] \ |` …) —
    /// marks text. `Shift` is irrelevant here (it only sets the character case).
    fn char_is_literal_text(modifiers: KeyModifiers) -> bool {
        modifiers.contains(KeyModifiers::CONTROL) == modifiers.contains(KeyModifiers::ALT)
    }

    /// Execute a remappable [`Action`] resolved from the keymap. Every arm is
    /// the verbatim body of the shortcut it replaced. Returns
    /// [`ActionOutcome::Fallthrough`] only when a `Tab`-bound `next_bookmark`
    /// must yield to `@tag` autocomplete; everything else is
    /// [`ActionOutcome::Handled`].
    fn try_run_action(
        private: &mut InputsConnections,
        shared: &Arc<RwLock<InputsShared>>,
        action: Action,
        key: &KeyEvent,
    ) -> ActionOutcome {
        match action {
            Action::Copy => {
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::CopyToClipboard);
            }
            Action::Clear => {
                let _ = private.graphics_cmd_sender.send(GraphicsCommand::Clear);
            }
            Action::Save => {
                let _ = private.graphics_cmd_sender.send(GraphicsCommand::SaveData);
            }
            Action::Record => {
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::RecordData);
            }
            Action::HistorySearch => {
                let mut sw = shared.write().expect("Cannot get inputs lock for write");
                if sw.mode != InputMode::Normal {
                    return ActionOutcome::Handled;
                }
                sw.history_mode = true;
                sw.current_hint = None;
                sw.history_query = sw.command_line.clone();
                sw.history_cursor = sw.history_query.chars().count();
                sw.cursor = sw.history_cursor;
                sw.history_matches = private.history.search(&sw.history_query);
                sw.history_selected = 0;
            }
            Action::PageUp => {
                let _ = private.graphics_cmd_sender.send(GraphicsCommand::PageUp);
            }
            Action::PageDown => {
                let _ = private.graphics_cmd_sender.send(GraphicsCommand::PageDown);
            }
            Action::JumpStart => {
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::JumpToStart);
            }
            Action::JumpEnd => {
                let _ = private.graphics_cmd_sender.send(GraphicsCommand::JumpToEnd);
            }
            Action::SearchToggle => {
                // Search is delegated to the terminal emulator in headless mode,
                // so this is swallowed there (never flips into `Search`, which
                // the headless display has no UI for).
                if private.headless {
                    return ActionOutcome::Handled;
                }

                let mut sw = shared.write().expect("Cannot get input lock for write");
                match sw.mode {
                    InputMode::Normal => {
                        sw.mode = InputMode::Search;

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ChangeToSearchMode);
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::SearchChange);
                    }
                    InputMode::Search => {
                        sw.mode = InputMode::Normal;

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ChangeToNormalMode);
                    }
                }
            }
            Action::ToggleCase => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                if matches!(sw.mode, InputMode::Search) {
                    sw.is_case_sensitive = !sw.is_case_sensitive;

                    let _ = private
                        .graphics_cmd_sender
                        .send(GraphicsCommand::SearchChange);
                }
            }
            Action::ToggleRegex => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                if matches!(sw.mode, InputMode::Search) {
                    sw.is_regex = !sw.is_regex;

                    let _ = private
                        .graphics_cmd_sender
                        .send(GraphicsCommand::SearchChange);
                }
            }
            Action::ToggleSpecialCharacters => {
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::ToggleSpecialCharacters);
            }
            Action::ToggleDisplayMode => {
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::ToggleDisplayMode);
            }
            Action::WordRight => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                let (pos, buffer) = match sw.mode {
                    InputMode::Normal => (sw.cursor, &sw.command_line),
                    InputMode::Search => (sw.search_cursor, &sw.search_buffer),
                };

                let new_pos = buffer
                    .chars()
                    .skip(pos)
                    .zip(buffer.chars().skip(pos + 1))
                    .enumerate()
                    .find(|(_, (prev, current))| prev.is_whitespace() && !current.is_whitespace())
                    .map(|(i, _)| pos + i + 1)
                    .unwrap_or(buffer.chars().count());

                match sw.mode {
                    InputMode::Normal => sw.cursor = new_pos,
                    InputMode::Search => sw.search_cursor = new_pos,
                };

                Self::update_tag_list(&mut sw, private);
            }
            Action::WordLeft => {
                let mut sw = shared.write().expect("Cannot get input lock for write");

                let (pos, buffer) = match sw.mode {
                    InputMode::Normal => (sw.cursor, &sw.command_line),
                    InputMode::Search => (sw.search_cursor, &sw.search_buffer),
                };

                let rev_pos = buffer.chars().count() - pos;

                let new_pos = buffer
                    .chars()
                    .rev()
                    .skip(rev_pos + 1)
                    .zip(buffer.chars().rev().skip(rev_pos))
                    .enumerate()
                    .find(|(_, (prev, current))| prev.is_whitespace() && !current.is_whitespace())
                    .map(|(i, _)| pos - i - 1)
                    .unwrap_or(0);

                match sw.mode {
                    InputMode::Normal => sw.cursor = new_pos,
                    InputMode::Search => sw.search_cursor = new_pos,
                };

                Self::update_tag_list(&mut sw, private);
            }
            Action::NextBookmark | Action::PrevBookmark => {
                return Self::run_bookmark_action(private, shared, action, key);
            }
        }

        ActionOutcome::Handled
    }

    /// Dispatch `next_bookmark` / `prev_bookmark`, preserving the original
    /// contextual rules from the `Tab`/`BackTab` arms: both are Normal-mode
    /// only; a `Tab`-bound `next_bookmark` yields to autocomplete while the tag
    /// pop-up is up; a `BackTab`-bound `prev_bookmark` is suppressed while the
    /// pop-up is up so it does not fight autocomplete.
    fn run_bookmark_action(
        private: &InputsConnections,
        shared: &Arc<RwLock<InputsShared>>,
        action: Action,
        key: &KeyEvent,
    ) -> ActionOutcome {
        let (is_normal, has_suggestions) = {
            let sr = shared.read().expect("Cannot get input lock for read");
            (sr.mode == InputMode::Normal, sr.tag_list.has_suggestions())
        };

        if !is_normal {
            return ActionOutcome::Handled;
        }

        match action {
            Action::NextBookmark => {
                if key.code == KeyCode::Tab && has_suggestions {
                    return ActionOutcome::Fallthrough;
                }
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::NextBookmark);
            }
            Action::PrevBookmark => {
                if key.code == KeyCode::BackTab && has_suggestions {
                    return ActionOutcome::Handled;
                }
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::PrevBookmark);
            }
            _ => unreachable!("run_bookmark_action called with a non-bookmark action"),
        }

        ActionOutcome::Handled
    }

    fn replace_range_chars(text: &str, range: Range<usize>, replacement: &str) -> String {
        let mut new_text = String::new();

        new_text.push_str(&text.chars().take(range.start).collect::<String>());
        new_text.push_str(replacement);
        new_text.push_str(&text.chars().skip(range.end).collect::<String>());

        new_text
    }

    /// Insert clipboard text delivered by the terminal's bracketed paste at the
    /// cursor (e.g. after the user hits the terminal's paste shortcut). Control
    /// characters are dropped so a multi-line paste can't inject newlines into
    /// the single-line command bar or submit on its own.
    fn handle_paste(
        private: &mut InputsConnections,
        shared: Arc<RwLock<InputsShared>>,
        data: String,
    ) {
        let text: String = data.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() {
            return;
        }

        let mut sw = shared.write().expect("Cannot get input lock for write");
        match sw.mode {
            InputMode::Normal => {
                sw.current_hint = None;
                let at = sw.cursor.min(sw.command_line.chars().count());
                let mut chars: Vec<char> = sw.command_line.chars().collect();
                for (i, c) in text.chars().enumerate() {
                    chars.insert(at + i, c);
                }
                sw.command_line = chars.into_iter().collect();
                sw.cursor = at + text.chars().count();
                Self::update_tag_list(&mut sw, private);
                private.history.reset_index();
            }
            InputMode::Search => {
                let at = sw.search_cursor.min(sw.search_buffer.chars().count());
                let mut chars: Vec<char> = sw.search_buffer.chars().collect();
                for (i, c) in text.chars().enumerate() {
                    chars.insert(at + i, c);
                }
                sw.search_buffer = chars.into_iter().collect();
                sw.search_cursor = at + text.chars().count();
                Self::update_tag_list(&mut sw, private);
                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::SearchChange);
            }
        }
    }

    fn handle_tab_input(private: &mut InputsConnections, shared: Arc<RwLock<InputsShared>>) {
        let mut sw = shared.write().expect("Cannot get input lock for write");

        let Some(first_entry) = sw.tag_list.get_selected_autocomplete() else {
            return;
        };

        let first_entry = format!("@{}", first_entry);
        let first_entry_len = first_entry.chars().count();

        let InputMode::Normal = sw.mode else {
            return;
        };

        let pattern = sw.tag_list.pattern();
        let pattern_len = pattern.chars().count();
        let cursor = sw.cursor;
        let start = cursor.saturating_sub(pattern_len);

        sw.command_line = Self::replace_range_chars(&sw.command_line, start..cursor, &first_entry);
        sw.cursor += first_entry_len - pattern_len;

        let command_line_len = sw.command_line.chars().count();
        let cursor_after = sw.cursor;
        let white_space = sw
            .command_line
            .chars()
            .skip(cursor_after)
            .position(|c| c.is_whitespace())
            .map(|pos| pos + cursor_after)
            .unwrap_or(command_line_len);
        sw.command_line =
            Self::replace_range_chars(&sw.command_line, cursor_after..white_space, "");

        Self::update_tag_list(&mut sw, private);
    }

    fn handle_serial_connect_command(command_line_split: Vec<String>, private: &InputsConnections) {
        fn mount_setup(option: &str, setup: Option<SerialSetup>) -> SerialSetup {
            if option.chars().all(|x| x.is_ascii_digit()) {
                SerialSetup {
                    baudrate: Some(option.parse::<u32>().unwrap()),
                    ..setup.unwrap_or_default()
                }
            } else {
                SerialSetup {
                    port: Some(option.to_string()),
                    ..setup.unwrap_or_default()
                }
            }
        }

        match command_line_split.len() {
            x if x < 2 => {
                let _ = private
                    .interface_cmd_sender
                    .send(InterfaceCommand::Serial(SerialCommand::Connect));
            }
            2 => {
                let setup = SerialCommand::Setup(mount_setup(&command_line_split[1], None));
                let _ = private
                    .interface_cmd_sender
                    .send(InterfaceCommand::Serial(setup));
            }
            _ => {
                let setup = mount_setup(&command_line_split[1], None);
                let setup = mount_setup(&command_line_split[2], Some(setup));

                let _ = private
                    .interface_cmd_sender
                    .send(InterfaceCommand::Serial(SerialCommand::Setup(setup)));
            }
        }
    }

    fn handle_rtt_connect_command(command_line_split: Vec<String>, private: &InputsConnections) {
        let mount_setup = |option: &str, setup: Option<RttSetup>| {
            if option.chars().all(|x| x.is_ascii_digit()) {
                RttSetup {
                    channel: Some(option.parse::<usize>().unwrap_or_default()),
                    ..setup.unwrap_or_default()
                }
            } else {
                RttSetup {
                    target: Some(option.to_string()),
                    ..setup.unwrap_or_default()
                }
            }
        };

        match command_line_split.len() {
            x if x < 2 => {
                let _ = private
                    .interface_cmd_sender
                    .send(InterfaceCommand::Rtt(RttCommand::Connect));
            }
            2 => {
                let setup = RttCommand::Setup(mount_setup(&command_line_split[1], None));
                let _ = private
                    .interface_cmd_sender
                    .send(InterfaceCommand::Rtt(setup));
            }
            _ => {
                let setup = mount_setup(&command_line_split[1], None);
                let setup = mount_setup(&command_line_split[2], Some(setup));

                let _ = private
                    .interface_cmd_sender
                    .send(InterfaceCommand::Rtt(RttCommand::Setup(setup)));
            }
        }
    }

    fn handle_connect_command(command_line_split: Vec<String>, private: &InputsConnections) {
        match private.if_type {
            InterfaceType::Rtt => Self::handle_rtt_connect_command(command_line_split, private),
            InterfaceType::Serial => {
                Self::handle_serial_connect_command(command_line_split, private)
            }
        }
    }

    fn parse_address_argument(arg: &str) -> Result<u64, ParseIntError> {
        let cleaned = arg.chars().filter(|c| *c != '_').collect::<String>();

        if cleaned.starts_with("0x") || cleaned.starts_with("0X") {
            u64::from_str_radix(&cleaned[2..], 16)
        } else {
            cleaned.parse::<u64>()
        }
    }

    fn handle_rtt_read_command(
        mut command_line_split: Vec<String>,
        private: &InputsConnections,
        logger: &Logger,
    ) {
        command_line_split.remove(0);

        let (address, size) = match command_line_split.len() {
            0 => {
                error!(logger, "{}", help::problem("rtt", "Missing address"));
                return;
            }
            1 => {
                let Ok(address) = Self::parse_address_argument(&command_line_split[0]) else {
                    error!(
                        logger,
                        "{}",
                        help::problem(
                            "rtt",
                            format!("Invalid address \"{}\"", command_line_split[0])
                        )
                    );
                    return;
                };

                (address, 4usize)
            }
            2 => {
                let Ok(address) = Self::parse_address_argument(&command_line_split[0]) else {
                    error!(
                        logger,
                        "{}",
                        help::problem(
                            "rtt",
                            format!("Invalid address \"{}\"", command_line_split[0])
                        )
                    );
                    return;
                };
                let Ok(size) = command_line_split[1].parse::<usize>() else {
                    error!(
                        logger,
                        "{}",
                        help::problem("rtt", format!("Invalid size \"{}\"", command_line_split[1]))
                    );
                    return;
                };
                if size == 0 {
                    error!(
                        logger,
                        "{}",
                        help::problem("rtt", "The size must be greater than 0")
                    );
                    return;
                }

                (address, size)
            }
            _ => {
                error!(logger, "{}", help::problem("rtt", "Too many arguments"));
                return;
            }
        };

        let _ = private
            .interface_cmd_sender
            .send(InterfaceCommand::Rtt(RttCommand::Read { address, size }));
    }

    fn handle_flow_command(command_line_split: Vec<String>, private: &InputsConnections) {
        if command_line_split.len() < 2 {
            error!(
                private.logger,
                "{}",
                help::problem("flow", "Missing the flow control")
            );
            return;
        }

        let flow_control = match command_line_split[1].as_str() {
            "none" => FlowControl::None,
            "sw" => FlowControl::Software,
            "hw" => FlowControl::Hardware,
            _ => {
                error!(
                    private.logger,
                    "{}",
                    help::problem("flow", "Invalid flow control")
                );
                return;
            }
        };

        let res =
            private
                .interface_cmd_sender
                .send(InterfaceCommand::Serial(SerialCommand::Setup(
                    SerialSetup {
                        flow_control: Some(flow_control),
                        ..SerialSetup::default()
                    },
                )));

        match res {
            Ok(_) => success!(
                private.logger,
                "Flow control setted to \"{}\"",
                command_line_split[1]
            ),
            Err(err) => error!(private.logger, "Cannot set flow control: {}", err),
        }
    }

    fn handle_send_file_command(command_line_split: Vec<String>, private: &InputsConnections) {
        // The command line is split on whitespace, so the path is a single
        // token (paths with spaces aren't supported, like other `!` commands).
        let Some(path) = command_line_split.get(1) else {
            error!(
                private.logger,
                "{}",
                help::problem("send_file", "Missing the path")
            );
            return;
        };

        let cmd = match private.if_type {
            InterfaceType::Serial => {
                InterfaceCommand::Serial(SerialCommand::SendFile { path: path.clone() })
            }
            InterfaceType::Rtt => {
                InterfaceCommand::Rtt(RttCommand::SendFile { path: path.clone() })
            }
        };

        let _ = private.interface_cmd_sender.send(cmd);
    }

    fn handle_user_command(command_line_split: Vec<String>, private: &InputsConnections) {
        let Some(cmd_name) = command_line_split.first() else {
            private.tx.produce(Arc::new(TimedBytes {
                timestamp: Local::now(),
                message: vec![b'!'],
            }));
            return;
        };

        if help::is_help_request(cmd_name, &command_line_split[1..]) {
            Self::show_help(Some(cmd_name), private);
            return;
        }

        match cmd_name.as_str() {
            "help" => Self::show_help(command_line_split.get(1).map(String::as_str), private),
            "serial" => {
                if command_line_split.len() < 2 {
                    error!(
                        private.logger,
                        "{}",
                        help::problem("serial", "Missing the subcommand")
                    );
                    return;
                }

                match command_line_split.get(1).unwrap().as_str() {
                    "connect" => {
                        Self::handle_serial_connect_command(
                            command_line_split[1..].to_vec(),
                            private,
                        );
                    }
                    "disconnect" => {
                        let _ = private
                            .interface_cmd_sender
                            .send(InterfaceCommand::Serial(SerialCommand::Disconnect));
                    }
                    "flow" => match private.if_type {
                        InterfaceType::Serial => {
                            Self::handle_flow_command(command_line_split[1..].to_vec(), private);
                        }
                        InterfaceType::Rtt => {
                            error!(
                                private.logger,
                                "Flow control is only available for serial interfaces"
                            );
                        }
                    },
                    _ => {
                        error!(
                            private.logger,
                            "{}",
                            help::problem(
                                "serial",
                                format!("Unknown subcommand \"{}\"", command_line_split[1])
                            )
                        );
                    }
                }
            }
            "rtt" => {
                if command_line_split.len() < 2 {
                    error!(
                        private.logger,
                        "{}",
                        help::problem("rtt", "Missing the subcommand")
                    );
                    return;
                }

                match command_line_split.get(1).unwrap().as_str() {
                    "connect" => {
                        Self::handle_rtt_connect_command(command_line_split[1..].to_vec(), private);
                    }
                    "disconnect" => {
                        let _ = private
                            .interface_cmd_sender
                            .send(InterfaceCommand::Rtt(RttCommand::Disconnect));
                    }
                    "read" => {
                        Self::handle_rtt_read_command(
                            command_line_split[1..].to_vec(),
                            private,
                            &private.logger,
                        );
                    }
                    _ => {
                        error!(
                            private.logger,
                            "{}",
                            help::problem(
                                "rtt",
                                format!("Unknown subcommand \"{}\"", command_line_split[1])
                            )
                        );
                    }
                }
            }
            "ipsum" => {
                Self::handle_ipsum_command(command_line_split, private);
            }
            "connect" => {
                Self::handle_connect_command(command_line_split, private);
            }
            "disconnect" => {
                let disconn_cmd = match private.if_type {
                    InterfaceType::Serial => InterfaceCommand::Serial(SerialCommand::Disconnect),
                    InterfaceType::Rtt => InterfaceCommand::Rtt(RttCommand::Disconnect),
                };

                let _ = private.interface_cmd_sender.send(disconn_cmd);
            }
            "rename" => {
                let Some(name) = command_line_split.get(1) else {
                    error!(
                        private.logger,
                        "{}",
                        help::problem("rename", "Missing the name")
                    );
                    return;
                };

                match session::sanitize_name(name) {
                    Ok(name) => {
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::Rename(name));
                    }
                    Err(err) => error!(private.logger, "Cannot rename session: {}", err),
                }
            }
            "filter" => {
                // Show only received lines matching the pattern (like `grep`).
                // The pattern is a regex, which may contain spaces. No pattern
                // clears the filter, showing every message again.
                let pattern = command_line_split[1..].join(" ");

                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::SetFilter {
                        pattern,
                        exclude: false,
                    });
            }
            "mute" => {
                // Hide received lines matching the pattern (the inverse of
                // `!filter`, like `grep -v`). No pattern mutes everything.
                let pattern = command_line_split[1..].join(" ");

                let _ = private
                    .graphics_cmd_sender
                    .send(GraphicsCommand::SetFilter {
                        pattern,
                        exclude: true,
                    });
            }
            "flow" => match private.if_type {
                InterfaceType::Serial => {
                    Self::handle_flow_command(command_line_split, private);
                }
                InterfaceType::Rtt => {
                    error!(
                        private.logger,
                        "Flow control is only available for serial interfaces"
                    );
                }
            },
            "send_file" => {
                Self::handle_send_file_command(command_line_split, private);
            }
            "log" => {
                if command_line_split.len() < 3 {
                    error!(
                        private.logger,
                        "{}",
                        help::problem("log", "Missing the module and the level")
                    );
                    return;
                }

                let module = command_line_split[1].as_str();
                let log_level = match command_line_split[2].as_str() {
                    "debug" | "dbg" | "all" => LogLevel::Debug,
                    "info" | "inf" => LogLevel::Info,
                    "success" | "ok" => LogLevel::Success,
                    "warning" | "wrn" => LogLevel::Warning,
                    "error" | "err" => LogLevel::Error,
                    _ => {
                        error!(
                            private.logger,
                            "{}",
                            help::problem(
                                "log",
                                format!("Invalid log level \"{}\"", command_line_split[2])
                            )
                        );
                        return;
                    }
                };

                if module == "system" || module == "sys" {
                    let _ = private
                        .graphics_cmd_sender
                        .send(GraphicsCommand::SetLogLevel(log_level));
                } else {
                    let _ =
                        private
                            .plugin_engine_cmd_sender
                            .send(PluginEngineCommand::SetLogLevel {
                                plugin_name: module.to_string(),
                                log_level,
                            });
                }
            }
            "test" => {
                if command_line_split[1..] == ["stop"] {
                    private
                        .plugin_interrupt
                        .stop_suite
                        .store(true, Ordering::Relaxed);
                }
                let _ = private
                    .plugin_engine_cmd_sender
                    .send(PluginEngineCommand::RunTests {
                        args: command_line_split[1..].to_vec(),
                        report: None,
                    });
            }
            "plugin" => {
                let Some(subcommand) = command_line_split.get(1).map(String::as_str) else {
                    error!(
                        private.logger,
                        "{}",
                        help::problem("plugin", "Missing the subcommand")
                    );
                    return;
                };

                // `list` is the only subcommand that takes no argument.
                if subcommand == "list" {
                    let _ = private
                        .plugin_engine_cmd_sender
                        .send(PluginEngineCommand::ListInstalledPlugins);
                    return;
                }

                let Some(arg) = command_line_split.get(2).cloned() else {
                    error!(
                        private.logger,
                        "{}",
                        help::problem("plugin", format!("\"{}\" needs an argument", subcommand))
                    );
                    return;
                };

                match subcommand {
                    "load" | "reload" => {
                        let _ = private
                            .plugin_engine_cmd_sender
                            .send(PluginEngineCommand::LoadPlugin { filepath: arg });
                    }
                    "install" => {
                        let _ = private
                            .plugin_engine_cmd_sender
                            .send(PluginEngineCommand::InstallPlugin { filepath: arg });
                    }
                    "uninstall" => {
                        let _ = private
                            .plugin_engine_cmd_sender
                            .send(PluginEngineCommand::UninstallPlugin { plugin_name: arg });
                    }
                    "unload" => {
                        let _ = private
                            .plugin_engine_cmd_sender
                            .send(PluginEngineCommand::UnloadPlugin { plugin_name: arg });
                    }
                    _ => {
                        error!(
                            private.logger,
                            "{}",
                            help::problem(
                                "plugin",
                                format!("Unknown subcommand \"{}\"", subcommand)
                            )
                        );
                    }
                }
            }
            _ => {
                // `!<name>` alone: the commands of that plugin, or the error
                // for a name that is neither a plugin nor a command.
                if command_line_split.len() < 2 {
                    let _ =
                        private
                            .plugin_engine_cmd_sender
                            .send(PluginEngineCommand::PluginHelp {
                                plugin_name: command_line_split[0].clone(),
                            });
                    return;
                }

                let plugin_name = command_line_split[0].clone();
                let command = command_line_split[1].clone();
                let options = command_line_split
                    .get(2..)
                    .map(|v| v.to_vec())
                    .unwrap_or(vec![]);

                let _ = private
                    .plugin_engine_cmd_sender
                    .send(PluginEngineCommand::UserCommand {
                        plugin_name,
                        command,
                        options,
                    });
            }
        }
    }

    /// `!help`: every command; `!help <name>`: one built-in command, or else
    /// the commands of the loaded plugin of that name. A built-in wins over a
    /// plugin of the same name, as it does when the command is run.
    fn show_help(topic: Option<&str>, private: &InputsConnections) {
        let Some(topic) = topic else {
            for line in help::overview() {
                info!(private.logger, "{}", line);
            }
            return;
        };
        let topic = topic.strip_prefix('!').unwrap_or(topic);

        if let Some(command) = help::find(topic) {
            for line in help::detail(command) {
                info!(private.logger, "{}", line);
            }
        } else {
            let _ = private
                .plugin_engine_cmd_sender
                .send(PluginEngineCommand::PluginHelp {
                    plugin_name: topic.to_string(),
                });
        }
    }

    fn handle_ipsum_command(command_line_split: Vec<String>, private: &InputsConnections) {
        let n_words = rand::thread_rng().gen_range(10..=100);
        let split_size = rand::thread_rng().gen_range(20..=80);
        let ipsum = lipsum(n_words);
        let ipsum = ipsum
            .chars()
            .collect::<Vec<char>>()
            .chunks(split_size)
            .map(|chunk| chunk.iter().collect::<String>())
            .collect::<Vec<String>>()
            .join("\r\n");

        let has_special_chars = command_line_split.iter().any(|s| s == "--sp");
        let has_ansi_colors = command_line_split.iter().any(|s| s == "--ansi");
        let mode = command_line_split
            .get(1)
            .map(|s| s.as_str())
            .unwrap_or("rx");

        let ipsum = if has_special_chars {
            ipsum
                .chars()
                .map(|c| {
                    let outcome = rand::random::<f32>();
                    if outcome <= 0.01 {
                        rand::random::<u8>() as char
                    } else {
                        c
                    }
                })
                .collect::<String>()
        } else {
            ipsum
        };

        let ipsum = if has_ansi_colors {
            let colors = [
                "\x1b[31m", // Red
                "\x1b[32m", // Green
                "\x1b[33m", // Yellow
                "\x1b[34m", // Blue
                "\x1b[35m", // Magenta
                "\x1b[36m", // Cyan
                "\x1b[37m", // White
            ];

            let mut rng = rand::thread_rng();

            ipsum
                .lines()
                .map(|line| {
                    let mut positions = line.char_indices().map(|(i, _)| i).collect::<Vec<_>>();
                    positions.push(line.len());

                    let chars = positions.len().saturating_sub(1);
                    if chars < 2 {
                        return line.to_string();
                    }

                    let start_char = rng.gen_range(0..chars - 1);
                    let end_char = rng.gen_range(start_char + 1..=chars);

                    let start = positions[start_char];
                    let end = positions[end_char];

                    let colored_line = &line[start..end];
                    let (left, line, right) = (&line[..start], colored_line, &line[end..]);
                    let color = colors.choose(&mut rng).unwrap_or(&"\x1b[37m");

                    format!("{}{}{}{}{}", left, color, line, "\x1b[0m", right)
                })
                .collect::<Vec<String>>()
                .join("\r\n")
        } else {
            ipsum
        };

        match mode {
            "err" => {
                for line in ipsum.lines() {
                    error!(private.logger, "{}", line);
                }
            }
            "warn" => {
                for line in ipsum.lines() {
                    warning!(private.logger, "{}", line);
                }
            }
            "ok" => {
                for line in ipsum.lines() {
                    success!(private.logger, "{}", line);
                }
            }
            "inf" => {
                for line in ipsum.lines() {
                    info!(private.logger, "{}", line);
                }
            }
            "dbg" => {
                for line in ipsum.lines() {
                    debug!(private.logger, "{}", line);
                }
            }
            "rx" => {
                let timestamp = Local::now();
                for line in ipsum.lines() {
                    let message = format!("{}\r\n", line);
                    private.rx_channel.produce(Arc::new(TimedBytes {
                        timestamp,
                        message: message.into_bytes(),
                    }));
                }
            }
            "tx" => {
                let timestamp = Local::now();
                for line in ipsum.lines() {
                    let message = format!("{}\r\n", line);
                    private.tx.produce(Arc::new(TimedBytes {
                        timestamp,
                        message: message.into_bytes(),
                    }));
                }
            }
            _ => {
                error!(
                    private.logger,
                    "Invalid mode for \"!ipsum\" command. Valid modes are: rx, tx, dbg, inf, ok, warn, err"
                );
            }
        }
    }

    pub fn task(
        shared: Arc<RwLock<InputsShared>>,
        mut private: InputsConnections,
        quit: Receiver<()>,
    ) {
        {
            let mut sw = shared.write().expect("Cannot get input lock for write");
            Self::set_hint(&mut sw.current_hint, &private.hints);
            // Headless starts in raw passthrough; the TUI starts in the command
            // bar (`raw` stays its `Default` of `false`).
            sw.raw = private.headless;
        }

        // Input arrives from one merged channel fed by up to two sources: the
        // keyboard (via crossterm) and/or stdin (raw bytes decoded into keys).
        // Both converge on `handle_key_input`, so `Ctrl+K`, `@tag`, `$hex` and
        // arrows behave identically whether typed or piped in. See
        // `spawn_input_sources`.
        let evt_receiver = Self::spawn_input_sources(private.tx.clone());

        // Every input source ending (stdin at EOF, no keyboard) quits the app,
        // except in a `--test` run, which waits for its suite.
        loop {
            if quit.try_recv().is_ok() {
                break;
            }
            let evt = match evt_receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(evt) => evt,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    if private.stay_after_input_ends {
                        let _ = quit.recv();
                    }
                    break;
                }
            };

            match evt {
                event::Event::FocusGained => {}
                event::Event::FocusLost => {}
                event::Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if let LoopStatus::Break =
                        Self::handle_key_input(&mut private, shared.clone(), key)
                    {
                        break;
                    }
                }
                event::Event::Mouse(mouse_evt) => match mouse_evt.kind {
                    event::MouseEventKind::ScrollUp
                        if mouse_evt.modifiers == KeyModifiers::CONTROL =>
                    {
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ScrollLeft);
                    }
                    event::MouseEventKind::ScrollDown
                        if mouse_evt.modifiers == KeyModifiers::CONTROL =>
                    {
                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ScrollRight);
                    }
                    event::MouseEventKind::ScrollDown => {
                        let point = ScreenPosition {
                            x: mouse_evt.column,
                            y: mouse_evt.row,
                        };

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ScrollDown(point));
                    }
                    event::MouseEventKind::ScrollUp => {
                        let point = ScreenPosition {
                            x: mouse_evt.column,
                            y: mouse_evt.row,
                        };

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ScrollUp(point));
                    }
                    event::MouseEventKind::Down(MouseButton::Left) => {
                        let point = ScreenPosition {
                            x: mouse_evt.column,
                            y: mouse_evt.row,
                        };

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::Click(point));
                    }
                    event::MouseEventKind::Drag(MouseButton::Left) => {
                        let point = ScreenPosition {
                            x: mouse_evt.column,
                            y: mouse_evt.row,
                        };

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::Move(point));
                    }
                    event::MouseEventKind::Down(MouseButton::Right) => {
                        let point = ScreenPosition {
                            x: mouse_evt.column,
                            y: mouse_evt.row,
                        };

                        let _ = private
                            .graphics_cmd_sender
                            .send(GraphicsCommand::ToggleBookmark(point));
                    }
                    _ => {}
                },
                event::Event::Paste(data) => {
                    Self::handle_paste(&mut private, shared.clone(), data);
                }
                event::Event::Resize(_, _) => {}
                _ => continue,
            }

            let _ = private.graphics_cmd_sender.send(GraphicsCommand::Redraw);
        }

        // Reached on an explicit quit (`LoopStatus::Break`) or when every input
        // source is exhausted: broadcast shutdown to the other tasks.
        private
            .plugin_interrupt
            .exiting
            .store(true, Ordering::Relaxed);
        let _ = private
            .plugin_engine_cmd_sender
            .send(PluginEngineCommand::Exit);
        let exit_cmd = match private.if_type {
            InterfaceType::Serial => InterfaceCommand::Serial(SerialCommand::Exit),
            InterfaceType::Rtt => InterfaceCommand::Rtt(RttCommand::Exit),
        };
        let _ = private.interface_cmd_sender.send(exit_cmd);
        let _ = private.graphics_cmd_sender.send(GraphicsCommand::Exit);
    }

    /// Spawn the input source thread(s) and return the merged event channel.
    ///
    /// Exactly one source is the **controller** — its keys go through the full
    /// `handle_key_input` treatment (command bar, `Ctrl+K`, `$hex`, `@tags`).
    /// A second, keyboard-plus-pipe case adds a **data channel** whose bytes go
    /// straight to the wire and never touch the command bar, so the two streams
    /// cannot fight over one shared mode:
    ///
    /// - **stdin is a terminal** — stdin *is* the keyboard. crossterm parses it
    ///   as the controller (full event set: keys, mouse, paste, resize).
    /// - **stdin is a pipe and `/dev/tty` is reachable** — a user is at the
    ///   keyboard *and* a program feeds stdin. The keyboard (`/dev/tty`) is the
    ///   controller; the piped stdin is a raw passthrough data channel to the
    ///   wire. This is what stops stdin's bytes from closing the keyboard's
    ///   `Ctrl+K` command bar.
    /// - **stdin is a pipe with no terminal** — a detached/agent invocation.
    ///   stdin is the sole controller (its `Ctrl+K` etc. drive the command bar),
    ///   and its EOF closes the channel, which shuts the app down.
    fn spawn_input_sources(tx: Producer<Arc<TimedBytes>>) -> Receiver<event::Event> {
        let (evt_sender, evt_receiver) = channel::<event::Event>();

        if std::io::stdin().is_terminal() {
            Self::spawn_crossterm_source(evt_sender);
        } else {
            match File::open("/dev/tty") {
                Ok(tty) => {
                    Self::spawn_byte_source(tty, evt_sender); // keyboard = controller
                    Self::spawn_data_channel(std::io::stdin(), tx); // stdin = raw data
                }
                Err(_) => Self::spawn_byte_source(std::io::stdin(), evt_sender), // stdin = controller
            }
        }

        evt_receiver
    }

    /// Keyboard source: crossterm parses the terminal into full `Event`s.
    fn spawn_crossterm_source(evt_sender: Sender<event::Event>) {
        std::thread::spawn(move || {
            // `event::read()` yields `Err` when the reader is unavailable or the
            // terminal closes, which ends the loop and retires this source.
            while let Ok(evt) = event::read() {
                if evt_sender.send(evt).is_err() {
                    break;
                }
            }
        });
    }

    /// Raw-byte source (stdin pipe or `/dev/tty`): read bytes and decode them
    /// into key events. Only key events are produced — no mouse/paste/resize.
    fn spawn_byte_source(mut reader: impl Read + Send + 'static, evt_sender: Sender<event::Event>) {
        std::thread::spawn(move || {
            let mut decoder = key_decode::KeyDecoder::new();
            let mut buf = [0u8; 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        for key in decoder.flush() {
                            if evt_sender.send(event::Event::Key(key)).is_err() {
                                return;
                            }
                        }
                        break; // EOF
                    }
                    Ok(n) => {
                        for key in decoder.feed(&buf[..n]) {
                            if evt_sender.send(event::Event::Key(key)).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    /// Raw passthrough data channel: forward a reader's bytes straight to the
    /// wire (`tx`), verbatim and mode-agnostic. Used for the piped stdin when a
    /// keyboard is also present, so streamed data reaches the device without
    /// ever going through the keyboard-owned command bar. No decoding — arbitrary
    /// bytes (including binary) pass through unchanged. EOF just ends this
    /// channel; it does not quit the app (the keyboard is still live).
    fn spawn_data_channel(mut reader: impl Read + Send + 'static, tx: Producer<Arc<TimedBytes>>) {
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => tx.produce(Arc::new(TimedBytes {
                        timestamp: Local::now(),
                        message: buf[..n].to_vec(),
                    })),
                    Err(_) => break,
                }
            }
        });
    }

    fn set_hint(current_hint: &mut Option<String>, hints: &[&'static str]) {
        *current_hint = Some(hints.choose(&mut rand::thread_rng()).unwrap().to_string());
    }

    fn replace_hex_sequence(command_line: String) -> Vec<u8> {
        let mut output = vec![];
        let mut in_hex_seq = false;
        let valid = "0123456789abcdefABCDEF,_-. ";
        let mut hex_shift = 0;
        let mut hex_val = None;
        let mut chars = command_line.chars().peekable();

        while let Some(c) = chars.next() {
            if !in_hex_seq {
                if c == '$' {
                    // `$$` is the escape for a literal `$`: without it there is
                    // no way to send a dollar sign, since a lone `$` is always
                    // eaten as a hex marker.
                    if chars.next_if_eq(&'$').is_some() {
                        output.push(b'$');
                        continue;
                    }

                    in_hex_seq = true;
                    hex_shift = 0;
                    hex_val = Some(0);
                    continue;
                }

                output.push(c as u8);
            } else {
                if c == '$' {
                    // A `$` while already inside a hex sequence: flush a pending
                    // single nibble (if any) first, so the bytes stay ordered.
                    // `hex_shift == 4` means exactly one nibble is buffered; a bare
                    // `$` (hex_val still the Some(0) start sentinel) must not emit a byte.
                    if hex_shift == 4
                        && let Some(hex) = hex_val.take()
                    {
                        output.push(hex);
                    }
                    hex_shift = 0;

                    // `$$` still escapes a literal `$` here, and ends the hex
                    // sequence: the user typed a text character, so what follows
                    // is text again. A lone `$` just starts another sequence.
                    if chars.next_if_eq(&'$').is_some() {
                        output.push(b'$');
                        in_hex_seq = false;
                    }

                    continue;
                }

                if !valid.contains(c) {
                    // Flush a pending single nibble before the terminating char
                    // so the bytes stay ordered (e.g. "$1x" -> 0x01 then 'x'),
                    // and reset so the end-of-input flush won't re-emit it.
                    if hex_shift == 4
                        && let Some(hex) = hex_val.take()
                    {
                        output.push(hex);
                    }
                    hex_shift = 0;
                    in_hex_seq = false;
                    output.push(c as u8);
                    continue;
                }

                match c {
                    '0'..='9' => {
                        *hex_val.get_or_insert(0) <<= hex_shift;
                        *hex_val.get_or_insert(0) |= c as u8 - b'0';
                    }
                    'a'..='f' => {
                        *hex_val.get_or_insert(0) <<= hex_shift;
                        *hex_val.get_or_insert(0) |= c as u8 - b'a' + 0x0a;
                    }
                    'A'..='F' => {
                        *hex_val.get_or_insert(0) <<= hex_shift;
                        *hex_val.get_or_insert(0) |= c as u8 - b'A' + 0x0A;
                    }
                    _ => {
                        // Separator (`,_-. ` or space): flush a pending single
                        // nibble only, never the Some(0) sequence-start sentinel.
                        if hex_shift == 4
                            && let Some(hex) = hex_val.take()
                        {
                            output.push(hex);
                        }
                        hex_shift = 0;
                        continue;
                    }
                }

                if hex_shift == 0 {
                    hex_shift = 4;
                } else {
                    if let Some(hex) = hex_val.take() {
                        output.push(hex);
                    }
                    hex_shift = 0;
                }
            }
        }

        // Flush a trailing single nibble (e.g. "$1" -> 0x01). `hex_shift == 4`
        // guards against emitting a byte for a sequence that parsed no nibble
        // (e.g. a trailing `$`, or `$x` where `x` terminates the sequence).
        if hex_shift == 4
            && let Some(hex) = hex_val.take()
        {
            output.push(hex);
        }

        output
    }

    fn replace_tag_sequence(command_line: String, tag_list: &TagList) -> String {
        let mut res = String::with_capacity(command_line.len());

        for item in command_line.to_special_char(|string| tag_list.tag_filter(string)) {
            match item {
                SpecialCharItem::Plain(s) => {
                    res.push_str(&s);
                }
                SpecialCharItem::Special(s, _column) => {
                    let tag_value = tag_list.get_tagged_key(&s);
                    res.push_str(&tag_value);
                }
            }
        }

        res
    }

    fn update_tag_list(sw: &mut InputsShared, private: &mut InputsConnections) {
        let (buffer, cursor) = if sw.mode == InputMode::Normal {
            (&sw.command_line, sw.cursor)
        } else {
            (&sw.search_buffer, sw.search_cursor)
        };

        if let Err(err) = sw.tag_list.reload() {
            if !private.has_tag_failed {
                error!(private.logger, "Failed to reload tag list: {}", err);
                private.has_tag_failed = true;
                sw.tag_list.full_clear();
            }
            return;
        }

        private.has_tag_failed = false;

        sw.tag_list.update_pattern(buffer, cursor);
        sw.tag_list.update_autocomplete_list();
    }
}

impl InputsConnections {
    // One argument per channel end or setting `main` wires in; bundling them
    // would only move the same list into a struct literal.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        logger: Logger,
        tx: Producer<Arc<TimedBytes>>,
        graphics_cmd_sender: Sender<GraphicsCommand>,
        interface_cmd_sender: Sender<InterfaceCommand>,
        plugin_engine_cmd_sender: Sender<PluginEngineCommand>,
        rx_channel: Producer<Arc<TimedBytes>>,
        if_type: InterfaceType,
        headless: bool,
        keymap: Keymap,
        save_history: bool,
        plugin_interrupt: Arc<PluginInterrupt>,
        stay_after_input_ends: bool,
    ) -> Self {
        // With `save_commands = false` the history never touches the disk —
        // not even to load the entries of earlier runs.
        let history = if !save_history {
            AnyHistory::Base(History::new())
        } else {
            match PersistHistory::new(".scope_history") {
                Ok(h) => AnyHistory::Persist(h),
                Err(err) => {
                    warning!(
                        logger,
                        "History persistence failed. Using in-memory fallback [{}]",
                        err
                    );
                    AnyHistory::Base(History::new())
                }
            }
        };
        Self {
            logger,
            tx,
            graphics_cmd_sender,
            interface_cmd_sender,
            plugin_engine_cmd_sender,
            plugin_interrupt,
            stay_after_input_ends,
            hints: vec![
                "Type @ to place a tag",
                "Type $ to start a hex sequence",
                "Type !help to list the commands, or !help <command> for one",
                "Type !rename <name> to rename the session record",
                "Type !filter <pattern> to show only matching received messages",
                "Type !mute <pattern> to hide matching received messages",
                "Type !send_file <path> to stream a file to the device",
                "Type here and hit <Enter> to send the text",
            ],
            history,
            rx_channel,
            has_tag_failed: false,
            if_type,
            headless,
            keymap,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InputsTask;
    use crossterm::event::KeyModifiers as M;

    #[test]
    fn char_typing_swallows_lone_ctrl_or_alt() {
        // A lone Ctrl+ or Alt+ combo is a (possibly unbound) shortcut, not text.
        assert!(!InputsTask::char_is_literal_text(M::CONTROL));
        assert!(!InputsTask::char_is_literal_text(M::ALT));
        assert!(!InputsTask::char_is_literal_text(M::CONTROL | M::SHIFT));
        assert!(!InputsTask::char_is_literal_text(M::ALT | M::SHIFT));
    }

    #[test]
    fn char_typing_keeps_plain_shift_and_altgr() {
        // Plain, Shift (uppercase), and AltGr (Ctrl+Alt on Windows) are text.
        assert!(InputsTask::char_is_literal_text(M::NONE));
        assert!(InputsTask::char_is_literal_text(M::SHIFT));
        assert!(InputsTask::char_is_literal_text(M::CONTROL | M::ALT));
        assert!(InputsTask::char_is_literal_text(
            M::CONTROL | M::ALT | M::SHIFT
        ));
    }

    #[test]
    fn test_rhs_one() {
        let res = InputsTask::replace_hex_sequence("$61".to_string());

        assert_eq!(&res, b"a");
    }

    #[test]
    fn test_rhs_two_no_sep() {
        let res = InputsTask::replace_hex_sequence("$6161".to_string());

        assert_eq!(&res, b"aa");
    }

    #[test]
    fn test_rhs_two_comma() {
        let res = InputsTask::replace_hex_sequence("$61,61".to_string());

        assert_eq!(&res, b"aa");
    }

    #[test]
    fn test_all_bytes() {
        let mut command_line = "$".to_string();
        let mut expected = vec![];
        for b in 0u8..=0xff {
            command_line.push_str(&format!("{:02x},", b));
            expected.push(b);
        }
        for b in 0u8..=0xff {
            command_line.push_str(&format!("{:02X},", b));
            expected.push(b);
        }

        let res = InputsTask::replace_hex_sequence(command_line.clone());
        let mut it = res.iter().enumerate();

        for (i, b) in &mut it {
            assert_eq!(*b, i as u8);
        }
        for (i, b) in it {
            assert_eq!(*b, i as u8);
        }

        assert_eq!(&res, &expected);
    }

    #[test]
    fn test_rhs_two_dollar_no_sep() {
        let res = InputsTask::replace_hex_sequence("$01$02".to_string());

        assert_eq!(&res, &[0x01, 0x02]);
    }

    #[test]
    fn test_rhs_two_dollar_space() {
        let res = InputsTask::replace_hex_sequence("$01 $02".to_string());

        assert_eq!(&res, &[0x01, 0x02]);
    }

    #[test]
    fn test_rhs_dollar_single_nibble() {
        let res = InputsTask::replace_hex_sequence("$1$2".to_string());

        assert_eq!(&res, &[0x01, 0x02]);
    }

    #[test]
    fn test_rhs_double_dollar_is_a_literal_dollar() {
        let res = InputsTask::replace_hex_sequence("$$".to_string());

        assert_eq!(&res, b"$");
    }

    #[test]
    fn test_rhs_double_dollar_ends_the_hex_mode() {
        // `$$` is a text character, so `01` after it is text too.
        let res = InputsTask::replace_hex_sequence("$$01".to_string());

        assert_eq!(&res, b"$01");
    }

    #[test]
    fn test_rhs_double_dollar_inside_text() {
        let res = InputsTask::replace_hex_sequence("cost: $$5.00".to_string());

        assert_eq!(&res, b"cost: $5.00");
    }

    #[test]
    fn test_rhs_double_dollar_pairs_are_independent() {
        let res = InputsTask::replace_hex_sequence("$$$$".to_string());

        assert_eq!(&res, b"$$");
    }

    #[test]
    fn test_rhs_escaped_dollar_then_hex_sequence() {
        // The third `$` opens a fresh hex sequence.
        let res = InputsTask::replace_hex_sequence("$$$41".to_string());

        assert_eq!(&res, &[b'$', 0x41]);
    }

    #[test]
    fn test_rhs_double_dollar_after_hex_byte() {
        // Inside a sequence, `$$` still escapes and drops back to text mode.
        let res = InputsTask::replace_hex_sequence("$41$$41".to_string());

        assert_eq!(&res, b"A$41");
    }

    #[test]
    fn test_rhs_double_dollar_flushes_pending_nibble_first() {
        let res = InputsTask::replace_hex_sequence("$1$$".to_string());

        assert_eq!(&res, &[0x01, b'$']);
    }

    #[test]
    fn test_rhs_lone_dollar_emits_nothing() {
        let res = InputsTask::replace_hex_sequence("$".to_string());

        assert!(res.is_empty());
    }

    #[test]
    fn test_rhs_dollar_then_terminator() {
        // `x` terminates the sequence; no spurious trailing 0x00.
        let res = InputsTask::replace_hex_sequence("$x".to_string());

        assert_eq!(&res, b"x");
    }

    #[test]
    fn test_rhs_leading_separator_no_zero_byte() {
        let res = InputsTask::replace_hex_sequence("$ 01".to_string());

        assert_eq!(&res, &[0x01]);
    }

    #[test]
    fn test_rhs_pending_nibble_before_terminator_stays_ordered() {
        // The pending nibble must precede the terminating char, not trail it.
        let res = InputsTask::replace_hex_sequence("$1x".to_string());

        assert_eq!(&res, &[0x01, b'x']);
    }

    #[test]
    fn test_rhs_full_byte_before_terminator() {
        let res = InputsTask::replace_hex_sequence("$01x".to_string());

        assert_eq!(&res, &[0x01, b'x']);
    }
}
