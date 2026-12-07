#![deny(warnings)]

extern crate core;

mod completion;
mod graphics;
mod infra;
mod inputs;
mod interfaces;
mod list;
mod plugin;
mod selector;

use crate::infra::tags::TagList;
use crate::interfaces::rtt_if::{ControlBlock, RttCommand, RttConnections, RttSetup};
use crate::interfaces::serial_if::SerialCommand;
use crate::interfaces::{InterfaceCommand, InterfaceTask, InterfaceType};
use clap::{CommandFactory, Parser, Subcommand, ValueHint};
use clap_complete::aot::Shell;
use clap_complete::{ArgValueCandidates, ArgValueCompleter, CompleteEnv};
use graphics::graphics_task::{GraphicsConnections, GraphicsTask};
use graphics::screen::HexFormat;
use graphics::theme::{self, Theme};
use infra::config::{Autosave, Config};
use infra::logger::{LogLevel, Logger};
use infra::mpmc::Channel;
use infra::session;
use infra::task::Shared;
use inputs::inputs_task::{InputsConnections, InputsTask};
use inputs::keymap::Keymap;
use interfaces::InterfaceShared;
use interfaces::serial_if::{SerialConnections, SerialSetup};
use list::list_serial_ports;
use plugin::PluginInterrupt;
use plugin::engine::{PluginEngine, PluginEngineCommand, PluginEngineConnections, SuiteReport};
use std::io::{IsTerminal, stdin, stdout};
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

// Deep enough that a session rarely reaches the point where the lines being
// read are themselves the ones being evicted, which is the one thing a frozen
// viewport cannot hold on to (issue #218). The depth costs memory, not
// throughput: evicting a line is a `VecDeque::pop_front` plus a re-index of the
// lines left, and a 30k-line flood measured the same at 2000 and at 20000.
const DEFAULT_CAPACITY: usize = 20_000;
const DEFAULT_TAG_FILE: &str = "tags.yml";

