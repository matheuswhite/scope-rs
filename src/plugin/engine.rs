use super::{
    Interruption, Plugin, PluginInterrupt, PluginUnloadMode, RecvData,
    bridge::PluginEngineGate,
    installed::Installed,
    line_waiter::{LineWaiter, WaitError, WaitQueue},
    messages::{self, PluginExternalRequest, PluginMethodMessage, PluginResponse},
    rx_lines::RxLines,
    stdlib::{self, STDLIB},
    suite,
};
use crate::{
    error,
    graphics::{
        graphics_task::GraphicsCommand,
        test_panel::{TestEvent, TestOutcome},
    },
    info,
    infra::{
        logger::{LogLevel, Logger},
        messages::TimedBytes,
        mpmc::{Consumer, Producer},
        task::{Shared, Task},
    },
    inputs::help,
    interfaces::{
        InterfaceCommand, InterfaceShared, InterfaceType, rtt_if::RttCommand,
        serial_if::SerialCommand, sim_port::SIM_PORT,
    },
    success, warning,
};
use chrono::Local;
use regex::Regex;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Deref,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, RwLock, mpsc::Sender},
    time::{Duration, Instant},
};
use std::{path::Path, sync::atomic::Ordering, sync::mpsc::Receiver};
use tokio::{
    runtime::Runtime,
    task::{self, yield_now},
    time::sleep,
};
pub type PluginEngine = Task<(), PluginEngineCommand>;

/// The directory scope copies loaded plugins into (alongside the bundled
/// `scope.lua`): `<config_dir>/scope/plugins`, e.g. `~/.config/scope/plugins`.
/// Falls back to a relative `scope/plugins` when the config dir is unknown,
/// mirroring the crash-backup directory.
pub fn plugins_dir() -> PathBuf {
    dirs::config_dir()
        .map(|dir| dir.join("scope").join("plugins"))
        .unwrap_or_else(|| PathBuf::from("scope").join("plugins"))
}

/// Stage a plugin for loading: ensure the plugins directory and the bundled
/// standard libraries are up to date, copy the plugin in (unless the source
/// already *is* the destination), and return the path to load it from.
fn stage_plugin(dir: &Path, source: &Path, name: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir)
        .map_err(|err| format!("Cannot create plugins directory {:?}: {}", dir, err))?;

    stdlib::provision(dir)?;

    let dest = dir.join(format!("{}.lua", name));
    let same_file = match (std::fs::canonicalize(source), std::fs::canonicalize(&dest)) {
        (Ok(s), Ok(d)) => s == d,
        _ => false,
    };
    if !same_file {
        std::fs::copy(source, &dest)
            .map_err(|err| format!("Cannot copy plugin to {:?}: {}", dest, err))?;
    }

    Ok(dest)
}

pub enum PluginEngineCommand {
    SetLogLevel {
        plugin_name: String,
        log_level: LogLevel,
    },
    LoadPlugin {
        filepath: String,
    },
    /// Load the plugin now (like `LoadPlugin`) and record it in the persistent
    /// manifest so every subsequent session auto-loads it (issue #36).
    InstallPlugin {
        filepath: String,
    },
    /// Remove a plugin from the persistent manifest and delete its staged copy,
    /// so it no longer auto-loads at start-up (issue #37). Does not unload a
    /// running instance — that is `UnloadPlugin`.
    UninstallPlugin {
        plugin_name: String,
    },
    /// Log the names of the currently installed (auto-loaded) plugins.
    ListInstalledPlugins,
    UnloadPlugin {
        plugin_name: String,
    },
    /// Log the commands a loaded plugin exports (`!help <plugin>`, issue #276).
    PluginHelp {
        plugin_name: String,
    },
    UserCommand {
        plugin_name: String,
        command: String,
        options: Vec<String>,
    },
    SerialConnected {
        port: String,
        baudrate: u32,
    },
    SerialDisconnected {
        port: String,
        baudrate: u32,
    },
    /// Bytes written to the `sim` port, which reach the simulated device.
    SimReceived {
        message: Vec<u8>,
    },
    RttConnected {
        target: String,
        channel: usize,
    },
    RttDisconnected {
        target: String,
        channel: usize,
    },
    RttReadResult {
        plugin_name: Arc<String>,
        method_id: u64,
        err: String,
        data: Vec<u8>,
    },
    /// `!test` with its arguments, resolved by [`suite::select`]; `report`
    /// learns how the suite ended.
    RunTests {
        args: Vec<String>,
        report: Option<Sender<SuiteReport>>,
    },
    Exit,
}

/// How a suite started by [`PluginEngineCommand::RunTests`] ended.
#[derive(Debug, PartialEq)]
pub enum SuiteReport {
    Finished {
        passed: usize,
        failed: usize,
        skipped: usize,
        /// It ended before its last test: `!test stop`, unloading its plugin,
        /// or an error in the runner cut it short.
        stopped: bool,
    },
    /// The suite did not start.
    NotRun,
}

pub struct PluginEngineConnections {
    logger: Logger,
    tx_producer: Producer<Arc<TimedBytes>>,
    tx_consumer: Consumer<Arc<TimedBytes>>,
    rx: Consumer<Arc<TimedBytes>>,
    interface_shared: Shared<InterfaceShared>,
    latency: u64,
    interface_type: InterfaceType,
    interface_cmd_sender: Sender<InterfaceCommand>,
    graphics_cmd_sender: Sender<GraphicsCommand>,
    plugins_dir: PathBuf,
    interrupt: Arc<PluginInterrupt>,
}

impl PluginEngine {
    pub fn spawn_plugin_engine(
        connections: PluginEngineConnections,
        sender: std::sync::mpsc::Sender<PluginEngineCommand>,
        receiver: std::sync::mpsc::Receiver<PluginEngineCommand>,
    ) -> Self {
        Self::new((), connections, Self::task, sender, receiver)
    }

    pub fn task(
        shared: Arc<RwLock<()>>,
        private: PluginEngineConnections,
        cmd_receiver: Receiver<PluginEngineCommand>,
    ) {
        let rt = Runtime::new().expect("Cannot create tokio runtime");

        rt.block_on(async {
            let local = task::LocalSet::new();

            local
                .run_until(async move {
                    Self::task_async(shared, private, cmd_receiver).await;
                })
                .await;
        });
    }

    pub async fn task_async(
        _shared: Arc<RwLock<()>>,
        private: PluginEngineConnections,
        cmd_receiver: Receiver<PluginEngineCommand>,
    ) {
        let mut plugin_list: HashMap<Arc<String>, Plugin> = HashMap::new();
        let mut engine_gate = PluginEngineGate::new(32);
        let mut interface_recv_reqs: Vec<PluginMethodMessage<PluginExternalRequest>> = vec![];
        let mut rtt_read_reqs: Vec<PluginMethodMessage<PluginExternalRequest>> = vec![];
        let mut waits: WaitQueue<u64> = WaitQueue::default();
        let mut suites = Suites::default();
        let mut reloads: HashMap<Arc<String>, Plugin> = HashMap::new();
        let mut told_no_echo: HashSet<Arc<String>> = HashSet::new();
        let mut rx_lines = RxLines::default();
        let hooks = RecvHooks::of(&private.interface_type);
        let err_regex = Regex::new(r#".*: \[string ".*"]:"#).unwrap();

        // Auto-load every installed plugin (issue #36) before entering the
        // command loop, so a user's persistent set is ready without manual
        // `!plugin load`s. Each load logs per plugin; a missing/broken installed
        // plugin is reported and skipped rather than aborting start-up.
        Self::load_installed_plugins(
            &mut engine_gate,
            &mut plugin_list,
            &private.logger,
            &err_regex,
            &private.plugins_dir,
            &private.interrupt,
        )
        .await;

        'plugin_engine_loop: loop {
            if let Ok(cmd) = cmd_receiver.try_recv() {
                match cmd {
                    PluginEngineCommand::Exit => break 'plugin_engine_loop,
                    PluginEngineCommand::SetLogLevel {
                        plugin_name,
                        log_level,
                    } => {
                        let Some(plugin) = plugin_list.get_mut(&plugin_name) else {
                            error!(private.logger, "{}", help::not_loaded(&plugin_name));
                            continue 'plugin_engine_loop;
                        };

                        plugin.set_log_level(log_level);

                        success!(
                            private.logger,
                            "Log level setted to {:?}, on plugin {}",
                            log_level,
                            plugin_name
                        );
                    }
                    PluginEngineCommand::LoadPlugin { filepath } => {
                        let Some(plugin_name) = Self::get_plugin_name(&filepath) else {
                            continue 'plugin_engine_loop;
                        };

                        if let Some(plugin) = plugin_list.get_mut(&plugin_name) {
                            let source = Self::reload_source(&filepath, plugin.source());
                            let plugin_name = Arc::new(plugin_name);
                            match Self::prepare_plugin(
                                plugin_name.clone(),
                                source,
                                &private.logger,
                                &private.plugins_dir,
                                &private.interrupt,
                            ) {
                                Ok(next) => {
                                    // An on_unload already running swaps it in.
                                    if let PluginUnloadMode::None = plugin.unload_mode() {
                                        let calls = plugin.disown_calls();
                                        suites.abandon(&calls, &private);
                                        stop_calls(
                                            &calls,
                                            &mut waits,
                                            [&mut interface_recv_reqs, &mut rtt_read_reqs],
                                            &engine_gate,
                                        );
                                        plugin.spawn_method_call(
                                            &mut engine_gate,
                                            "on_unload",
                                            (),
                                            false,
                                        );
                                    }
                                    plugin.set_unload_mode(PluginUnloadMode::Reload);
                                    reloads.insert(plugin_name, next);
                                }
                                Err(err) => error!(
                                    private.logger,
                                    "Plugin \"{}\" was not reloaded, the loaded version keeps running: {}",
                                    plugin_name,
                                    err
                                ),
                            }

                            continue 'plugin_engine_loop;
                        }

                        let Ok(filepath) = PathBuf::from_str(&filepath);

                        let plugin_name = Arc::new(plugin_name);

                        match Self::load_plugin(
                            &mut engine_gate,
                            plugin_name.clone(),
                            filepath,
                            &mut plugin_list,
                            private.logger.clone(),
                            &private.plugins_dir,
                            &private.interrupt,
                        )
                        .await
                        {
                            Ok(_) => success!(private.logger, "Plugin \"{}\" loaded", plugin_name),
                            Err(err) => error!(private.logger, "{}", err_regex.replace(&err, "")),
                        }
                    }
                    PluginEngineCommand::InstallPlugin { filepath } => {
                        let Some(plugin_name) = Self::get_plugin_name(&filepath) else {
                            continue 'plugin_engine_loop;
                        };

                        let dir = &private.plugins_dir;

                        // Read the manifest up front so a corrupt file surfaces
                        // here instead of silently dropping the install.
                        let mut installed = match Installed::load(dir) {
                            Ok(installed) => installed,
                            Err(err) => {
                                error!(private.logger, "{}", err);
                                continue 'plugin_engine_loop;
                            }
                        };

                        // Make sure the plugin is loaded this session. If it
                        // isn't yet, load it now and bail on failure so a broken
                        // plugin is never persisted into the auto-load set.
                        if !plugin_list.contains_key(&plugin_name) {
                            let Ok(source) = PathBuf::from_str(&filepath);

                            if let Err(err) = Self::load_plugin(
                                &mut engine_gate,
                                Arc::new(plugin_name.clone()),
                                source,
                                &mut plugin_list,
                                private.logger.clone(),
                                &private.plugins_dir,
                                &private.interrupt,
                            )
                            .await
                            {
                                error!(private.logger, "{}", err_regex.replace(&err, ""));
                                continue 'plugin_engine_loop;
                            }
                        }

                        // Persist. `add` dedupes, so re-installing is idempotent.
                        let given = Self::lua_path(&filepath);
                        let source = std::fs::canonicalize(&given)
                            .ok()
                            .or_else(|| {
                                plugin_list
                                    .get(&plugin_name)
                                    .map(|plugin| plugin.source().to_path_buf())
                            })
                            .unwrap_or(given);
                        let newly_added = installed.add(&plugin_name, &source);
                        if let Err(err) = installed.save(dir) {
                            error!(private.logger, "{}", err);
                            continue 'plugin_engine_loop;
                        }

                        if newly_added {
                            success!(private.logger, "Plugin \"{}\" installed", plugin_name);
                        } else {
                            success!(
                                private.logger,
                                "Plugin \"{}\" is already installed",
                                plugin_name
                            );
                        }
                    }
                    PluginEngineCommand::UninstallPlugin { plugin_name } => {
                        // Accept `foo`, `foo.lua`, or a path — normalize to the
                        // bare name the manifest stores.
                        let Some(plugin_name) = Self::get_plugin_name(&plugin_name) else {
                            continue 'plugin_engine_loop;
                        };

                        let dir = &private.plugins_dir;

                        let mut installed = match Installed::load(dir) {
                            Ok(installed) => installed,
                            Err(err) => {
                                error!(private.logger, "{}", err);
                                continue 'plugin_engine_loop;
                            }
                        };

                        if !installed.remove(&plugin_name) {
                            error!(
                                private.logger,
                                "Plugin \"{}\" is not installed", plugin_name
                            );
                            continue 'plugin_engine_loop;
                        }
                        if let Err(err) = installed.save(dir) {
                            error!(private.logger, "{}", err);
                            continue 'plugin_engine_loop;
                        }

                        // The bundled modules (scope, shell, codec/at) serve
                        // every plugin, so an uninstall never deletes them.
                        let staged_name = format!("{}.lua", plugin_name);
                        let is_stdlib = STDLIB.iter().any(|(lib, _)| *lib == staged_name);
                        let staged = dir.join(&staged_name);
                        if !is_stdlib
                            && let Err(err) = std::fs::remove_file(&staged)
                            && err.kind() != std::io::ErrorKind::NotFound
                        {
                            warning!(
                                private.logger,
                                "Could not delete staged plugin {:?}: {}",
                                staged,
                                err
                            );
                        }

                        // A running instance is intentionally left loaded for this
                        // session (use `!plugin unload` to stop it now); uninstall
                        // only removes it from the persistent auto-load set.
                        success!(private.logger, "Plugin \"{}\" uninstalled", plugin_name);
                    }
                    PluginEngineCommand::ListInstalledPlugins => {
                        let mut loaded = plugin_list
                            .keys()
                            .map(|name| name.to_string())
                            .collect::<Vec<_>>();
                        loaded.sort();
                        if loaded.is_empty() {
                            info!(private.logger, "No plugins loaded");
                        } else {
                            info!(private.logger, "Loaded plugins: {}", loaded.join(", "));
                        }
                        match Installed::load(&private.plugins_dir) {
                            Ok(installed) if installed.names().is_empty() => {
                                info!(private.logger, "No plugins installed");
                            }
                            Ok(installed) => {
                                info!(
                                    private.logger,
                                    "Installed plugins: {}",
                                    installed.names().join(", ")
                                );
                            }
                            Err(err) => error!(private.logger, "{}", err),
                        }
                    }
                    PluginEngineCommand::UnloadPlugin { plugin_name } => {
                        let Some(plugin) = plugin_list.get_mut(&plugin_name) else {
                            error!(private.logger, "{}", help::not_loaded(&plugin_name));
                            continue 'plugin_engine_loop;
                        };

                        match plugin.unload_mode() {
                            PluginUnloadMode::None => {
                                let calls = plugin.disown_calls();
                                suites.abandon(&calls, &private);
                                stop_calls(
                                    &calls,
                                    &mut waits,
                                    [&mut interface_recv_reqs, &mut rtt_read_reqs],
                                    &engine_gate,
                                );
                                plugin.spawn_method_call(&mut engine_gate, "on_unload", (), false);
                            }
                            PluginUnloadMode::Unload => {
                                info!(
                                    private.logger,
                                    "Plugin \"{}\" is already being unloaded", plugin_name
                                );
                            }
                            PluginUnloadMode::Reload => {
                                let plugin_name = Arc::new(plugin_name);
                                reloads.remove(&plugin_name);
                                suites.drop_held(&plugin_name, &private);
                            }
                        }
                        plugin.set_unload_mode(PluginUnloadMode::Unload);
                    }
                    PluginEngineCommand::PluginHelp { plugin_name } => {
                        let Some(plugin) = plugin_list.get(&plugin_name) else {
                            error!(private.logger, "{}", help::unknown_name(&plugin_name));
                            continue 'plugin_engine_loop;
                        };

                        log_plugin_help(&plugin_name, plugin, &private.logger);
                    }
                    PluginEngineCommand::UserCommand {
                        plugin_name,
                        command,
                        options,
                    } => {
                        let Some(plugin) = plugin_list.get_mut(&plugin_name) else {
                            error!(private.logger, "{}", help::unknown_name(&plugin_name));
                            continue 'plugin_engine_loop;
                        };

                        // `!<plugin> help` explains the plugin, unless the
                        // plugin brings a `help` command of its own.
                        if matches!(command.as_str(), "help" | "-h" | "--help")
                            && !plugin.defines("help")
                        {
                            log_plugin_help(&plugin_name, plugin, &private.logger);
                            continue 'plugin_engine_loop;
                        }

                        if !plugin.is_user_command_valid(&command) {
                            error!(
                                private.logger,
                                "{}",
                                help::no_such_command(&plugin_name, &command)
                            );
                            continue 'plugin_engine_loop;
                        }

                        plugin.spawn_method_call(&mut engine_gate, &command, options, true);
                    }
                    PluginEngineCommand::SerialConnected { port, baudrate } => {
                        for plugin in plugin_list.values_mut() {
                            plugin.spawn_method_call(
                                &mut engine_gate,
                                "on_serial_connect",
                                [port.clone(), baudrate.to_string()],
                                true,
                            );
                        }
                    }
                    PluginEngineCommand::SerialDisconnected { port, baudrate } => {
                        rx_lines.reset();
                        fail_on_disconnect(&mut waits, &mut interface_recv_reqs, &engine_gate);
                        for plugin in plugin_list.values_mut() {
                            plugin.spawn_method_call(
                                &mut engine_gate,
                                "on_serial_disconnect",
                                [port.clone(), baudrate.to_string()],
                                true,
                            );
                        }
                    }
                    PluginEngineCommand::SimReceived { message } => {
                        for plugin in plugin_list.values_mut() {
                            if !plugin.defines(SIM_RECV_HOOK) {
                                continue;
                            }
                            let data = RecvData {
                                bytes: message.clone(),
                                as_string: plugin.recv_as_string(),
                            };
                            plugin.spawn_method_call(&mut engine_gate, SIM_RECV_HOOK, data, false);
                        }
                    }
                    PluginEngineCommand::RttConnected { target, channel } => {
                        for plugin in plugin_list.values_mut() {
                            plugin.spawn_method_call(
                                &mut engine_gate,
                                "on_rtt_connect",
                                [target.clone(), channel.to_string()],
                                true,
                            );
                        }
                    }
                    PluginEngineCommand::RttDisconnected { target, channel } => {
                        rx_lines.reset();
                        fail_on_disconnect(&mut waits, &mut interface_recv_reqs, &engine_gate);
                        for plugin in plugin_list.values_mut() {
                            plugin.spawn_method_call(
                                &mut engine_gate,
                                "on_rtt_disconnect",
                                [target.clone(), channel.to_string()],
                                true,
                            );
                        }
                    }
                    PluginEngineCommand::RunTests { args, report } => {
                        if args == ["stop"] {
                            stop_suites(
                                &mut suites,
                                &plugin_list,
                                &mut waits,
                                [&mut interface_recv_reqs, &mut rtt_read_reqs],
                                &engine_gate,
                                &private,
                            );
                            continue 'plugin_engine_loop;
                        }

                        if args.is_empty() {
                            Self::list_suites(&plugin_list, &private.logger);
                            send_report(report, SuiteReport::NotRun);
                            continue 'plugin_engine_loop;
                        }

                        Self::run_tests(
                            args,
                            report,
                            &mut plugin_list,
                            &reloads,
                            &mut engine_gate,
                            &mut suites,
                            &private,
                        );
                    }
                    PluginEngineCommand::RttReadResult {
                        plugin_name,
                        method_id,
                        err,
                        data,
                    } => {
                        let rtt_read_reqs_filtered = rtt_read_reqs
                            .extract_if(
                                ..,
                                |PluginMethodMessage {
                                     plugin_name: req_plugin_name,
                                     method_id: req_method_id,
                                     ..
                                 }| {
                                    plugin_name == *req_plugin_name && method_id == *req_method_id
                                },
                            )
                            .collect::<Vec<_>>();

                        for PluginMethodMessage { method_id, .. } in rtt_read_reqs_filtered {
                            let rsp = PluginResponse::RttRead {
                                err: err.clone(),
                                data: data.clone(),
                            };

                            engine_gate.respond(method_id, rsp);
                        }
                    }
                }
            }

            // Drain the bus: headless publishes one message per received byte,
            // and taking a single one per pass would let the line hook fall
            // behind the wire.
            while let Ok(rx_msg) = private.rx.try_recv() {
                // Deprecated: gets the message in whatever shape the interface
                // published it, which differs between the TUI and headless.
                for plugin in plugin_list.values_mut() {
                    if !plugin.defines(hooks.legacy) {
                        continue;
                    }
                    let data = RecvData {
                        bytes: rx_msg.message.clone(),
                        as_string: plugin.recv_as_string(),
                    };
                    plugin.spawn_method_call(&mut engine_gate, hooks.legacy, data, false);
                }

                // The two hooks below see the same stream in both modes. They
                // are only spawned for plugins that define them: the byte hook
                // runs once per received byte, and an undefined hook would
                // still cost a task per call.
                for plugin in plugin_list.values_mut() {
                    if !plugin.defines(hooks.byte) {
                        continue;
                    }
                    for &byte in rx_msg.message.iter() {
                        plugin.spawn_method_call(&mut engine_gate, hooks.byte, byte, false);
                    }
                }

                let framed = rx_lines.push(&rx_msg.message);
                if framed.dropped > 0 {
                    warning!(
                        private.logger,
                        "Dropped {} received bytes without a line break; {} only gets complete lines",
                        framed.dropped,
                        hooks.line
                    );
                }
                for plugin in plugin_list.values_mut() {
                    if !plugin.defines(hooks.line) {
                        continue;
                    }
                    let as_string = plugin.recv_as_string();
                    for line in framed.lines.iter() {
                        plugin.spawn_method_call(
                            &mut engine_gate,
                            hooks.line,
                            RecvData {
                                bytes: line.clone(),
                                as_string,
                            },
                            false,
                        );
                    }
                }

                for line in framed.lines.iter() {
                    if let Some((method_id, result)) = waits.feed(line, Instant::now()) {
                        engine_gate.respond(method_id, PluginResponse::SendAndWait(result));
                    }
                }

                for interface_recv_req in interface_recv_reqs.drain(..) {
                    let method_id = interface_recv_req.method_id;

                    let rsp = match private.interface_type {
                        InterfaceType::Serial => PluginResponse::SerialRecv {
                            err: "".to_string(),
                            message: rx_msg.message.clone(),
                        },
                        InterfaceType::Rtt => PluginResponse::RttRecv {
                            err: "".to_string(),
                            message: rx_msg.message.clone(),
                        },
                    };

                    engine_gate.respond(method_id, rsp);
                }
            }

            interface_recv_reqs.retain(
                |PluginMethodMessage {
                     data, method_id, ..
                 }| {
                    match data {
                        PluginExternalRequest::RttRecv { timeout } => {
                            let InterfaceType::Rtt = private.interface_type else {
                                engine_gate.respond(*method_id, PluginResponse::RttRecv {
                                        err: "wrong interface".to_string(),
                                        message: vec![],
                                    });
                                return false;
                            };

                            if let Some(t) = timeout
                                && Instant::now() >= *t
                            {
                                engine_gate.respond(*method_id, PluginResponse::RttRecv {
                                        err: "timeout".to_string(),
                                        message: vec![],
                                    });

                                return false;
                            }

                            true
                        }
                        PluginExternalRequest::SerialRecv { timeout } => {
                            let InterfaceType::Serial = private.interface_type else {
                                let rsp = PluginResponse::SerialRecv {
                                    err: "wrong interface".to_string(),
                                    message: vec![],
                                };
                                engine_gate.respond(*method_id, rsp);
                                return false;
                            };

                            if let Some(t) = timeout
                                && Instant::now() >= *t
                            {
                                engine_gate.respond(*method_id, PluginResponse::SerialRecv {
                                        err: "timeout".to_string(),
                                        message: vec![],
                                    });

                                return false;
                            }

                            true
                        }
                        _ => unreachable!("Only recv requests should be in interface_recv_reqs. This is a bug. Please, report it."),
                    }
                },
            );

            rtt_read_reqs.retain(
                |PluginMethodMessage {
                     method_id, data, ..
                 }| {
                    let PluginExternalRequest::RttRead { timeout, .. } = data else {
                        unreachable!("RttRead requests should be the only ones in rtt_read_reqs. This is a bug. Please, report it.");
                    };

                    let InterfaceType::Rtt = private.interface_type else {
                        engine_gate.respond(*method_id, PluginResponse::RttRead {
                                err: "wrong interface".to_string(),
                                data: vec![],
                            });
                        return false;
                    };

                    if let Some(t) = timeout
                        && Instant::now() >= *t
                    {
                        engine_gate.respond(*method_id, PluginResponse::RttRead {
                                err: "timeout".to_string(),
                                data: vec![],
                            });

                        return false;
                    }

                    true
                },
            );

            if let Some((method_id, missed_echo)) = waits.expire(Instant::now()) {
                engine_gate.respond(
                    method_id,
                    PluginResponse::SendAndWait(Err(WaitError::Timeout)),
                );
                if missed_echo > 0
                    && let Some(name) = plugin_list
                        .iter()
                        .find(|(_, plugin)| plugin.owns(method_id))
                        .map(|(name, _)| name.clone())
                    && told_no_echo.insert(name.clone())
                {
                    warning!(
                        private.logger,
                        "Plugin \"{}\": send_and_wait timed out without the echo of what it sent, dropping the {} line(s) received meanwhile. A device that does not echo needs config.sync_on_echo = false",
                        name,
                        missed_echo
                    );
                }
            }

            if let Some((suite_plugin, suite_call)) = &suites.running
                && let Some(plugin) = plugin_list.get(suite_plugin)
                && (waits.contains(suite_call)
                    || interface_recv_reqs
                        .iter()
                        .chain(rtt_read_reqs.iter())
                        .any(|req| req.method_id == *suite_call))
                && let Some(ms) = plugin.expired_test_timeout(Instant::now())
            {
                cancel_calls(
                    &HashSet::from([*suite_call]),
                    &mut waits,
                    [&mut interface_recv_reqs, &mut rtt_read_reqs],
                    &engine_gate,
                    || PluginResponse::Raise(Interruption::TimedOut(ms).to_string()),
                );
            }

            send_next_wait(&mut waits, &private, &engine_gate);

            while let Ok(PluginMethodMessage {
                plugin_name,
                method_id,
                data,
            }) = engine_gate.receiver.try_recv()
            {
                let finished = matches!(data, PluginExternalRequest::Finish { .. });
                if finished {
                    engine_gate.finished(method_id);
                    if suites.is_running_call(&plugin_name, method_id) {
                        suites.end(&private);
                        if let Some(plugin) = plugin_list.get(&plugin_name) {
                            plugin.end_test();
                        }
                    }
                }

                if !plugin_list
                    .get(&plugin_name)
                    .is_some_and(|plugin| plugin.owns(method_id))
                {
                    if !finished {
                        engine_gate.respond(method_id, PluginResponse::Unloaded);
                    }
                    continue;
                }

                let mut plugin = plugin_list
                    .remove(&plugin_name)
                    .expect("the plugin owning the call was just found");
                if finished {
                    plugin.finished(method_id);
                }

                // A stopped or timed-out test must not reach the device again.
                if data.talks_to_the_device()
                    && suites.is_running_call(&plugin_name, method_id)
                    && let Some(why) = plugin.interruption()
                {
                    plugin_list.insert(plugin_name.clone(), plugin);
                    engine_gate.respond(method_id, PluginResponse::Raise(why.to_string()));
                    continue;
                }

                let rsp = match data {
                    super::messages::PluginExternalRequest::SerialInfo => {
                        let (port, baudrate) = {
                            let interface_shared = private
                                .interface_shared
                                .read()
                                .expect("Cannot get interface lock for read");
                            match interface_shared.deref() {
                                InterfaceShared::Serial(serial_shared) => {
                                    (serial_shared.port.clone(), serial_shared.baudrate)
                                }
                                _ => {
                                    warning!(
                                        private.logger,
                                        "Plugin requested :serial.info but the active interface is not Serial; returning empty port and baudrate 0"
                                    );
                                    ("".to_string(), 0)
                                }
                            }
                        };

                        Some(PluginResponse::SerialInfo { port, baudrate })
                    }
                    super::messages::PluginExternalRequest::SerialSend { message } => {
                        match private.interface_type {
                            InterfaceType::Serial => private.transmit(message),
                            _ => {
                                warning!(
                                    private.logger,
                                    "Plugin requested :serial.send but the active interface is not Serial."
                                );
                            }
                        }

                        Some(PluginResponse::SerialSend)
                    }
                    super::messages::PluginExternalRequest::SimSend { message } => {
                        if private.is_on_sim_port() {
                            let _ = private
                                .interface_cmd_sender
                                .send(InterfaceCommand::Serial(SerialCommand::SimSend(message)));
                        } else {
                            warning!(
                                private.logger,
                                "Plugin requested :sim.send but the serial port is not \"{}\"; open it with `!serial connect {} <baud>`",
                                SIM_PORT,
                                SIM_PORT
                            );
                        }

                        Some(PluginResponse::SimSend)
                    }
                    super::messages::PluginExternalRequest::SerialRecv { timeout } => {
                        match private.interface_type {
                            InterfaceType::Serial => {
                                if !private.is_connected() {
                                    Some(disconnected_recv(&PluginExternalRequest::SerialRecv {
                                        timeout,
                                    }))
                                } else if timeout.is_some_and(|t| Instant::now() >= t) {
                                    Some(PluginResponse::SerialRecv {
                                        err: "timeout".to_string(),
                                        message: vec![],
                                    })
                                } else {
                                    interface_recv_reqs.push(PluginMethodMessage {
                                        plugin_name: plugin_name.clone(),
                                        method_id,
                                        data: PluginExternalRequest::SerialRecv { timeout },
                                    });

                                    None
                                }
                            }
                            _ => {
                                warning!(
                                    private.logger,
                                    "Plugin requested :serial.recv but the active interface is not Serial."
                                );

                                Some(PluginResponse::SerialRecv {
                                    err: "Plugin requested :serial.recv but the active interface is not Serial.".to_string(),
                                    message: vec![],
                                })
                            }
                        }
                    }
                    super::messages::PluginExternalRequest::RttInfo => {
                        let (target, channel) = {
                            let interface_shared = private
                                .interface_shared
                                .read()
                                .expect("Cannot get interface lock for read");
                            match interface_shared.deref() {
                                InterfaceShared::Rtt(rtt_shared) => {
                                    (rtt_shared.target.clone(), rtt_shared.channel)
                                }
                                _ => {
                                    warning!(
                                        private.logger,
                                        "Plugin requested :rtt.info but the active interface is not RTT; returning empty target and channel 0"
                                    );
                                    ("".to_string(), 0)
                                }
                            }
                        };

                        Some(PluginResponse::RttInfo { target, channel })
                    }
                    super::messages::PluginExternalRequest::RttSend { message } => {
                        match private.interface_type {
                            InterfaceType::Rtt => private.transmit(message),
                            _ => {
                                warning!(
                                    private.logger,
                                    "Plugin requested :rtt.send but the active interface is not RTT."
                                );
                            }
                        }

                        Some(PluginResponse::RttSend)
                    }
                    super::messages::PluginExternalRequest::RttRecv { timeout } => {
                        match private.interface_type {
                            InterfaceType::Rtt => {
                                if !private.is_connected() {
                                    Some(disconnected_recv(&PluginExternalRequest::RttRecv {
                                        timeout,
                                    }))
                                } else if timeout.is_some_and(|t| Instant::now() >= t) {
                                    Some(PluginResponse::RttRecv {
                                        err: "timeout".to_string(),
                                        message: vec![],
                                    })
                                } else {
                                    interface_recv_reqs.push(PluginMethodMessage {
                                        plugin_name: plugin_name.clone(),
                                        method_id,
                                        data: PluginExternalRequest::RttRecv { timeout },
                                    });

                                    None
                                }
                            }
                            _ => {
                                warning!(
                                    private.logger,
                                    "Plugin requested :rtt.recv but the active interface is not RTT."
                                );

                                Some(PluginResponse::RttRecv {
                                    err: "Plugin requested :rtt.recv but the active interface is not RTT.".to_string(),
                                    message: vec![],
                                })
                            }
                        }
                    }
                    super::messages::PluginExternalRequest::RttRead {
                        timeout,
                        plugin_name,
                        method_id,
                        address,
                        size,
                    } => match private.interface_type {
                        InterfaceType::Rtt => {
                            let res = private.interface_cmd_sender.send(InterfaceCommand::Rtt(
                                RttCommand::PluginRead {
                                    plugin_name: plugin_name.clone(),
                                    method_id,
                                    address,
                                    size,
                                },
                            ));

                            match res {
                                Ok(_) => {
                                    if timeout.is_some_and(|t| Instant::now() >= t) {
                                        Some(PluginResponse::RttRead {
                                            err: "timeout".to_string(),
                                            data: vec![],
                                        })
                                    } else {
                                        rtt_read_reqs.push(PluginMethodMessage {
                                            plugin_name: plugin_name.clone(),
                                            method_id,
                                            data: PluginExternalRequest::RttRead {
                                                timeout,
                                                plugin_name,
                                                method_id,
                                                address,
                                                size,
                                            },
                                        });

                                        None
                                    }
                                }
                                Err(err) => {
                                    error!(
                                        private.logger,
                                        "Failed to send RTT read command to interface: {}", err
                                    );
                                    Some(PluginResponse::RttRead {
                                        err: "Failed to send RTT read command to interface"
                                            .to_string(),
                                        data: vec![],
                                    })
                                }
                            }
                        }
                        _ => {
                            warning!(
                                private.logger,
                                "Plugin requested :rtt.read but the active interface is not RTT."
                            );

                            Some(PluginResponse::RttRead {
                                    err: "Plugin requested :rtt.read but the active interface is not RTT.".to_string(),
                                    data: vec![],
                                })
                        }
                    },
                    PluginExternalRequest::TestBegin { timeout_ms } => {
                        let stopping = suites.take_stop(&plugin_name, method_id, &private);
                        if suites.is_running_call(&plugin_name, method_id) && !stopping {
                            plugin.begin_test(timeout_ms);
                        }
                        Some(PluginResponse::TestBegin { stopping })
                    }
                    PluginExternalRequest::TestResult { index, outcome } => {
                        plugin.end_test();
                        if suites.is_running_call(&plugin_name, method_id) {
                            match outcome {
                                TestOutcome::Pass => suites.passed += 1,
                                TestOutcome::Fail => suites.failed += 1,
                                TestOutcome::Skip | TestOutcome::Pending => suites.skipped += 1,
                            }
                            private.report_suite(TestEvent::Result {
                                suite: method_id,
                                index,
                                outcome,
                            });
                        }
                        let stopping = suites.take_stop(&plugin_name, method_id, &private);
                        Some(PluginResponse::TestResult { stopping })
                    }
                    PluginExternalRequest::SendAndWait {
                        interface,
                        message,
                        spec,
                    } => {
                        if interface != private.interface_type {
                            let module = RecvHooks::of(&interface).prefix;
                            let err = format!(
                                "Plugin requested :{module}.send_and_wait but the active interface is not {module}."
                            );
                            warning!(private.logger, "{}", err);
                            Some(PluginResponse::SendAndWait(Err(WaitError::Rejected(err))))
                        } else {
                            match LineWaiter::new(&spec) {
                                Ok(waiter) => {
                                    waits.push(method_id, message, waiter);
                                    send_next_wait(&mut waits, &private, &engine_gate);
                                    None
                                }
                                Err(err) => {
                                    Some(PluginResponse::SendAndWait(Err(WaitError::Rejected(err))))
                                }
                            }
                        }
                    }
                    super::messages::PluginExternalRequest::Log {
                        level,
                        message,
                        plugin_name,
                        id,
                    } => {
                        if level as u32 <= plugin.log_level() as u32 {
                            let _ = private.logger.write_with_source_id(
                                message,
                                level,
                                plugin_name,
                                id,
                            );
                        }

                        Some(PluginResponse::Log)
                    }
                    messages::PluginExternalRequest::Finish { fn_name } => {
                        if fn_name.as_str() == "on_unload" {
                            let calls = plugin.disown_calls();
                            suites.abandon(&calls, &private);
                            stop_calls(
                                &calls,
                                &mut waits,
                                [&mut interface_recv_reqs, &mut rtt_read_reqs],
                                &engine_gate,
                            );

                            if let PluginUnloadMode::Reload = plugin.unload_mode()
                                && let Some(next) = reloads.remove(&plugin_name)
                            {
                                Self::start_plugin(&mut engine_gate, next, &mut plugin_list);
                                success!(private.logger, "Plugin \"{}\" reloaded", plugin_name);
                            } else {
                                warning!(private.logger, "Plugin \"{}\" unloaded", plugin_name);
                            }
                        } else {
                            plugin_list.insert(plugin_name.clone(), plugin);
                        }

                        /* don't yield here! Because this request doesn't have response and we don't want to reinsert the plugin. */
                        continue;
                    }
                };

                plugin_list.insert(plugin_name.clone(), plugin);

                let Some(rsp) = rsp else {
                    /* don't yield here! Because the request doesn't have response. */
                    continue;
                };

                engine_gate.respond(method_id, rsp);
            }

            send_next_wait(&mut waits, &private, &engine_gate);

            for (args, report) in suites.take_reloaded(&reloads) {
                Self::run_tests(
                    args,
                    report,
                    &mut plugin_list,
                    &reloads,
                    &mut engine_gate,
                    &mut suites,
                    &private,
                );
            }

            if suites.running.is_none()
                && let Some((next, report)) = suites.queued.pop_front()
            {
                Self::start_suite(
                    next,
                    report,
                    &mut plugin_list,
                    &mut engine_gate,
                    &mut suites,
                    &private,
                );
            }

            if let Ok(tx_msg) = private.tx_consumer.try_recv() {
                for plugin in plugin_list.values_mut() {
                    let fn_name = match private.interface_type {
                        InterfaceType::Rtt => "on_rtt_send",
                        InterfaceType::Serial => "on_serial_send",
                    };
                    if !plugin.defines(fn_name) {
                        continue;
                    }
                    plugin.spawn_method_call(
                        &mut engine_gate,
                        fn_name,
                        tx_msg.message.clone(),
                        false,
                    );
                }
            }

            if private.latency > 0 {
                sleep(Duration::from_micros(private.latency)).await;
            } else {
                yield_now().await;
            }
        }
    }