#[derive(Parser)]
// The name is spelled out because `clap_derive` would otherwise take it from
// `CARGO_PKG_NAME` (`scope-monitor`), and the completion scripts would then be
// registered for a command nobody runs — see `Commands::Completions`.
#[command(name = "scope", author, version, about, long_about = None)]
#[command(after_help = "Tip: run `scope completions --help` to enable <Tab> \
completion for scope in your shell.")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    /// Number of scrollback lines kept in memory. Falls back to `capacity` in
    /// config.toml, then to 20000.
    #[clap(short, long)]
    capacity: Option<usize>,
    /// Path to the YAML file whose entries resolve `@name` tags typed in the
    /// command bar. Falls back to `tag_file` in config.toml, then to `tags.yml`.
    /// Used verbatim: `~` and environment variables are not expanded.
    #[clap(short, long, value_hint = ValueHint::FilePath)]
    tag_file: Option<PathBuf>,
    /// Polling latency in microseconds, clamped to 0..=100000. Defaults to 100;
    /// 0 yields the thread instead of sleeping.
    #[clap(short, long)]
    latency: Option<u64>,
    /// Base name for the session record file. Defaults to a timestamp.
    #[clap(short, long)]
    name: Option<String>,
    /// Run without the TUI: a transparent stdin/stdout bridge to the wire.
    /// Received bytes print straight to stdout; typed keys are sent raw. Hit
    /// Ctrl+K for the scope command bar (Esc returns to the bridge); quit with
    /// Ctrl+K then Ctrl+Q, or the !exit command.
    #[clap(long)]
    headless: bool,
    /// Load a Lua plugin at start-up, as `!plugin load` does. Repeat it to load
    /// several.
    #[clap(long = "plugin", value_name = "FILE", value_hint = ValueHint::FilePath)]
    plugins: Vec<PathBuf>,
    /// Run a test suite at start-up, as `!test` does (e.g. `--test modem` or
    /// `--test "modem cops"`), then quit. The exit code is 0 when no test
    /// failed, 3 when one did, and 4 when the suite did not run to its end; 1
    /// is a failed start-up and 2 a wrong argument, as without `--test`.
    #[clap(long, value_name = "SUITE")]
    test: Option<String>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Open a serial port. Without arguments, pick one interactively.
    Serial {
        /// Serial port to open, e.g. /dev/ttyUSB0 or COM3. Run `scope list` to
        /// see what is available. `sim` opens a device simulated by a plugin.
        #[clap(add = ArgValueCompleter::new(completion::serial_ports))]
        port: Option<String>,
        /// Baud rate to open the port at, e.g. 115200.
        #[clap(add = ArgValueCandidates::new(completion::baud_rates))]
        baudrate: Option<u32>,
    },
    /// List the available serial ports.
    List {
        /// Show one table row per USB port with its serial number, PID, VID and
        /// manufacturer. Non-USB ports are omitted from this view.
        #[clap(short, long)]
        verbose: bool,
    },
    /// Connect to a BLE device (not yet implemented).
    Ble {
        /// Advertised name of the BLE device to connect to.
        name_device: String,
        /// ATT MTU to negotiate with the device.
        mtu: u32,
    },
    /// Attach to an RTT target via probe-rs. Without arguments, pick one
    /// interactively.
    Rtt {
        /// Target chip name as probe-rs spells it, e.g. STM32F303.
        #[clap(add = ArgValueCompleter::new(completion::rtt_targets))]
        target: Option<String>,
        /// RTT channel to attach to. Defaults to 0.
        channel_num: Option<usize>,
        /// Firmware ELF to read the `_SEGGER_RTT` symbol from, so the control
        /// block is found without scanning the target. Re-read on every
        /// attach, so re-flashing a build that moved the block just works.
        #[clap(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        elf: Option<PathBuf>,
        /// Address of the RTT control block, e.g. 0x20200410. Skips scanning
        /// (and the ELF) entirely; use it when the placement is unusual and no
        /// ELF is at hand.
        #[clap(long, value_name = "ADDR", value_parser = selector::parse_address,
               conflicts_with = "elf")]
        addr: Option<u64>,
        /// Probe clock in kHz. Defaults to 4000.
        #[clap(long, value_name = "KHZ",
               add = ArgValueCandidates::new(completion::probe_speeds))]
        speed: Option<u32>,
    },
    /// Print a shell completion script for `scope` to stdout.
    ///
    /// Install it once so that `scope se<TAB>` completes to `scope serial` and
    /// `scope serial <TAB>` offers the serial ports plugged in right now (the
    /// script asks `scope` itself on every Tab, so it never goes stale):
    ///
    ///   bash        scope completions bash > ~/.local/share/bash-completion/completions/scope
    ///               (macOS: write it to a file and `source` that from ~/.bash_profile)
    ///   zsh         scope completions zsh > ~/.zfunc/_scope
    ///               (~/.zshrc needs `fpath=(~/.zfunc $fpath)` before `compinit`)
    ///   fish        scope completions fish > ~/.config/fish/completions/scope.fish
    ///   powershell  scope completions powershell >> $PROFILE
    ///
    /// Then restart your shell. See the README for the full instructions.
    #[command(verbatim_doc_comment)]
    Completions {
        /// Shell to generate the completion script for.
        #[clap(value_enum)]
        shell: Shell,
    },
}

/// The settings `app_serial` and `app_rtt` share, each already resolved as
/// CLI flag > config.toml > built-in default.
struct AppSettings {
    capacity: usize,
    tag_file: PathBuf,
    latency: u64,
    name: Option<String>,
    headless: bool,
    keymap: Keymap,
    autosave: Autosave,
    hex_format: HexFormat,
    plugins: Vec<PathBuf>,
    test: Option<Vec<String>>,
}