    fn get_plugin_name(filepath: &str) -> Option<String> {
        Path::new(filepath)
            .with_extension("")
            .file_name()
            .and_then(|filename| filename.to_str())
            .map(|filename| filename.to_string())
    }

    /// Load every plugin recorded in the install manifest, staging each from its
    /// copy in the plugins directory. A malformed manifest, a missing file, or a
    /// broken plugin is logged and skipped so a bad entry can't stop scope from
    /// starting. Each successful load logs per plugin, mirroring `!plugin load`.
    async fn load_installed_plugins(
        engine_gate: &mut PluginEngineGate,
        plugin_list: &mut HashMap<Arc<String>, Plugin>,
        logger: &Logger,
        err_regex: &Regex,
        dir: &Path,
        interrupt: &Arc<PluginInterrupt>,
    ) {
        let installed = match Installed::load(dir) {
            Ok(installed) => installed,
            Err(err) => {
                error!(logger, "{}", err);
                return;
            }
        };

        for name in installed.names() {
            // Load from the file it was installed from, so the user's edits
            // since then apply; without one, from the staged copy.
            let source = installed
                .source(name)
                .filter(|source| source.exists())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.join(format!("{}.lua", name)));
            match Self::load_plugin(
                engine_gate,
                Arc::new(name.clone()),
                source,
                plugin_list,
                logger.clone(),
                dir,
                interrupt,
            )
            .await
            {
                Ok(_) => success!(logger, "Plugin \"{}\" loaded", name),
                Err(err) => error!(logger, "{}", err_regex.replace(&err, "")),
            }
        }
    }

    async fn load_plugin(
        gate: &mut PluginEngineGate,
        plugin_name: Arc<String>,
        filepath: PathBuf,
        plugin_list: &mut HashMap<Arc<String>, Plugin>,
        logger: Logger,
        dir: &Path,
        interrupt: &Arc<PluginInterrupt>,
    ) -> Result<(), String> {
        let plugin = Self::prepare_plugin(plugin_name, filepath, &logger, dir, interrupt)?;
        Self::start_plugin(gate, plugin, plugin_list);

        Ok(())
    }

    /// Stages the plugin and builds its Lua state, without running `on_load`:
    /// a reload checks the new version this way before unloading the old one.
    fn prepare_plugin(
        plugin_name: Arc<String>,
        filepath: PathBuf,
        logger: &Logger,
        dir: &Path,
        interrupt: &Arc<PluginInterrupt>,
    ) -> Result<Plugin, String> {
        // These names belong to the embedded standard-library modules the engine
        // writes into the plugins directory; a plugin may not shadow them.
        if matches!(plugin_name.as_str(), "scope" | "shell" | "test") {
            return Err(format!("\"{}\" is a reserved plugin name", plugin_name));
        }

        let source = match filepath.extension() {
            Some(extension) if extension.as_encoded_bytes() != b"lua" => {
                return Err(format!("Invalid plugin extension: {:?}", extension));
            }
            Some(_extension) => filepath,
            None => filepath.with_extension("lua"),
        };

        if !source.exists() {
            return Err(match std::env::current_dir() {
                Ok(cwd) if source.is_relative() => format!(
                    "File \"{}\" not found (relative to {})",
                    source.display(),
                    cwd.display()
                ),
                _ => format!("File \"{}\" not found", source.display()),
            });
        }

        // Stage the plugin into the known plugins directory next to the bundled
        // standard libraries and load it from there, so `require("scope")` /
        // `require("shell")` resolve without the user staging them by hand
        // (issue #206). The original path is kept as the plugin's identity so
        // `!plugin reload` re-copies the (possibly edited) source.
        let dest = stage_plugin(dir, &source, plugin_name.as_str())?;

        let plugin = Plugin::new(
            plugin_name.clone(),
            source,
            dest,
            logger.clone().with_source((*plugin_name).clone()),
            interrupt.clone(),
        )
        .map_err(|err| err.lines().next().unwrap_or_default().to_string())?;
        for (legacy, byte, line) in RecvHooks::DEPRECATED {
            if plugin.defines(legacy) {
                warning!(
                    logger,
                    "Plugin \"{}\": {} is deprecated, as the message it gets is split differently in the TUI and in headless mode. Use {} (whole lines) or {} (single bytes) instead",
                    plugin_name,
                    legacy,
                    line,
                    byte
                );
            }
        }
        let unknown = plugin.unknown_config_keys();
        if !unknown.is_empty() {
            warning!(
                logger,
                "Plugin \"{}\": scope does not know M.config.{}; check the spelling",
                plugin_name,
                unknown.join(", M.config.")
            );
        }

        Ok(plugin)
    }

    fn start_plugin(
        gate: &mut PluginEngineGate,
        mut plugin: Plugin,
        plugin_list: &mut HashMap<Arc<String>, Plugin>,
    ) {
        plugin.spawn_method_call(gate, "on_load", (), false);
        plugin_list.insert(plugin.name(), plugin);
    }

    /// The path of a plugin file as typed: `.lua` is optional.
    fn lua_path(filepath: &str) -> PathBuf {
        let path = PathBuf::from(filepath);
        if path.extension().is_none() {
            path.with_extension("lua")
        } else {
            path
        }
    }

    /// The file `!plugin load <filepath>` reloads a loaded plugin from: the
    /// one typed when it exists, else the one the plugin came from.
    fn reload_source(filepath: &str, current: &Path) -> PathBuf {
        let given = Self::lua_path(filepath);
        if given.exists() {
            given
        } else {
            current.to_path_buf()
        }
    }

    fn list_suites(plugin_list: &HashMap<Arc<String>, Plugin>, logger: &Logger) {
        let mut suites = plugin_list
            .iter()
            .map(|(name, plugin)| (name.to_string(), plugin.tests().len()))
            .filter(|(_, tests)| *tests > 0)
            .map(|(name, tests)| {
                format!("{name} ({tests} test{})", if tests == 1 { "" } else { "s" })
            })
            .collect::<Vec<_>>();
        suites.sort();

        if suites.is_empty() {
            info!(
                logger,
                "No loaded plugin has tests (functions named test_*)"
            );
        } else {
            info!(
                logger,
                "Test suites: {}. Run one with !test <plugin>",
                suites.join(", ")
            );
        }
    }

    /// `!test <args>`: starts the suite they select, or queues it behind the
    /// running one, or holds it until its plugin's reload is done.
    fn run_tests(
        args: Vec<String>,
        report: Option<Sender<SuiteReport>>,
        plugin_list: &mut HashMap<Arc<String>, Plugin>,
        reloads: &HashMap<Arc<String>, Plugin>,
        gate: &mut PluginEngineGate,
        suites: &mut Suites,
        private: &PluginEngineConnections,
    ) {
        let catalog = plugin_list
            .iter()
            .map(|(name, plugin)| (name.clone(), reloads.get(name).unwrap_or(plugin).tests()))
            .collect::<Vec<_>>();
        let selection = match suite::select(&args, &catalog) {
            Ok(selection) => selection,
            Err(err) => {
                error!(private.logger, "{}", err);
                send_report(report, SuiteReport::NotRun);
                return;
            }
        };

        if suites.has(&selection.plugin) {
            error!(
                private.logger,
                "A test suite of plugin \"{}\" is already running or waiting", selection.plugin
            );
            send_report(report, SuiteReport::NotRun);
            return;
        }

        // Selected from the reloaded plugin, which runs it once loaded.
        if reloads.contains_key(&selection.plugin) {
            suites.reloading.push((selection.plugin, args, report));
            return;
        }

        if let Some((running, _)) = &suites.running {
            info!(
                private.logger,
                "Test suite of \"{}\" queued: it runs after the one of \"{}\"",
                selection.plugin,
                running
            );
            suites.queued.push_back((selection, report));
            return;
        }

        Self::start_suite(selection, report, plugin_list, gate, suites, private);
    }

    fn start_suite(
        selection: suite::Selection,
        report: Option<Sender<SuiteReport>>,
        plugin_list: &mut HashMap<Arc<String>, Plugin>,
        gate: &mut PluginEngineGate,
        suites: &mut Suites,
        private: &PluginEngineConnections,
    ) {
        let Some(plugin) = plugin_list.get_mut(&selection.plugin) else {
            error!(
                private.logger,
                "Plugin \"{}\" is no longer loaded: its test suite was dropped", selection.plugin
            );
            send_report(report, SuiteReport::NotRun);
            return;
        };

        if !private.is_connected() {
            warning!(
                private.logger,
                "The interface is not connected: calls to the device fail with \"disconnected\""
            );
        }

        let total = selection.tests.len();
        match plugin.spawn_test_suite(gate, selection.tests) {
            Some(method_id) => {
                private.report_suite(TestEvent::Started {
                    suite: method_id,
                    plugin: selection.plugin.to_string(),
                    total,
                });
                suites.running = Some((selection.plugin, method_id));
                suites.report = report;
                suites.passed = 0;
                suites.failed = 0;
                suites.skipped = 0;
                suites.total = total;
            }
            None => {
                error!(
                    private.logger,
                    "Plugin \"{}\" is being unloaded", selection.plugin
                );
                send_report(report, SuiteReport::NotRun);
            }
        }
    }
}