fn app_serial(
    settings: AppSettings,
    port: Option<String>,
    baudrate: Option<u32>,
) -> Result<i32, String> {
    let AppSettings {
        capacity,
        tag_file,
        latency,
        name,
        headless,
        keymap,
        autosave,
        hex_format,
        plugins,
        test,
    } = settings;
    let tag_list = TagList::new(tag_file.clone()).map_err(|err| {
        format!(
            "Failed to read or parse tag file at {}: {}",
            tag_file.display(),
            err
        )
    })?;

    let (logger, logger_receiver) = Logger::new("main".to_string());
    let mut tx_channel = Channel::default();
    let mut rx_channel = Channel::default();

    let mut tx_channel_consumers = (0..3)
        .map(|_| tx_channel.new_consumer())
        .collect::<Vec<_>>();
    let mut rx_channel_consumers = (0..2)
        .map(|_| rx_channel.new_consumer())
        .collect::<Vec<_>>();

    let rx_channel = Arc::new(rx_channel);
    let tx_channel = Arc::new(tx_channel);

    let (serial_if_cmd_sender, serial_if_cmd_receiver) = channel();
    let (inputs_cmd_sender, inputs_cmd_receiver) = channel();
    let (graphics_cmd_sender, graphics_cmd_receiver) = channel();
    let (plugin_engine_cmd_sender, plugin_engine_cmd_receiver) = channel();

    let _ = serial_if_cmd_sender.send(InterfaceCommand::Serial(SerialCommand::Setup(
        SerialSetup {
            port,
            baudrate,
            ..SerialSetup::default()
        },
    )));

    let serial_connections = SerialConnections::new(
        logger.clone().with_source("serial".to_string()),
        tx_channel_consumers.pop().unwrap(),
        rx_channel.clone().new_producer(),
        plugin_engine_cmd_sender.clone(),
        latency,
        headless,
    );
    let plugin_interrupt = Arc::new(PluginInterrupt::default());
    let inputs_connections = InputsConnections::new(
        logger.clone().with_source("inputs".to_string()),
        tx_channel.clone().new_producer(),
        graphics_cmd_sender.clone(),
        serial_if_cmd_sender.clone(),
        plugin_engine_cmd_sender.clone(),
        rx_channel.clone().new_producer(),
        InterfaceType::Serial,
        headless,
        keymap,
        autosave.commands,
        plugin_interrupt.clone(),
        test.is_some(),
    );

    let serial_if = InterfaceTask::spawn_serial_interface(
        serial_connections,
        serial_if_cmd_sender.clone(),
        serial_if_cmd_receiver,
        SerialSetup::default(),
    );
    let serial_shared = serial_if.shared_ref();

    let plugin_engine_connections = PluginEngineConnections::new(
        logger.clone().with_source("plugin".to_string()),
        tx_channel.new_producer(),
        tx_channel_consumers.pop().unwrap(),
        rx_channel_consumers.pop().unwrap(),
        serial_shared,
        latency,
        InterfaceType::Serial,
        serial_if_cmd_sender,
        graphics_cmd_sender.clone(),
        plugin::engine::plugins_dir(),
        plugin_interrupt,
    );

    let inputs_quit = inputs_cmd_sender.clone();
    let inputs_task = InputsTask::spawn_inputs_task(
        inputs_connections,
        inputs_cmd_sender,
        inputs_cmd_receiver,
        tag_list,
    );

    let inputs_shared = inputs_task.shared_ref();

    // The display task fills the same slot in both modes (same GraphicsCommand
    // channel, same tx/rx consumers), so the rest of the wiring is identical.
    let display = if headless {
        let headless_connections = graphics::headless::HeadlessConnections::new(
            logger_receiver,
            tx_channel_consumers.pop().unwrap(),
            rx_channel_consumers.pop().unwrap(),
            inputs_shared,
            latency,
        );
        graphics::headless::spawn_headless_task(
            headless_connections,
            graphics_cmd_sender,
            graphics_cmd_receiver,
        )
    } else {
        let serial_shared = serial_if.shared_ref();
        let storage_base_filename = session::record_filename(name.as_deref());
        let graphics_config = graphics::graphics_task::GraphicsConfig {
            storage_base_filename,
            capacity,
            latency,
            save_backup: autosave.backup,
            hex_format,
        };
        let graphics_connections = GraphicsConnections::new(
            logger.clone().with_source("graphics".to_string()),
            logger_receiver,
            tx_channel_consumers.pop().unwrap(),
            rx_channel_consumers.pop().unwrap(),
            inputs_shared,
            serial_shared,
            graphics_config,
        );
        GraphicsTask::spawn_graphics_task(
            graphics_connections,
            graphics_cmd_sender,
            graphics_cmd_receiver,
        )
    };
    let start_up = plugin_engine_cmd_sender.clone();
    let plugin_engine = PluginEngine::spawn_plugin_engine(
        plugin_engine_connections,
        plugin_engine_cmd_sender,
        plugin_engine_cmd_receiver,
    );

    let run = start_up_run(
        &plugins,
        test,
        &start_up,
        &serial_if.shared_ref(),
        &inputs_quit,
        &logger,
    );

    serial_if.join();
    inputs_task.join();
    display.join();
    plugin_engine.join();

    Ok(finish_run(run))
}

/// The exit codes of a `--test` run, apart from those of a failed start-up (1)
/// and of a wrong argument (2).
const TEST_FAILED: i32 = 3;
const SUITE_CUT_SHORT: i32 = 4;

/// How long a `--test` run waits for the interface to connect before it starts
/// the suite anyway (its calls to the device then fail with "disconnected").
const TEST_CONNECT_WAIT: Duration = Duration::from_secs(10);