/// A `!test`'s plugin, its args and who learns how the suite ended.
type HeldSuite = (Arc<String>, Vec<String>, Option<Sender<SuiteReport>>);

/// The `!test` suites: one runs at a time, so that two suites never talk to
/// the device at once; the others wait their turn.
#[derive(Default)]
struct Suites {
    running: Option<(Arc<String>, u64)>,
    /// `!test stop` asked the running suite to end.
    stopping: bool,
    /// The running suite's results so far, out of its `total` tests.
    passed: usize,
    failed: usize,
    skipped: usize,
    total: usize,
    /// Who learns how the running suite ended.
    report: Option<Sender<SuiteReport>>,
    queued: VecDeque<(suite::Selection, Option<Sender<SuiteReport>>)>,
    /// The `!test` args of suites whose plugin is being reloaded.
    reloading: Vec<HeldSuite>,
}

impl Suites {
    fn is_running_call(&self, plugin: &Arc<String>, method_id: u64) -> bool {
        self.running
            .as_ref()
            .is_some_and(|(running, id)| running == plugin && *id == method_id)
    }

    fn has(&self, plugin: &Arc<String>) -> bool {
        self.running
            .as_ref()
            .is_some_and(|(running, _)| running == plugin)
            || self
                .queued
                .iter()
                .any(|(queued, _)| &queued.plugin == plugin)
            || self.reloading.iter().any(|(held, ..)| held == plugin)
    }

    /// The `!test` args held for plugins whose reload is now done.
    fn take_reloaded(
        &mut self,
        reloads: &HashMap<Arc<String>, Plugin>,
    ) -> Vec<(Vec<String>, Option<Sender<SuiteReport>>)> {
        let (done, held) = std::mem::take(&mut self.reloading)
            .into_iter()
            .partition(|(plugin, ..)| !reloads.contains_key(plugin));
        self.reloading = held;
        done.into_iter()
            .map(|(_, args, report)| (args, report))
            .collect()
    }

    /// Whether the running call `method_id` of `plugin` must stop, taking a
    /// `!test stop` whose command the engine has not handled yet.
    fn take_stop(
        &mut self,
        plugin: &Arc<String>,
        method_id: u64,
        private: &PluginEngineConnections,
    ) -> bool {
        let stopping = self.is_running_call(plugin, method_id)
            && (private.interrupt.stop_suite.swap(false, Ordering::Relaxed) || self.stopping);
        self.stopping |= stopping;
        stopping
    }

    /// Ends the suites held for `plugin`'s reload, which an unload cancelled.
    fn drop_held(&mut self, plugin: &Arc<String>, private: &PluginEngineConnections) {
        let (dropped, held): (Vec<_>, Vec<_>) = std::mem::take(&mut self.reloading)
            .into_iter()
            .partition(|(held, ..)| held == plugin);
        self.reloading = held;
        for (_, _, report) in dropped {
            error!(
                private.logger,
                "Plugin \"{}\" is being unloaded: its test suite was dropped", plugin
            );
            send_report(report, SuiteReport::NotRun);
        }
    }

    /// The running suite is over: tell whoever waits for it how it went.
    fn end(&mut self, private: &PluginEngineConnections) {
        // A `!test stop` that came too late to stop it must not stop the next.
        private.interrupt.stop_suite.store(false, Ordering::Relaxed);
        if let Some((_, suite)) = self.running.take() {
            private.report_suite(TestEvent::Finished { suite });
        }
        let reported = self.passed + self.failed + self.skipped;
        send_report(
            self.report.take(),
            SuiteReport::Finished {
                passed: self.passed,
                failed: self.failed,
                skipped: self.skipped,
                stopped: self.stopping || reported < self.total,
            },
        );
        self.stopping = false;
    }

    /// Ends the running suite when it is one of `calls`, those of a plugin
    /// instance being unloaded, without waiting for its `Finish`.
    fn abandon(&mut self, calls: &HashSet<u64>, private: &PluginEngineConnections) {
        if self
            .running
            .as_ref()
            .is_some_and(|(_, id)| calls.contains(id))
        {
            self.stopping = true;
            self.end(private);
        }
    }
}

/// Answers `Unloaded` to every request of `calls` still waiting in the
/// engine, which stops those calls.
/// What `!help <plugin>` prints: the commands the plugin exports (with the
/// text of its `M.help` table, if any) and the tests `!test` can run.
fn log_plugin_help(name: &str, plugin: &Plugin, logger: &Logger) {
    let commands = plugin.commands();
    let tests = plugin.tests();
    if commands.is_empty() && tests.is_empty() {
        info!(logger, "Plugin \"{}\" has no commands", name);
        return;
    }

    if !commands.is_empty() {
        let texts = plugin.help_texts();
        info!(logger, "Commands of plugin \"{}\":", name);
        for command in commands {
            match texts.get(&command) {
                Some(text) => info!(logger, "  !{} {}: {}", name, command, text),
                None => info!(logger, "  !{} {}", name, command),
            }
        }
    }

    if !tests.is_empty() {
        let short = tests
            .iter()
            .map(|test| test.strip_prefix(suite::TEST_PREFIX).unwrap_or(test))
            .collect::<Vec<_>>();
        info!(
            logger,
            "Tests of plugin \"{}\": {} (run with !test {} [<test> ...])",
            name,
            short.join(", "),
            name
        );
    }
}

fn stop_calls(
    calls: &HashSet<u64>,
    waits: &mut WaitQueue<u64>,
    reqs: [&mut Vec<PluginMethodMessage<PluginExternalRequest>>; 2],
    gate: &PluginEngineGate,
) {
    cancel_calls(calls, waits, reqs, gate, || PluginResponse::Unloaded);
}

/// `!test stop`: stops the running suite and drops the queued ones.
fn stop_suites(
    suites: &mut Suites,
    plugin_list: &HashMap<Arc<String>, Plugin>,
    waits: &mut WaitQueue<u64>,
    reqs: [&mut Vec<PluginMethodMessage<PluginExternalRequest>>; 2],
    gate: &PluginEngineGate,
    private: &PluginEngineConnections,
) {
    let dropped = std::mem::take(&mut suites.queued)
        .into_iter()
        .map(|(_, report)| report)
        .chain(
            std::mem::take(&mut suites.reloading)
                .into_iter()
                .map(|(.., report)| report),
        )
        .map(|report| send_report(report, SuiteReport::NotRun))
        .count();

    match &suites.running {
        Some((plugin, _)) if suites.stopping => {
            info!(
                private.logger,
                "The test suite of \"{}\" is already stopping", plugin
            );
        }
        Some((plugin, method_id)) => {
            suites.stopping = true;
            // A teardown keeps its calls: the stop applies at the next test.
            if plugin_list.get(plugin).is_some_and(Plugin::stoppable) {
                cancel_calls(&HashSet::from([*method_id]), waits, reqs, gate, || {
                    PluginResponse::Raise(Interruption::Stopped.to_string())
                });
            }
            info!(private.logger, "Stopping the test suite of \"{}\"", plugin);
        }
        None => {
            private.interrupt.stop_suite.store(false, Ordering::Relaxed);
            info!(private.logger, "No test suite is running");
        }
    }

    if dropped > 0 {
        info!(private.logger, "Dropped {} queued test suite(s)", dropped);
    }
}

/// Answers `response` to the requests of `calls` waiting in the engine, and
/// returns whether there was one.
fn cancel_calls(
    calls: &HashSet<u64>,
    waits: &mut WaitQueue<u64>,
    reqs: [&mut Vec<PluginMethodMessage<PluginExternalRequest>>; 2],
    gate: &PluginEngineGate,
    response: impl Fn() -> PluginResponse,
) -> bool {
    let mut cancelled = false;
    for method_id in waits.cancel(Instant::now(), |method_id| calls.contains(method_id)) {
        gate.respond(method_id, response());
        cancelled = true;
    }
    for reqs in reqs {
        reqs.retain(|req| {
            if !calls.contains(&req.method_id) {
                return true;
            }
            gate.respond(req.method_id, response());
            cancelled = true;
            false
        });
    }
    cancelled
}

fn send_report(report: Option<Sender<SuiteReport>>, outcome: SuiteReport) {
    if let Some(report) = report {
        let _ = report.send(outcome);
    }
}

/// Sends the `send_and_wait` message whose turn has come, if any.
fn send_next_wait(
    waits: &mut WaitQueue<u64>,
    private: &PluginEngineConnections,
    gate: &PluginEngineGate,
) {
    while let Some(message) = waits.next_to_send(Instant::now()) {
        if private.is_connected() {
            private.transmit(message);
            return;
        }

        if let Some(method_id) = waits.refuse_next() {
            gate.respond(
                method_id,
                PluginResponse::SendAndWait(Err(WaitError::Disconnected)),
            );
        }
    }
}

/// Ends the `send_and_wait` call on the wire and every pending `recv`, as the
/// link they were waiting on dropped.
fn fail_on_disconnect(
    waits: &mut WaitQueue<u64>,
    recv_reqs: &mut Vec<PluginMethodMessage<PluginExternalRequest>>,
    gate: &PluginEngineGate,
) {
    if let Some(method_id) = waits.abort_active() {
        gate.respond(
            method_id,
            PluginResponse::SendAndWait(Err(WaitError::Disconnected)),
        );
    }
    for req in recv_reqs.drain(..) {
        gate.respond(req.method_id, disconnected_recv(&req.data));
    }
}

fn disconnected_recv(req: &PluginExternalRequest) -> PluginResponse {
    let err = "disconnected".to_string();
    match req {
        PluginExternalRequest::RttRecv { .. } => PluginResponse::RttRecv {
            err,
            message: vec![],
        },
        _ => PluginResponse::SerialRecv {
            err,
            message: vec![],
        },
    }
}

/// The plugin hooks that receive data from the active interface (issue #250).
/// Called with what is written to the `sim` port, as the simulated device.
const SIM_RECV_HOOK: &str = "on_sim_recv";

struct RecvHooks {
    /// The interface's module in `scope.lua` (`serial`, `rtt`).
    prefix: &'static str,
    /// Deprecated: called with each message on the RX bus as the interface
    /// published it — a line in the TUI, a byte (serial) or a read chunk (RTT)
    /// in headless.
    legacy: &'static str,
    /// Called once per received byte, with the byte as a number.
    byte: &'static str,
    /// Called once per received line, `\n` included; a partial line is never
    /// delivered.
    line: &'static str,
}

impl RecvHooks {
    const SERIAL: Self = Self {
        prefix: "serial",
        legacy: "on_serial_recv",
        byte: "on_serial_recv_byte",
        line: "on_serial_recv_line",
    };
    const RTT: Self = Self {
        prefix: "rtt",
        legacy: "on_rtt_recv",
        byte: "on_rtt_recv_byte",
        line: "on_rtt_recv_line",
    };
    /// Every deprecated hook with its replacements, as `(legacy, byte, line)`.
    const DEPRECATED: [(&'static str, &'static str, &'static str); 2] = [
        (Self::SERIAL.legacy, Self::SERIAL.byte, Self::SERIAL.line),
        (Self::RTT.legacy, Self::RTT.byte, Self::RTT.line),
    ];

    fn of(interface_type: &InterfaceType) -> Self {
        match interface_type {
            InterfaceType::Serial => Self::SERIAL,
            InterfaceType::Rtt => Self::RTT,
        }
    }
}

impl PluginEngineConnections {
    fn is_connected(&self) -> bool {
        let shared = self
            .interface_shared
            .read()
            .expect("Cannot get interface lock for read");
        match shared.deref() {
            InterfaceShared::Serial(serial) => {
                matches!(
                    serial.mode,
                    crate::interfaces::serial_if::SerialMode::Connected
                )
            }
            InterfaceShared::Rtt(rtt) => {
                matches!(rtt.mode, crate::interfaces::rtt_if::RttMode::Connected)
            }
        }
    }

    fn is_on_sim_port(&self) -> bool {
        let shared = self
            .interface_shared
            .read()
            .expect("Cannot get interface lock for read");
        matches!(shared.deref(), InterfaceShared::Serial(serial) if serial.port == SIM_PORT)
    }

    /// Sends `message` on the active interface, as the plugin engine.
    fn transmit(&self, message: Vec<u8>) {
        self.tx_producer.produce_without_loopback(
            Arc::new(TimedBytes {
                timestamp: Local::now(),
                message,
            }),
            self.tx_consumer.id(),
        );
    }

    // One argument per channel end or setting `main` wires in; bundling them
    // would only move the same list into a struct literal.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        logger: Logger,
        tx_producer: Producer<Arc<TimedBytes>>,
        tx_consumer: Consumer<Arc<TimedBytes>>,
        rx: Consumer<Arc<TimedBytes>>,
        interface_shared: Shared<InterfaceShared>,
        latency: u64,
        interface_type: InterfaceType,
        interface_cmd_sender: Sender<InterfaceCommand>,
        graphics_cmd_sender: Sender<GraphicsCommand>,
        plugins_dir: PathBuf,
        interrupt: Arc<PluginInterrupt>,
    ) -> Self {
        Self {
            logger,
            tx_producer,
            tx_consumer,
            rx,
            interface_shared,
            latency,
            interface_type,
            interface_cmd_sender,
            graphics_cmd_sender,
            plugins_dir,
            interrupt,
        }
    }

    /// Shows a suite's progress in the TUI's test panel.
    fn report_suite(&self, event: TestEvent) {
        let _ = self
            .graphics_cmd_sender
            .send(GraphicsCommand::TestSuite(event));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PluginEngine, PluginEngineCommand, PluginEngineConnections, PluginInterrupt, STDLIB,
        stage_plugin,
    };
    use crate::graphics::{
        graphics_task::GraphicsCommand,
        test_panel::{TestEvent, TestOutcome},
    };
    use crate::infra::{
        logger::{LogMessage, Logger},
        messages::TimedBytes,
        mpmc::{Channel, Consumer, Producer},
        task::Shared,
    };
    use crate::interfaces::{
        InterfaceCommand, InterfaceShared, InterfaceType,
        serial_if::{SerialCommand, SerialMode, SerialSetup, SerialShared},
        sim_port::SIM_PORT,
    };
    use chrono::Local;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    /// A self-cleaning unique temp directory (this crate has no tempfile dev-dep).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("scope-stage-test-{tag}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stdlib(name: &str) -> &'static str {
        STDLIB.iter().find(|(n, _)| *n == name).unwrap().1
    }

    #[test]
    fn stage_provisions_stdlib_and_copies_plugin() {
        let tmp = TempDir::new("provision");
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let source = src.join("myplug.lua");
        fs::write(&source, "-- plugin body\n").unwrap();

        let plugins = tmp.path().join("plugins");
        let dest = stage_plugin(&plugins, &source, "myplug").unwrap();

        assert_eq!(dest, plugins.join("myplug.lua"));
        assert_eq!(fs::read_to_string(&dest).unwrap(), "-- plugin body\n");
        assert_eq!(
            fs::read_to_string(plugins.join("scope.lua")).unwrap(),
            stdlib("scope.lua")
        );
        assert_eq!(
            fs::read_to_string(plugins.join("shell.lua")).unwrap(),
            stdlib("shell.lua")
        );
        assert_eq!(
            fs::read_to_string(plugins.join("codec").join("at.lua")).unwrap(),
            stdlib("codec/at.lua")
        );
    }

    #[test]
    fn stage_rewrites_a_stale_stdlib() {
        let tmp = TempDir::new("stale-stdlib");
        let plugins = tmp.path().join("plugins");
        fs::create_dir_all(&plugins).unwrap();
        fs::write(plugins.join("scope.lua"), "-- OLD\n").unwrap();

        let source = tmp.path().join("p.lua");
        fs::write(&source, "-- p\n").unwrap();
        stage_plugin(&plugins, &source, "p").unwrap();

        for (name, _) in STDLIB {
            assert_eq!(
                fs::read_to_string(plugins.join(name)).unwrap(),
                stdlib(name),
                "{name}"
            );
        }
    }

    #[test]
    fn restage_recopies_edited_source() {
        let tmp = TempDir::new("recopy");
        let plugins = tmp.path().join("plugins");
        let source = tmp.path().join("p.lua");

        fs::write(&source, "-- v1\n").unwrap();
        let dest = stage_plugin(&plugins, &source, "p").unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "-- v1\n");

        // Editing the source and re-staging re-copies it (the reload path).
        fs::write(&source, "-- v2\n").unwrap();
        let dest2 = stage_plugin(&plugins, &source, "p").unwrap();
        assert_eq!(dest2, dest);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "-- v2\n");
    }

    #[test]
    fn stage_is_noop_copy_when_source_is_destination() {
        let tmp = TempDir::new("same-file");
        let plugins = tmp.path().join("plugins");
        fs::create_dir_all(&plugins).unwrap();
        // Loading directly from the plugins dir: source == destination.
        let source = plugins.join("p.lua");
        fs::write(&source, "-- inplace\n").unwrap();

        let dest = stage_plugin(&plugins, &source, "p").unwrap();
        assert_eq!(dest, source);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "-- inplace\n");
    }

    const MODEM_PLUGIN: &str = r#"
local scope = require("scope")
local at = scope.codec.at
local serial = scope.serial
local test = scope.test

local M = {
    config = {
        send_prefix = "modem at",
        ignore_msg = { "uart.*" },
        error_pattern = "\\+CME ERROR: .*",
        default_timeout = 2000,
    },
}

function M.test_cops()
    local lines, matched = serial.send_and_wait("AT+COPS?")
    test.assert(lines, matched)
    test.assert_eq(matched, "OK")
    test.assert_eq(at.decode(lines).provider, "TIMBrasil")
end

function M.test_error()
    test.assert_eq({ serial.send_and_wait("AT+CSQ") }, { nil, "+CME ERROR: 10" })
end

function M.test_timeout()
    test.assert_eq({ serial.send_and_wait("AT+SILENT", "OK", 100) }, { nil, "timeout" })
end