/// Loads the `--plugin` files and, with `--test`, runs the suite to its end
/// and then quits the app. Returns how the suite ended.
fn start_up_run(
    plugins: &[PathBuf],
    test: Option<Vec<String>>,
    engine: &Sender<PluginEngineCommand>,
    interface: &Shared<InterfaceShared>,
    inputs_quit: &Sender<()>,
    logger: &Logger,
) -> Option<SuiteReport> {
    for plugin in plugins {
        let _ = engine.send(PluginEngineCommand::LoadPlugin {
            filepath: plugin.to_string_lossy().into_owned(),
        });
    }

    let args = test?;

    let deadline = Instant::now() + TEST_CONNECT_WAIT;
    while interfaces::is_trying_to_connect(interface) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    let (report, outcome) = channel();
    let _ = engine.send(PluginEngineCommand::RunTests {
        args,
        report: Some(report),
    });
    let outcome = outcome.recv().unwrap_or(SuiteReport::NotRun);
    if let SuiteReport::NotRun = outcome {
        error!(logger, "The test suite did not run to its end");
    }

    let _ = inputs_quit.send(());
    Some(outcome)
}

/// Prints how a `--test` run ended, once the TUI is gone, and returns its exit
/// code.
fn finish_run(run: Option<SuiteReport>) -> i32 {
    let Some(outcome) = run else {
        return 0;
    };

    match outcome {
        SuiteReport::Finished {
            passed,
            failed,
            skipped,
            stopped,
        } => {
            println!("Test suite: {passed} passed, {failed} failed, {skipped} skipped");
            if stopped {
                println!("Test suite stopped before its end");
                SUITE_CUT_SHORT
            } else if failed > 0 {
                TEST_FAILED
            } else {
                0
            }
        }
        SuiteReport::NotRun => {
            println!("Test suite did not run to its end");
            SUITE_CUT_SHORT
        }
    }
}

fn app_rtt(settings: AppSettings, setup: RttSetup) -> Result<i32, String> {
    let AppSettings {
        capacity,
        tag_file,
        latency,
        name,
        headless,
        keymap,
        autosave,
        hex_format,
        plugins,
        test,
    } = settings;
    let tag_list = TagList::new(tag_file.clone()).map_err(|err| {
        format!(
            "Failed to read or parse tag file at {}: {}",
            tag_file.display(),
            err
        )
    })?;

    let (logger, logger_receiver) = Logger::new("main".to_string());
    let mut tx_channel = Channel::default();
    let mut rx_channel = Channel::default();

    let mut tx_channel_consumers = (0..3)
        .map(|_| tx_channel.new_consumer())
        .collect::<Vec<_>>();
    let mut rx_channel_consumers = (0..2)
        .map(|_| rx_channel.new_consumer())
        .collect::<Vec<_>>();

    let rx_channel = Arc::new(rx_channel);
    let tx_channel = Arc::new(tx_channel);

    let (rtt_if_cmd_sender, rtt_if_cmd_receiver) = channel();
    let (inputs_cmd_sender, inputs_cmd_receiver) = channel();
    let (graphics_cmd_sender, graphics_cmd_receiver) = channel();
    let (plugin_engine_cmd_sender, plugin_engine_cmd_receiver) = channel();

    let _ = rtt_if_cmd_sender.send(InterfaceCommand::Rtt(RttCommand::Setup(setup)));

    let rtt_connections = RttConnections::new(
        logger.clone().with_source("rtt".to_string()),
        tx_channel_consumers.pop().unwrap(),
        rx_channel.clone().new_producer(),
        plugin_engine_cmd_sender.clone(),
        latency,
        headless,
    );
    let plugin_interrupt = Arc::new(PluginInterrupt::default());
    let inputs_connections = InputsConnections::new(
        logger.clone().with_source("inputs".to_string()),
        tx_channel.clone().new_producer(),
        graphics_cmd_sender.clone(),
        rtt_if_cmd_sender.clone(),
        plugin_engine_cmd_sender.clone(),
        rx_channel.clone().new_producer(),
        InterfaceType::Rtt,
        headless,
        keymap,
        autosave.commands,
        plugin_interrupt.clone(),
        test.is_some(),
    );

    let rtt_if = InterfaceTask::spawn_rtt_interface(
        rtt_connections,
        rtt_if_cmd_sender.clone(),
        rtt_if_cmd_receiver,
        RttSetup::default(),
    );
    let rtt_shared = rtt_if.shared_ref();

    let plugin_engine_connections = PluginEngineConnections::new(
        logger.clone().with_source("plugin".to_string()),
        tx_channel.new_producer(),
        tx_channel_consumers.pop().unwrap(),
        rx_channel_consumers.pop().unwrap(),
        rtt_shared,
        latency,
        InterfaceType::Rtt,
        rtt_if_cmd_sender,
        graphics_cmd_sender.clone(),
        plugin::engine::plugins_dir(),
        plugin_interrupt,
    );

    let inputs_quit = inputs_cmd_sender.clone();
    let inputs_task = InputsTask::spawn_inputs_task(
        inputs_connections,
        inputs_cmd_sender,
        inputs_cmd_receiver,
        tag_list,
    );

    let inputs_shared = inputs_task.shared_ref();

    let display = if headless {
        let headless_connections = graphics::headless::HeadlessConnections::new(
            logger_receiver,
            tx_channel_consumers.pop().unwrap(),
            rx_channel_consumers.pop().unwrap(),
            inputs_shared,
            latency,
        );
        graphics::headless::spawn_headless_task(
            headless_connections,
            graphics_cmd_sender,
            graphics_cmd_receiver,
        )
    } else {
        let rtt_shared = rtt_if.shared_ref();
        let storage_base_filename = session::record_filename(name.as_deref());
        let graphics_config = graphics::graphics_task::GraphicsConfig {
            storage_base_filename,
            capacity,
            latency,
            save_backup: autosave.backup,
            hex_format,
        };
        let graphics_connections = GraphicsConnections::new(
            logger.clone().with_source("graphics".to_string()),
            logger_receiver,
            tx_channel_consumers.pop().unwrap(),
            rx_channel_consumers.pop().unwrap(),
            inputs_shared,
            rtt_shared,
            graphics_config,
        );
        GraphicsTask::spawn_graphics_task(
            graphics_connections,
            graphics_cmd_sender,
            graphics_cmd_receiver,
        )
    };
    let start_up = plugin_engine_cmd_sender.clone();
    let plugin_engine = PluginEngine::spawn_plugin_engine(
        plugin_engine_connections,
        plugin_engine_cmd_sender,
        plugin_engine_cmd_receiver,
    );

    let run = start_up_run(
        &plugins,
        test,
        &start_up,
        &rtt_if.shared_ref(),
        &inputs_quit,
        &logger,
    );

    rtt_if.join();
    inputs_task.join();
    display.join();
    plugin_engine.join();

    Ok(finish_run(run))
}