return M
"#;

    fn modem_reply(command: &[u8]) -> Option<&'static [u8]> {
        match command {
            b"modem at AT+COPS?\r\n" => {
                Some(b"uart:~$ modem at AT+COPS?\r\n\r\n+COPS: 0,0,\"TIMBrasil\",7\r\n\r\nOK\r\n")
            }
            b"modem at AT+CGATT?\r\n" => Some(b"uart:~$ modem at AT+CGATT?\r\n+CGATT: 1\r\nOK\r\n"),
            b"modem at AT+CSQ\r\n" => Some(b"uart:~$ modem at AT+CSQ\r\n+CME ERROR: 10\r\n"),
            b"modem at AT+NOECHO\r\n" => Some(b"OK\r\n"),
            b"AT\r\n" => Some(b"AT\r\r\nOK\r\n"),
            b"AT+CPIN?\r\n" => Some(b"AT+CPIN?\r\r\n+CPIN: READY\r\n\r\nOK\r\n"),
            b"AT+CSQ\r\n" => Some(b"AT+CSQ\r\r\n+CSQ: 99,99\r\n\r\nOK\r\n"),
            b"AT+CEREG?\r\n" => Some(b"AT+CEREG?\r\r\n+CEREG: 0,5\r\n\r\nOK\r\n"),
            b"AT+COPS?\r\n" => Some(b"AT+COPS?\r\r\n+COPS: 0,0,\"TIM\",7\r\n\r\nOK\r\n"),
            b"AT+CGDCONT?\r\n" => Some(
                b"AT+CGDCONT?\r\r\n+CGDCONT: 1,\"IP\",\"internet\",\"0.0.0.0\",0,0\r\n\r\nOK\r\n",
            ),
            _ => None,
        }
    }

    /// The plugin engine on a temporary plugins directory, with a fake modem
    /// answering on the RX bus what the engine sends on the TX bus.
    struct Rig {
        tmp: TempDir,
        sender: mpsc::Sender<PluginEngineCommand>,
        engine: Option<PluginEngine>,
        wire: Consumer<Arc<TimedBytes>>,
        device: Producer<Arc<TimedBytes>>,
        interface: mpsc::Receiver<InterfaceCommand>,
        on_sim_port: bool,
        logs: mpsc::Receiver<LogMessage>,
        graphics: mpsc::Receiver<GraphicsCommand>,
        seen: Vec<String>,
        sent: Vec<Vec<u8>>,
        interrupt: Arc<PluginInterrupt>,
    }

    impl Rig {
        fn new(tag: &str) -> Self {
            Self::with_link(tag, SerialMode::Connected)
        }

        fn with_link(tag: &str, mode: SerialMode) -> Self {
            Self::build(tag, mode, false)
        }

        fn on_sim_port(tag: &str) -> Self {
            Self::build(tag, SerialMode::Connected, true)
        }

        fn build(tag: &str, mode: SerialMode, on_sim_port: bool) -> Self {
            let tmp = TempDir::new(tag);
            let mut tx = Channel::default();
            let wire = tx.new_consumer();
            let engine_tx = tx.new_consumer();
            let tx = Arc::new(tx);
            let mut rx = Channel::default();
            let engine_rx = rx.new_consumer();
            let device = Arc::new(rx).new_producer();

            let (logger, logs) = Logger::new("test".to_string());
            let interrupt = Arc::new(PluginInterrupt::default());
            let (interface_sender, interface) = mpsc::channel();
            let (graphics_sender, graphics) = mpsc::channel();
            let (sender, receiver) = mpsc::channel();
            let engine = PluginEngine::spawn_plugin_engine(
                PluginEngineConnections::new(
                    logger,
                    tx.new_producer(),
                    engine_tx,
                    engine_rx,
                    Shared::new(InterfaceShared::Serial({
                        let mut shared = SerialShared::new(SerialSetup::default());
                        shared.mode = mode;
                        if on_sim_port {
                            shared.port = SIM_PORT.to_string();
                        }
                        shared
                    })),
                    100,
                    InterfaceType::Serial,
                    interface_sender,
                    graphics_sender,
                    tmp.path().join("plugins"),
                    interrupt.clone(),
                ),
                sender.clone(),
                receiver,
            );

            Self {
                tmp,
                sender,
                engine: Some(engine),
                wire,
                device,
                interface,
                on_sim_port,
                logs,
                graphics,
                seen: vec![],
                sent: vec![],
                interrupt,
            }
        }

        /// The test panel's events, up to the end of the next suite.
        fn suite_events(&self) -> Vec<TestEvent> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut events = vec![];

            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.graphics.recv_timeout(left) {
                    Ok(GraphicsCommand::TestSuite(event)) => {
                        let finished = matches!(event, TestEvent::Finished { .. });
                        events.push(event);
                        if finished {
                            return events;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => panic!("the suite never finished: {events:#?}"),
                }
            }
        }

        fn load(&mut self, name: &str, code: &str) {
            let source = self.tmp.path().join(format!("{name}.lua"));
            fs::write(&source, code).unwrap();
            let loaded = format!("Plugin \"{name}\" loaded");
            let before = self.count(&loaded);
            self.send(PluginEngineCommand::LoadPlugin {
                filepath: source.to_str().unwrap().to_string(),
            });
            self.wait_until(&format!("\"{loaded}\""), |rig| rig.count(&loaded) > before);
        }

        fn count(&self, text: &str) -> usize {
            self.seen.iter().filter(|line| line.contains(text)).count()
        }

        fn send(&self, command: PluginEngineCommand) {
            self.sender.send(command).unwrap();
        }

        fn test(&self, args: &[&str]) {
            self.send(PluginEngineCommand::RunTests {
                args: args.iter().map(|arg| arg.to_string()).collect(),
                report: None,
            });
        }

        fn wait_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(self) {
                assert!(
                    Instant::now() < deadline,
                    "no {what} in {:#?}\nsent: {:?}",
                    self.seen,
                    self.sent
                );
                while let Ok(command) = self.wire.try_recv() {
                    if self.on_sim_port {
                        self.send(PluginEngineCommand::SimReceived {
                            message: command.message.clone(),
                        });
                    } else if let Some(reply) = modem_reply(&command.message) {
                        self.receive(reply);
                    }
                    self.sent.push(command.message.clone());
                }
                while let Ok(command) = self.interface.try_recv() {
                    if let InterfaceCommand::Serial(SerialCommand::SimSend(bytes)) = command {
                        self.receive(&bytes);
                    }
                }
                self.seen
                    .extend(self.logs.try_iter().map(|log| log.message));
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn receive(&self, bytes: &[u8]) {
            self.device.produce(Arc::new(TimedBytes {
                timestamp: Local::now(),
                message: bytes.to_vec(),
            }));
        }

        fn wait_for_log(&mut self, text: &str) {
            self.wait_until(&format!("\"{text}\""), |rig| {
                rig.seen.iter().any(|line| line.contains(text))
            });
        }

        fn report(&self, source: &str) -> Vec<&String> {
            self.seen
                .iter()
                .filter(|line| line.starts_with(source))
                .collect()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            if let Some(engine) = self.engine.take() {
                let _ = self.sender.send(PluginEngineCommand::Exit);
                engine.join();
            }
        }
    }

    #[test]
    fn a_test_suite_talks_to_the_device_through_send_and_wait() {
        let mut rig = Rig::new("suite");
        rig.load("modem", MODEM_PLUGIN);

        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] [1/3] cops: pass",
                "[modem:test] [2/3] error: pass",
                "[modem:test] [3/3] timeout: pass",
                "[modem:test] 3 passed, 0 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    const SILENT_PLUGIN: &str = r#"
local serial = require("scope").serial

local M = {}

function M.test_silent()
    serial.send_and_wait("AT+SILENT", "OK", 60000)
end

return M
"#;

    #[test]
    fn unloading_a_plugin_mid_suite_lets_its_tests_run_again() {
        let mut rig = Rig::new("unload-mid-suite");
        let silent = b"modem at AT+SILENT\r\n".to_vec();
        let sent_silent = |rig: &Rig| rig.sent.iter().filter(|sent| **sent == silent).count();

        rig.load(
            "modem",
            &SILENT_PLUGIN.replace(
                "local M = {}",
                "local M = { config = { send_prefix = \"modem at\" } }",
            ),
        );
        rig.test(&["modem"]);
        rig.wait_until("AT+SILENT on the wire", |rig| sent_silent(rig) == 1);

        rig.send(PluginEngineCommand::UnloadPlugin {
            plugin_name: "modem".to_string(),
        });
        rig.wait_for_log("[modem:test] Stopped: the plugin was unloaded");
        rig.wait_for_log("Plugin \"modem\" unloaded");

        rig.load(
            "modem",
            &SILENT_PLUGIN.replace(
                "local M = {}",
                "local M = { config = { send_prefix = \"modem at\" } }",
            ),
        );
        rig.test(&["modem"]);
        rig.wait_until("AT+SILENT on the wire again", |rig| sent_silent(rig) == 2);

        assert!(
            !rig.seen.iter().any(|line| line.contains("already running")),
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn the_example_suite_runs_against_a_modem() {
        let mut rig = Rig::new("example-suite");
        rig.load("auto_test", include_str!("../../plugins/auto_test.lua"));

        rig.test(&["auto_test"]);
        rig.wait_for_log("[auto_test:test] 4 passed, 0 failed, 1 skipped");

        assert_eq!(
            rig.report("[auto_test:test] ["),
            [
                "[auto_test:test] [1/5] sim_ready: pass",
                "[auto_test:test] [2/5] signal: skip",
                "[auto_test:test] [3/5] registered: pass",
                "[auto_test:test] [4/5] on_lte: pass",
                "[auto_test:test] [5/5] apn: pass",
            ]
        );
    }

    #[test]
    fn the_example_suite_passes_against_the_simulated_modem() {
        let mut rig = Rig::on_sim_port("example-sim");
        rig.load("modem_sim", include_str!("../../plugins/modem_sim.lua"));
        rig.load("auto_test", include_str!("../../plugins/auto_test.lua"));

        rig.test(&["auto_test"]);
        rig.wait_for_log("[auto_test:test] 5 passed, 0 failed, 0 skipped");

        assert_eq!(
            rig.report("[auto_test:test] ["),
            [
                "[auto_test:test] [1/5] sim_ready: pass",
                "[auto_test:test] [2/5] signal: pass",
                "[auto_test:test] [3/5] registered: pass",
                "[auto_test:test] [4/5] on_lte: pass",
                "[auto_test:test] [5/5] apn: pass",
            ]
        );
    }

    #[test]
    fn sim_send_off_the_sim_port_is_dropped_with_a_warning() {
        let mut rig = Rig::new("sim-off");
        rig.load(
            "device",
            r#"
local scope = require("scope")
local M = {}
function M.answer()
    scope.sim.send("OK\r\n")
    scope.log.info("answered")
end
return M
"#,
        );

        rig.send(PluginEngineCommand::UserCommand {
            plugin_name: "device".to_string(),
            command: "answer".to_string(),
            options: vec![],
        });
        rig.wait_for_log("answered");

        assert_eq!(
            rig.count("Plugin requested :sim.send but the serial port is not \"sim\""),
            1,
            "{:#?}",
            rig.seen
        );
        assert!(
            rig.interface.try_iter().all(|command| !matches!(
                command,
                InterfaceCommand::Serial(SerialCommand::SimSend(_))
            )),
            "nothing may reach the serial task off the sim port"
        );
    }

    #[test]
    fn a_device_without_echo_is_pointed_at_sync_on_echo_once() {
        let mut rig = Rig::new("no-echo");
        rig.load(
            "noecho",
            r#"
local scope = require("scope")
local M = { config = { send_prefix = "modem at", default_timeout = 200 } }

function M.test_a()
    local _, err = scope.serial.send_and_wait("AT+NOECHO")
    scope.log.info("a: " .. err)
end

function M.test_b()
    local _, err = scope.serial.send_and_wait("AT+NOECHO")
    scope.log.info("b: " .. err)
end

function M.test_c()
    M.config.sync_on_echo = false
    local _, matched = scope.serial.send_and_wait("AT+NOECHO")
    scope.log.info("c: " .. matched)
end

return M
"#,
        );

        rig.test(&["noecho"]);
        rig.wait_for_log("[noecho:test] c: OK");

        assert!(
            rig.count("[noecho:test] a: timeout") == 1,
            "{:#?}",
            rig.seen
        );
        assert!(
            rig.count("[noecho:test] b: timeout") == 1,
            "{:#?}",
            rig.seen
        );
        assert_eq!(
            rig.count("config.sync_on_echo = false"),
            1,
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn unloading_a_plugin_mid_suite_reports_the_suite_as_stopped() {
        let mut rig = Rig::new("unload-report");
        let silent = b"modem at AT+SILENT\r\n".to_vec();
        rig.load(
            "modem",
            &SILENT_PLUGIN.replace(
                "local M = {}",
                "local M = { config = { send_prefix = \"modem at\" } }",
            ),
        );
        let (report, outcome) = std::sync::mpsc::channel();
        rig.send(PluginEngineCommand::RunTests {
            args: vec!["modem".to_string()],
            report: Some(report),
        });
        rig.wait_until("AT+SILENT on the wire", |rig| rig.sent.contains(&silent));

        rig.send(PluginEngineCommand::UnloadPlugin {
            plugin_name: "modem".to_string(),
        });

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 0,
                stopped: true,
            })
        );
        assert!(
            matches!(rig.suite_events().last(), Some(TestEvent::Finished { .. })),
            "the test panel still shows the suite as running"
        );
    }

    const RESULTS_PLUGIN: &str = r#"
local test = require("scope").test

local M = {}

function M.test_pass() end

function M.test_fail()
    test.assert(false)
end

function M.test_skip()
    test.skip()
end

return M
"#;

    #[test]
    fn a_suite_asked_for_during_a_reload_runs_on_the_reloaded_plugin() {
        let mut rig = Rig::new("reload-test");
        rig.load("demo", RESULTS_PLUGIN);

        let source = rig.tmp.path().join("demo.lua");
        fs::write(
            &source,
            "local M = {}\nfunction M.test_one() end\nfunction M.test_two() end\nreturn M\n",
        )
        .unwrap();
        rig.send(PluginEngineCommand::LoadPlugin {
            filepath: source.to_str().unwrap().to_string(),
        });
        let outcome = run_with_report(&rig, "demo");

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 2,
                failed: 0,
                skipped: 0,
                stopped: false,
            })
        );
    }

    const SLOW_UNLOAD_PLUGIN: &str = r#"