/// Whether the icon-mode picker can run: it draws a TUI and reads keys, so it
/// only makes sense when both stdin and stdout are a real terminal. Piped or
/// headless-scripted runs fall through and start disconnected, as before.
fn is_interactive() -> bool {
    stdin().is_terminal() && stdout().is_terminal()
}

/// A serial port and baud rate, either of which may still be unknown.
type SerialTarget = (Option<String>, Option<u32>);

/// Resolve the serial port/baud, prompting via the icon-mode picker when either
/// is missing and we have an interactive terminal. `Ok(None)` means the user
/// quit the picker before starting the app.
fn resolve_serial(
    port: Option<String>,
    baudrate: Option<u32>,
) -> Result<Option<SerialTarget>, String> {
    if (port.is_some() && baudrate.is_some()) || !is_interactive() {
        return Ok(Some((port, baudrate)));
    }

    match selector::select_serial(port.clone(), baudrate)? {
        selector::Outcome::Selected((port, baud)) => Ok(Some((Some(port), Some(baud)))),
        // Skip keeps whatever the CLI gave (possibly nothing) → start disconnected.
        selector::Outcome::Skip => Ok(Some((port, baudrate))),
        selector::Outcome::Quit => Ok(None),
    }
}

/// Resolve the RTT target/channel, prompting via the icon-mode picker when the
/// target is missing and we have an interactive terminal. `Ok(None)` means the
/// user quit the picker before starting the app.
fn resolve_rtt(setup: RttSetup) -> Result<Option<RttSetup>, String> {
    if setup.target.is_some() || !is_interactive() {
        return Ok(Some(setup));
    }

    // The picker fills in what the command line left out; `Skip` keeps the
    // CLI's own settings and starts disconnected.
    let fallback = RttSetup {
        target: None,
        channel: setup.channel,
        control_block: setup.control_block.clone(),
        probe_speed: setup.probe_speed,
    };

    match selector::select_rtt(setup)? {
        selector::Outcome::Selected(setup) => Ok(Some(setup)),
        selector::Outcome::Skip => Ok(Some(fallback)),
        selector::Outcome::Quit => Ok(None),
    }
}

fn main() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    ctrlc::set_handler(|| { /* Do nothing on user ctrl+c */ })
        .expect("Error setting Ctrl-C handler");

    // A Tab press: the registration script runs `SCOPE_COMPLETE=<shell> scope --
    // <words>`, and this answers it and exits. It has to come first — before
    // `Cli::parse()`, which would reject the half-typed line, and before any
    // setup, since it runs on every Tab. Without the variable it is a no-op.
    CompleteEnv::with_factory(Cli::command)
        .var(completion::COMPLETE_VAR)
        .bin(completion::BIN)
        .completer(completion::BIN)
        .complete();

    let cli = Cli::parse();

    // Emitting a completion script is pure output, and the shell evaluates it on
    // every start-up — so it is handled before the fallible setup below and
    // returns straight away: no `config.toml` (a typo there would break the
    // user's prompt, not just scope), no keymap, no picker, and crucially not
    // the `See you later ^^` epilogue, which the shell would try to run.
    if let Commands::Completions { shell } = &cli.command {
        return completion::write_registration(*shell, &mut stdout())
            .map_err(|err| format!("Cannot write the {shell} completion script: {err}"));
    }

    let latency = cli.latency.unwrap_or(100).clamp(0, 100_000);

    // Everything that can fail fatally — loading `~/.config/scope/config.toml`,
    // sanitizing `--name`, and running the chosen command — funnels into this
    // single `result` so it's reported through the one `[ERR]` formatter below.
    // Each setting resolves as CLI flag > config file > built-in default, and a
    // malformed config is fatal so a typo is reported rather than silently
    // ignored.
    let result = (|| {
        let config = Config::load()?;
        let capacity = cli.capacity.or(config.capacity).unwrap_or(DEFAULT_CAPACITY);
        let tag_file = cli
            .tag_file
            .or(config.tag_file)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TAG_FILE));
        // Shortcuts have no CLI flag, so precedence is config.toml > default.
        // A bad key string, unknown action, reserved key or duplicate binding
        // is fatal, joining the single `[ERR]` funnel below.
        let keymap = Keymap::from_config(config.shortcuts.as_ref())?;
        // Likewise `[history]`: config.toml > default (save everything).
        let autosave = Autosave::from_config(config.history.as_ref());
        // And `hex_format`; an unknown name was already rejected by `Config::load`.
        let hex_format = config.hex_format.unwrap_or_default();
        // And the theme (issue #68), from its own `theme.toml` next to
        // `config.toml`. Installed before the picker below, which renders with
        // it too; a malformed file or bad icon width joins the `[ERR]` funnel.
        theme::install(Theme::load()?);
        let name = cli
            .name
            .as_deref()
            .map(session::sanitize_name)
            .transpose()?;
        let settings = AppSettings {
            capacity,
            tag_file,
            latency,
            name,
            headless: cli.headless,
            keymap,
            autosave,
            hex_format,
            plugins: cli.plugins,
            test: cli
                .test
                .map(|suite| suite.split_whitespace().map(str::to_string).collect()),
        };

        match cli.command {
            Commands::Serial { port, baudrate } => match resolve_serial(port, baudrate)? {
                Some((port, baudrate)) => app_serial(settings, port, baudrate),
                // User quit the picker before connecting.
                None => Ok(0),
            },
            Commands::Ble { .. } => {
                Err("Sorry! We're developing BLE interface and it's not available yet".to_string())
            }
            Commands::List { verbose } => list_serial_ports(verbose).map(|_| 0),
            Commands::Rtt {
                target,
                channel_num,
                elf,
                addr,
                speed,
            } => match resolve_rtt(RttSetup {
                target,
                channel: channel_num,
                // `--addr` and `--elf` conflict in the parser, so at most one
                // of these is set; either one pins the block down, and without
                // them the interface derives the scan windows itself.
                control_block: addr
                    .map(ControlBlock::Exact)
                    .or_else(|| elf.map(ControlBlock::Elf)),
                probe_speed: speed,
            })? {
                Some(setup) => app_rtt(settings, setup),
                None => Ok(0),
            },
            // Handled right after `Cli::parse()`, before this closure, so a
            // completion script never depends on the config loading.
            Commands::Completions { .. } => unreachable!(),
        }
    })();

    let code = match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("[\x1b[31mERR\x1b[0m] {}", err);
            exit(1);
        }
    };

    println!("See you later ^^");
    if code != 0 {
        exit(code);
    }
    Ok(())
}