local scope = require("scope")
local M = {}
function M.on_unload() scope.sys.sleep_ms(300) end
function M.test_old() end
return M
"#;

    fn reload_as(rig: &Rig, name: &str, code: &str) {
        let source = rig.tmp.path().join(format!("{name}.lua"));
        fs::write(&source, code).unwrap();
        rig.send(PluginEngineCommand::LoadPlugin {
            filepath: source.to_str().unwrap().to_string(),
        });
    }

    fn run_args_with_report(rig: &Rig, args: &[&str]) -> mpsc::Receiver<super::SuiteReport> {
        let (report, outcome) = mpsc::channel();
        rig.send(PluginEngineCommand::RunTests {
            args: args.iter().map(|arg| arg.to_string()).collect(),
            report: Some(report),
        });
        outcome
    }

    #[test]
    fn a_test_only_the_reloaded_file_has_runs_when_asked_for_during_the_reload() {
        let mut rig = Rig::new("reload-new-test");
        rig.load("slow", SLOW_UNLOAD_PLUGIN);

        reload_as(
            &rig,
            "slow",
            &SLOW_UNLOAD_PLUGIN.replace("test_old", "test_new"),
        );
        let outcome = run_args_with_report(&rig, &["slow", "new"]);

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 1,
                failed: 0,
                skipped: 0,
                stopped: false,
            })
        );
    }

    #[test]
    fn unloading_a_plugin_twice_unloads_it_once() {
        let mut rig = Rig::new("unload-twice");
        rig.load("slow", SLOW_UNLOAD_PLUGIN);

        for _ in 0..2 {
            rig.send(PluginEngineCommand::UnloadPlugin {
                plugin_name: "slow".to_string(),
            });
        }
        rig.wait_for_log("Plugin \"slow\" unloaded");
        rig.load("slow", SLOW_UNLOAD_PLUGIN);

        assert_eq!(rig.count("Plugin \"slow\" unloaded"), 1, "{:#?}", rig.seen);
        assert_eq!(rig.count("is already being unloaded"), 1, "{:#?}", rig.seen);
    }

    #[test]
    fn loading_a_plugin_while_it_unloads_reloads_it() {
        let mut rig = Rig::new("load-while-unloading");
        rig.load("slow", SLOW_UNLOAD_PLUGIN);

        rig.send(PluginEngineCommand::UnloadPlugin {
            plugin_name: "slow".to_string(),
        });
        reload_as(
            &rig,
            "slow",
            &SLOW_UNLOAD_PLUGIN.replace("test_old", "test_new"),
        );
        let outcome = run_args_with_report(&rig, &["slow", "new"]);

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 1,
                failed: 0,
                skipped: 0,
                stopped: false,
            })
        );
        rig.wait_for_log("Plugin \"slow\" reloaded");
    }

    #[test]
    fn unloading_a_plugin_while_it_reloads_drops_its_held_suite() {
        let mut rig = Rig::new("unload-while-reloading");
        rig.load("slow", SLOW_UNLOAD_PLUGIN);

        reload_as(&rig, "slow", SLOW_UNLOAD_PLUGIN);
        let outcome = run_args_with_report(&rig, &["slow"]);
        rig.send(PluginEngineCommand::UnloadPlugin {
            plugin_name: "slow".to_string(),
        });

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::NotRun)
        );
        rig.wait_for_log("Plugin \"slow\" unloaded");
        assert_eq!(rig.count("reloaded"), 0, "{:#?}", rig.seen);
    }

    #[test]
    fn a_suite_reports_each_result_to_the_test_panel() {
        let mut rig = Rig::new("panel");
        rig.load("demo", RESULTS_PLUGIN);

        rig.test(&["demo"]);
        let events = rig.suite_events();

        let Some(TestEvent::Started { suite, .. }) = events.first().cloned() else {
            panic!("{events:#?}");
        };
        assert_eq!(
            events,
            [
                TestEvent::Started {
                    suite,
                    plugin: "demo".to_string(),
                    total: 3,
                },
                TestEvent::Result {
                    suite,
                    index: 0,
                    outcome: TestOutcome::Pass,
                },
                TestEvent::Result {
                    suite,
                    index: 1,
                    outcome: TestOutcome::Fail,
                },
                TestEvent::Result {
                    suite,
                    index: 2,
                    outcome: TestOutcome::Skip,
                },
                TestEvent::Finished { suite },
            ]
        );
    }

    #[test]
    fn a_queued_suite_opens_its_panel_when_its_turn_comes() {
        let mut rig = Rig::new("panel-queue");
        rig.load(
            "first",
            "local M = {}\nfunction M.test_slow() require('scope').sys.sleep_ms(200) end\nreturn M",
        );
        rig.load(
            "second",
            "local M = {}\nfunction M.test_quick() end\nreturn M",
        );

        rig.test(&["first"]);
        rig.test(&["second"]);
        let plugins = [rig.suite_events(), rig.suite_events()].map(|events| {
            events
                .iter()
                .map(|event| match event {
                    TestEvent::Started { plugin, .. } => format!("started {plugin}"),
                    TestEvent::Result { index, outcome, .. } => format!("{index} {outcome:?}"),
                    TestEvent::Finished { .. } => "finished".to_string(),
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(
            plugins,
            [
                ["started first", "0 Pass", "finished"],
                ["started second", "0 Pass", "finished"],
            ]
        );
    }

    const CGATT_PLUGIN: &str = r#"
local scope = require("scope")
local test = scope.test

local M = { config = { send_prefix = "modem at", ignore_msg = { "uart.*" } } }

function M.test_cgatt()
    local lines = scope.serial.send_and_wait("AT+CGATT?")
    test.assert_eq(lines, { "+CGATT: 1" })
end

return M
"#;

    #[test]
    fn send_and_wait_calls_of_two_plugins_take_turns() {
        let mut rig = Rig::new("two-plugins");
        rig.load("cgatt", CGATT_PLUGIN);
        rig.load("modem", MODEM_PLUGIN);

        rig.test(&["cgatt"]);
        rig.test(&["modem", "cops"]);
        rig.wait_until("both summaries", |rig| {
            rig.seen
                .iter()
                .filter(|line| line.contains(" passed, "))
                .count()
                == 2
        });

        assert_eq!(
            rig.report("[cgatt:test]"),
            [
                "[cgatt:test] [1/1] cgatt: pass",
                "[cgatt:test] 1 passed, 0 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] [1/1] cops: pass",
                "[modem:test] 1 passed, 0 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    const BAD_CALL_PLUGIN: &str = r#"
local scope = require("scope")

local M = {}

function M.test_bad()
    scope.log.info(nil)
end

function M.test_good() end

return M
"#;

    #[test]
    fn a_library_call_the_engine_rejects_fails_only_its_test() {
        let mut rig = Rig::new("bad-call");
        rig.load("modem", BAD_CALL_PLUGIN);

        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        let report = rig.report("[modem:test]");
        assert!(
            report[0] == "[modem:test] bad: 7: :log.info: Cannot get second table entry as String",
            "{:#?}",
            rig.seen
        );
        assert_eq!(
            report[1..],
            [
                "[modem:test] [1/2] bad: fail",
                "[modem:test] [2/2] good: pass",
                "[modem:test] 1 passed, 1 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    const BYE_PLUGIN: &str = r#"
local scope = require("scope")

local M = { config = { send_prefix = "modem at" } }

function M.test_silent()
    scope.serial.send_and_wait("AT+SILENT", "OK", 60000)
end

function M.on_unload()
    local lines = scope.serial.send_and_wait("AT+CGATT?")
    scope.log.info("bye: " .. tostring(lines and lines[1]))
end

return M
"#;

    #[test]
    fn on_unload_reaches_the_device_while_a_suite_waits() {
        let mut rig = Rig::new("unload-talks");
        rig.load("modem", BYE_PLUGIN);
        rig.test(&["modem"]);
        rig.wait_until("AT+SILENT on the wire", |rig| {
            rig.sent.contains(&b"modem at AT+SILENT\r\n".to_vec())
        });

        rig.send(PluginEngineCommand::UnloadPlugin {
            plugin_name: "modem".to_string(),
        });
        rig.wait_for_log("[modem:on_unload] bye: +CGATT: 1");

        assert!(
            rig.seen
                .iter()
                .any(|line| line == "[modem:test] Stopped: the plugin was unloaded"),
            "{:#?}",
            rig.seen
        );
    }

    const INVALID_PATTERN_PLUGIN: &str = r#"
local scope = require("scope")
local test = scope.test

local M = {}

function M.test_invalid()
    local ok, err = pcall(scope.serial.send_and_wait, "AT", { expected = "+CSQ", retries = 3, retry_interval = 60000 })
    test.assert(not ok)
    test.assert_eq(err, ':send_and_wait: invalid expected pattern "+CSQ": repetition operator missing expression')
end

return M
"#;

    #[test]
    fn an_invalid_pattern_raises_at_once_without_retries() {
        let mut rig = Rig::new("invalid-pattern");
        rig.load("modem", INVALID_PATTERN_PLUGIN);

        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] [1/1] invalid: pass",
                "[modem:test] 1 passed, 0 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
        assert!(rig.sent.is_empty(), "{:?}", rig.sent);
    }

    const DISCONNECTED_PLUGIN: &str = r#"
local scope = require("scope")
local test = scope.test

local M = {}

function M.test_disconnected()
    test.assert_eq({ scope.serial.send_and_wait("AT", "OK", 60000) }, { nil, "disconnected" })
    test.assert_eq({ scope.serial.recv({ timeout_ms = 60000 }) }, { "disconnected", {} })
end

return M
"#;

    #[test]
    fn a_call_fails_at_once_while_the_interface_is_disconnected() {
        let mut rig = Rig::with_link("disconnected", SerialMode::Reconnecting);
        rig.load("modem", DISCONNECTED_PLUGIN);

        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        assert!(
            rig.seen
                .iter()
                .any(|line| line.contains("The interface is not connected")),
            "{:#?}",
            rig.seen
        );
        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] [1/1] disconnected: pass",
                "[modem:test] 1 passed, 0 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
        assert!(rig.sent.is_empty(), "{:?}", rig.sent);
    }

    const LOOP_PLUGIN: &str = r#"
local scope = require("scope")

local M = { config = { send_prefix = "modem at" } }

function M.test_loop()
    while true do end
end

function M.test_wait()
    scope.serial.send_and_wait("AT+SILENT", "OK", 60000)
end

function M.test_next() end

return M
"#;

    fn loop_plugin(test_timeout: Option<u64>) -> String {
        match test_timeout {
            Some(ms) => LOOP_PLUGIN.replace(
                "send_prefix = \"modem at\"",
                &format!("send_prefix = \"modem at\", test_timeout = {ms}"),
            ),
            None => LOOP_PLUGIN.to_string(),
        }
    }

    #[test]
    fn test_timeout_ends_an_endless_loop_and_a_long_wait() {
        let mut rig = Rig::new("test-timeout");
        rig.load("modem", &loop_plugin(Some(200)));

        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] loop: the test ran past config.test_timeout (200 ms)",
                "[modem:test] [1/3] loop: fail",
                "[modem:test] wait: 11: the test ran past config.test_timeout (200 ms)",
                "[modem:test] [2/3] wait: fail",
                "[modem:test] [3/3] next: pass",
                "[modem:test] 1 passed, 2 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    const SLEEP_PLUGIN: &str = r#"
local scope = require("scope")
local M = { config = { test_timeout = TIMEOUT } }

function M.test_sleep()
    scope.sys.sleep_ms(60000)
end

function M.test_next()
end

return M
"#;

    #[test]
    fn test_timeout_ends_a_long_sleep() {
        let mut rig = Rig::new("sleep-timeout");
        rig.load("modem", &SLEEP_PLUGIN.replace("TIMEOUT", "200"));

        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] sleep: 6: the test ran past config.test_timeout (200 ms)",
                "[modem:test] [1/2] sleep: fail",
                "[modem:test] [2/2] next: pass",
                "[modem:test] 1 passed, 1 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn test_stop_ends_a_long_sleep() {
        let mut rig = Rig::new("sleep-stop");
        rig.load("modem", &SLEEP_PLUGIN.replace("TIMEOUT", "nil"));

        rig.test(&["modem"]);
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
        rig.wait_for_log("passed,");

        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] sleep: skipped: the suite was stopped by !test stop",
                "[modem:test] [1/2] sleep: skip",
                "[modem:test] the suite was stopped by !test stop",
                "[modem:test] 0 passed, 0 failed, 2 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn test_stop_ends_a_suite_stuck_in_an_endless_loop() {
        let mut rig = Rig::new("test-stop");
        rig.load("modem", &loop_plugin(None));

        rig.test(&["modem"]);
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
        rig.wait_for_log("passed,");

        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] loop: skipped: the suite was stopped by !test stop",
                "[modem:test] [1/3] loop: skip",
                "[modem:test] the suite was stopped by !test stop",
                "[modem:test] 0 passed, 0 failed, 3 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    fn run_with_report(rig: &Rig, plugin: &str) -> mpsc::Receiver<super::SuiteReport> {
        let (report, outcome) = mpsc::channel();
        rig.send(PluginEngineCommand::RunTests {
            args: vec![plugin.to_string()],
            report: Some(report),
        });
        outcome
    }

    #[test]
    fn a_test_interrupted_by_a_stop_is_skipped_in_the_report_and_on_the_panel() {
        let mut rig = Rig::new("stop-report");
        rig.load("modem", &SLEEP_PLUGIN.replace("TIMEOUT", "nil"));

        let outcome = run_with_report(&rig, "modem");
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 2,
                stopped: true,
            })
        );
        let outcomes = rig
            .suite_events()
            .into_iter()
            .filter_map(|event| match event {
                TestEvent::Result { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes, [TestOutcome::Skip, TestOutcome::Skip]);
    }

    const STUBBORN_PLUGIN: &str = r#"
local M = { config = { test_timeout = TIMEOUT } }

function M.test_stubborn()
    while true do
        pcall(function()
            for _ = 1, 1000 do end
        end)
    end
end

function M.test_next() end

return M
"#;

    #[test]
    fn a_test_that_catches_the_stop_is_interrupted_until_it_ends() {
        let mut rig = Rig::new("stubborn-stop");
        rig.load("modem", &STUBBORN_PLUGIN.replace("TIMEOUT", "nil"));

        rig.test(&["modem"]);
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
        rig.wait_for_log("passed,");

        assert!(
            rig.seen
                .iter()
                .any(|line| line == "[modem:test] 0 passed, 0 failed, 2 skipped"),
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn a_test_that_catches_its_timeout_is_interrupted_until_it_ends() {
        let mut rig = Rig::new("stubborn-timeout");
        rig.load("modem", &STUBBORN_PLUGIN.replace("TIMEOUT", "200"));

        rig.test(&["modem"]);
        rig.wait_for_log("passed,");

        assert_eq!(
            rig.report("[modem:test] [")
                .into_iter()
                .chain(rig.report("[modem:test] 1 passed"))
                .collect::<Vec<_>>(),
            [
                "[modem:test] [1/2] stubborn: fail",
                "[modem:test] [2/2] next: pass",
                "[modem:test] 1 passed, 1 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    const CAUGHT_STOP_PLUGIN: &str = r#"
local scope = require("scope")

local M = { config = { send_prefix = "modem at" } }

function M.setup_suite()
    if SETUP_WAITS then
        local ok = pcall(scope.serial.send_and_wait, "AT+SILENT", "OK", 60000)
        scope.test.assert(ok, "no reply")
    end
end

function M.test_waits()
    local ok = pcall(scope.serial.send_and_wait, "AT+SILENT", "OK", 60000)
    scope.test.assert(ok, "no reply")
end

function M.test_retries()
    while true do
        pcall(scope.serial.send_and_wait, "AT+SILENT", "OK", 3000)
    end
end

function M.test_next() end

return M
"#;

    fn stop_once_silent_is_sent(rig: &mut Rig) {
        let silent = b"modem at AT+SILENT\r\n".to_vec();
        rig.wait_until("AT+SILENT on the wire", |rig| rig.sent.contains(&silent));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
    }

    fn outcomes(rig: &Rig) -> Vec<TestOutcome> {
        rig.suite_events()
            .into_iter()
            .filter_map(|event| match event {
                TestEvent::Result { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_test_that_fails_after_catching_the_stop_is_skipped() {
        let mut rig = Rig::new("caught-stop");
        rig.load("modem", CAUGHT_STOP_PLUGIN);

        let (report, outcome) = mpsc::channel();
        rig.send(PluginEngineCommand::RunTests {
            args: vec!["modem".to_string(), "waits".to_string(), "next".to_string()],
            report: Some(report),
        });
        stop_once_silent_is_sent(&mut rig);

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 2,
                stopped: true,
            })
        );
        assert_eq!(outcomes(&rig), [TestOutcome::Skip, TestOutcome::Skip]);
    }

    #[test]
    fn a_stop_during_setup_suite_skips_the_suite() {
        let mut rig = Rig::new("setup-stop");
        rig.load(
            "modem",
            &CAUGHT_STOP_PLUGIN.replace("local M =", "SETUP_WAITS = true\nlocal M ="),
        );

        let (report, outcome) = mpsc::channel();
        rig.send(PluginEngineCommand::RunTests {
            args: vec!["modem".to_string(), "waits".to_string(), "next".to_string()],
            report: Some(report),
        });
        stop_once_silent_is_sent(&mut rig);

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 2,
                stopped: true,
            })
        );
        rig.wait_for_log("passed,");
        assert!(
            !rig.seen
                .iter()
                .any(|line| line.contains("setup_suite failed")),
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn a_test_that_retries_after_the_stop_sends_nothing_more() {
        let mut rig = Rig::new("retry-stop");
        rig.load("modem", CAUGHT_STOP_PLUGIN);

        let (report, outcome) = mpsc::channel();
        rig.send(PluginEngineCommand::RunTests {
            args: vec!["modem".to_string(), "retries".to_string()],
            report: Some(report),
        });
        stop_once_silent_is_sent(&mut rig);
        let stopped_at = Instant::now();

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 1,
                stopped: true,
            })
        );
        assert!(stopped_at.elapsed() < Duration::from_secs(2));
        while let Ok(sent) = rig.wire.try_recv() {
            rig.sent.push(sent.message.clone());
        }
        assert_eq!(
            rig.sent
                .iter()
                .filter(|sent| sent.ends_with(b"AT+SILENT\r\n"))
                .count(),
            1,
            "{:?}",
            rig.sent
        );
    }

    const TEARDOWN_PLUGIN: &str = r#"
local scope = require("scope")

local M = { config = { send_prefix = "modem at" } }

function M.test_first()
    if SLEEPS then
        scope.sys.sleep_ms(60000)
    end
end

function M.test_second() end

function M.TEARDOWN()
    local restored = scope.serial.send_and_wait("AT+RESTORE", "OK", 5000) ~= nil
    local attached = scope.serial.send_and_wait("AT+CGATT?", "OK", 5000) ~= nil
    scope.log.info("restored: " .. tostring(restored) .. ", attached: " .. tostring(attached))
end

return M
"#;

    fn teardown_plugin(teardown: &str, first_sleeps: bool) -> String {
        let plugin = TEARDOWN_PLUGIN.replace("TEARDOWN", teardown);
        if first_sleeps {
            plugin.replace("local M =", "SLEEPS = true\nlocal M =")
        } else {
            plugin
        }
    }

    fn wait_for_restore(rig: &mut Rig) {
        let restore = b"modem at AT+RESTORE\r\n".to_vec();
        rig.wait_until("AT+RESTORE on the wire", |rig| rig.sent.contains(&restore));
    }

    fn answer_restore(rig: &Rig) {
        rig.device.produce(Arc::new(TimedBytes {
            timestamp: Local::now(),
            message: b"uart:~$ modem at AT+RESTORE\r\nOK\r\n".to_vec(),
        }));
    }

    #[test]
    fn a_stop_command_handled_after_the_stop_took_effect_leaves_the_teardown_its_calls() {
        let mut rig = Rig::new("late-stop");
        rig.load("modem", &teardown_plugin("teardown_suite", true));

        let outcome = run_with_report(&rig, "modem");
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        wait_for_restore(&mut rig);
        rig.test(&["stop"]);
        rig.wait_for_log("is already stopping");
        answer_restore(&rig);
        rig.wait_for_log("restored: true, attached: true");

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 2,
                stopped: true,
            })
        );
    }

    #[test]
    fn a_second_stop_leaves_the_teardown_its_calls() {
        let mut rig = Rig::new("second-stop");
        rig.load("modem", &teardown_plugin("teardown_suite", true));

        let outcome = run_with_report(&rig, "modem");
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
        wait_for_restore(&mut rig);
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
        rig.wait_for_log("is already stopping");
        answer_restore(&rig);
        rig.wait_for_log("restored: true, attached: true");

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 2,
                stopped: true,
            })
        );
    }

    #[test]
    fn a_stop_during_a_teardown_lets_it_finish_and_runs_no_more_tests() {
        let mut rig = Rig::new("teardown-stop");
        rig.load("modem", &teardown_plugin("teardown_test", false));

        let outcome = run_with_report(&rig, "modem");
        wait_for_restore(&mut rig);
        rig.interrupt.stop_suite.store(true, Ordering::Relaxed);
        rig.test(&["stop"]);
        rig.wait_for_log("Stopping the test suite");
        answer_restore(&rig);
        rig.wait_for_log("restored: true, attached: true");

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 1,
                failed: 0,
                skipped: 1,
                stopped: true,
            })
        );
        assert_eq!(outcomes(&rig), [TestOutcome::Pass, TestOutcome::Skip]);
        while let Ok(sent) = rig.wire.try_recv() {
            rig.sent.push(sent.message.clone());
        }
        assert_eq!(
            rig.sent
                .iter()
                .filter(|sent| sent.ends_with(b"AT+RESTORE\r\n"))
                .count(),
            1,
            "{:?}",
            rig.sent
        );
    }

    #[test]
    fn a_helper_module_named_scope_is_still_interrupted() {
        let mut rig = Rig::new("helper-scope");
        let lib = rig.tmp.path().join("plugins").join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            lib.join("scope.lua"),
            "local H = {}\nfunction H.spin() while true do end end\nreturn H\n",
        )
        .unwrap();
        rig.load(
            "spinner",
            r#"
local helper = require("lib.scope")
local M = { config = { test_timeout = 200 } }
function M.test_spin() helper.spin() end
function M.test_next() end
return M
"#,
        );

        rig.test(&["spinner"]);
        rig.wait_for_log("passed,");

        assert_eq!(
            rig.report("[spinner:test] [")
                .into_iter()
                .collect::<Vec<_>>(),
            [
                "[spinner:test] [1/2] spin: fail",
                "[spinner:test] [2/2] next: pass"
            ],
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn a_suite_that_ends_before_its_last_test_is_reported_as_stopped() {
        let mut rig = Rig::new("cut-short");
        rig.load("modem", &loop_plugin(None));

        let outcome = run_with_report(&rig, "modem");
        std::thread::sleep(Duration::from_millis(100));
        rig.interrupt.exiting.store(true, Ordering::Relaxed);

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 0,
                skipped: 0,
                stopped: true,
            })
        );
    }

    #[test]
    fn a_test_timeout_that_is_not_whole_fails_every_test() {
        let mut rig = Rig::new("bad-timeout");
        rig.load("modem", &SLEEP_PLUGIN.replace("TIMEOUT", "1.5"));

        let outcome = run_with_report(&rig, "modem");

        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(10)),
            Ok(super::SuiteReport::Finished {
                passed: 0,
                failed: 2,
                skipped: 0,
                stopped: false,
            })
        );
    }

    #[test]
    fn exiting_ends_a_suite_stuck_in_an_endless_loop() {
        let mut rig = Rig::new("exit-loop");
        rig.load("modem", &loop_plugin(None));
        rig.test(&["modem"]);
        std::thread::sleep(Duration::from_millis(100));

        rig.interrupt.exiting.store(true, Ordering::Relaxed);
        let (done, exited) = mpsc::channel();
        std::thread::spawn(move || {
            drop(rig);
            let _ = done.send(());
        });

        assert!(
            exited.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the plugin engine did not exit"
        );
    }

    const ONE_TEST: &str = "local M = {}\nfunction M.test_one() end\nreturn M\n";
    const TWO_TESTS: &str =
        "local M = {}\nfunction M.test_one() end\nfunction M.test_two() end\nreturn M\n";

    #[test]
    fn a_reload_that_fails_keeps_the_loaded_version() {
        let mut rig = Rig::new("reload-fails");
        rig.load("modem", ONE_TEST);
        let source = rig.tmp.path().join("modem.lua");
        fs::write(&source, "local M = {\nfunction M.test_one() end\n").unwrap();

        rig.send(PluginEngineCommand::LoadPlugin {
            filepath: source.to_str().unwrap().to_string(),
        });
        rig.wait_for_log("was not reloaded");
        rig.test(&["modem"]);
        rig.wait_for_log("passed");

        assert!(
            rig.seen.iter().any(|line| line.starts_with(
                "[test] Plugin \"modem\" was not reloaded, the loaded version keeps running: syntax error: modem.lua:"
            )),
            "{:#?}",
            rig.seen
        );
        assert_eq!(
            rig.report("[modem:test]"),
            [
                "[modem:test] [1/1] one: pass",
                "[modem:test] 1 passed, 0 failed, 0 skipped"
            ],
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn loading_a_loaded_plugin_from_another_file_reloads_that_file() {
        let mut rig = Rig::new("reload-path");
        rig.load("modem", ONE_TEST);
        let other = rig.tmp.path().join("suites");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("modem.lua"), TWO_TESTS).unwrap();

        rig.send(PluginEngineCommand::LoadPlugin {
            filepath: other.join("modem.lua").to_str().unwrap().to_string(),
        });
        rig.wait_for_log("Plugin \"modem\" reloaded");
        rig.test(&[]);
        rig.wait_for_log("Test suites:");

        assert!(
            rig.seen
                .iter()
                .any(|line| line
                    == "[test] Test suites: modem (2 tests). Run one with !test <plugin>"),
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn a_plugin_that_returns_no_table_is_explained() {
        let mut rig = Rig::new("no-return");
        let source = rig.tmp.path().join("noreturn.lua");
        fs::write(&source, "local M = {}\nfunction M.test_one() end\n").unwrap();

        rig.send(PluginEngineCommand::LoadPlugin {
            filepath: source.to_str().unwrap().to_string(),
        });
        rig.wait_for_log("must return its table");

        assert!(
            rig.seen.iter().any(|line| line
                == "[test] noreturn.lua: the plugin must return its table (is \"return M\" missing at the end?)"),
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn a_missing_plugin_file_names_the_directory_it_was_looked_for_in() {
        let mut rig = Rig::new("missing-file");

        rig.send(PluginEngineCommand::LoadPlugin {
            filepath: "missing_plugin_251.lua".to_string(),
        });
        rig.wait_for_log("not found");

        assert!(
            rig.seen.iter().any(|line| line
                .starts_with("[test] File \"missing_plugin_251.lua\" not found (relative to ")),
            "{:#?}",
            rig.seen
        );
    }

    const SLOW_SUITE: &str = r#"
local scope = require("scope")
local M = {}
function M.test_slow() scope.sys.sleep_ms(200) end
function M.test_quick() end
return M
"#;

    #[test]
    fn suites_of_two_plugins_run_one_after_the_other() {
        let mut rig = Rig::new("suite-queue");
        rig.load("first", SLOW_SUITE);
        rig.load("second", SLOW_SUITE);

        rig.test(&["first"]);
        rig.test(&["second"]);
        rig.wait_until("both summaries", |rig| {
            rig.seen
                .iter()
                .filter(|line| line.contains(" passed, "))
                .count()
                == 2
        });

        let reports = rig
            .seen
            .iter()
            .filter(|line| line.contains(":test]") || line.contains("queued"))
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            reports,
            [
                "[test] Test suite of \"second\" queued: it runs after the one of \"first\"",
                "[first:test] [1/2] slow: pass",
                "[first:test] [2/2] quick: pass",
                "[first:test] 2 passed, 0 failed, 0 skipped",
                "[second:test] [1/2] slow: pass",
                "[second:test] [2/2] quick: pass",
                "[second:test] 2 passed, 0 failed, 0 skipped",
            ],
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn plugin_list_names_the_loaded_plugins_too() {
        let mut rig = Rig::new("plugin-list");
        rig.load("modem", ONE_TEST);

        rig.send(PluginEngineCommand::ListInstalledPlugins);
        rig.wait_for_log("No plugins installed");

        assert!(
            rig.seen
                .iter()
                .any(|line| line == "[test] Loaded plugins: modem"),
            "{:#?}",
            rig.seen
        );
    }

    const WITH_COMMANDS: &str = "local M = {}\n\
        function M.on_load() end\n\
        function M.status() end\n\
        function M.test_one() end\n\
        function M.reboot() end\n\
        M.help = { reboot = 'Reboot it' }\n\
        return M\n";

    #[test]
    fn help_lists_the_commands_of_a_plugin_but_not_hooks_or_tests() {
        let mut rig = Rig::new("help-plugin");
        rig.load("modem", WITH_COMMANDS);

        rig.send(PluginEngineCommand::PluginHelp {
            plugin_name: "modem".to_string(),
        });
        rig.wait_for_log("Tests of plugin");

        let lines = rig.report("[test] ");
        let lines = lines
            .iter()
            .filter(|line| line.contains("modem") && !line.contains("loaded"))
            .map(|line| line.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                "[test] Commands of plugin \"modem\":",
                "[test]   !modem status",
                "[test]   !modem reboot: Reboot it",
                "[test] Tests of plugin \"modem\": one (run with !test modem [<test> ...])",
            ],
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn help_of_a_plugin_without_commands_says_so() {
        let mut rig = Rig::new("help-bare");
        rig.load("modem", "return {}\n");

        rig.send(PluginEngineCommand::PluginHelp {
            plugin_name: "modem".to_string(),
        });

        rig.wait_for_log("Plugin \"modem\" has no commands");
    }

    #[test]
    fn help_of_an_unknown_name_points_at_the_ways_to_find_one() {
        let mut rig = Rig::new("help-unknown");

        rig.send(PluginEngineCommand::PluginHelp {
            plugin_name: "nope".to_string(),
        });

        rig.wait_for_log("Unknown command or plugin \"nope\"");
    }

    #[test]
    fn a_plugin_help_command_is_explained_when_the_plugin_has_none() {
        let mut rig = Rig::new("help-fallback");
        rig.load("modem", WITH_COMMANDS);

        rig.send(PluginEngineCommand::UserCommand {
            plugin_name: "modem".to_string(),
            command: "help".to_string(),
            options: vec![],
        });

        rig.wait_for_log("!modem status");
    }

    #[test]
    fn a_plugin_that_defines_help_keeps_its_own() {
        let mut rig = Rig::new("help-own");
        rig.load(
            "modem",
            "local scope = require('scope')\nlocal M = {}\nfunction M.help() scope.log.info('mine') end\nreturn M\n",
        );

        rig.send(PluginEngineCommand::UserCommand {
            plugin_name: "modem".to_string(),
            command: "help".to_string(),
            options: vec![],
        });

        rig.wait_for_log("mine");
        assert!(
            !rig.seen
                .iter()
                .any(|line| line.contains("Commands of plugin")),
            "{:#?}",
            rig.seen
        );
    }

    #[test]
    fn a_missing_plugin_command_points_at_the_help_of_the_plugin() {
        let mut rig = Rig::new("no-such-command");
        rig.load("modem", WITH_COMMANDS);

        rig.send(PluginEngineCommand::UserCommand {
            plugin_name: "modem".to_string(),
            command: "xyz".to_string(),
            options: vec![],
        });

        rig.wait_for_log("Plugin \"modem\" has no command \"xyz\" (see !help modem)");
    }

    #[test]
    fn a_typo_of_a_built_in_command_is_corrected() {
        let mut rig = Rig::new("typo");

        rig.send(PluginEngineCommand::UserCommand {
            plugin_name: "fliter".to_string(),
            command: "text".to_string(),
            options: vec![],
        });

        rig.wait_for_log("Unknown command or plugin \"fliter\", did you mean !filter? (see !help)");
    }

    #[test]
    fn a_plugin_that_is_not_loaded_points_at_the_plugin_list() {
        let mut rig = Rig::new("not-loaded");

        rig.send(PluginEngineCommand::UnloadPlugin {
            plugin_name: "modem".to_string(),
        });

        rig.wait_for_log("Plugin \"modem\" is not loaded (see !plugin list)");
    }
}
