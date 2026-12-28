use crate::{
    error,
    infra::{
        logger::{LogLevel, Logger},
        messages::TimedBytes,
        mpmc::{Consumer, Producer},
    },
    interfaces::{
        InterfaceCommand, InterfaceShared,
        file_transfer::{CHUNK_SIZE, FileTransfer},
        sim_port::{SIM_PORT, SimPort},
    },
    plugin::engine::PluginEngineCommand,
    success, warning,
};
use chrono::Local;
use serialport::{
    DataBits, FlowControl, Parity, SerialPortBuilder, SerialPortInfo, SerialPortType, StopBits,
    UsbPortInfo,
};
use std::{
    io::{self, Read, Write},
    ops::{Deref, DerefMut},
    sync::{
        Arc, RwLock,
        mpsc::{Receiver, Sender},
    },
    thread::{sleep, yield_now},
    time::{Duration, Instant},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
type SerialPort = serialport::TTYPort;
#[cfg(target_os = "windows")]
type SerialPort = serialport::COMPort;

/// Which group, if any, a user can join to get access to a port.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum PortGroup {
    /// The group with read/write access to the port.
    Join(String),
    /// Joining the port's group is no remedy: it has no read/write access, or
    /// it is `root`.
    NoneSuitable,
    /// The port or the name of its group could not be read.
    Unknown,
}

enum Port {
    Device(SerialPort),
    Sim(SimPort),
}

impl Read for Port {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Port::Device(port) => port.read(buf),
            Port::Sim(port) => port.read(buf),
        }
    }
}

impl Write for Port {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Port::Device(port) => port.write(buf),
            Port::Sim(port) => port.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Port::Device(port) => port.flush(),
            Port::Sim(port) => port.flush(),
        }
    }
}

pub struct SerialShared {
    pub port: String,
    pub baudrate: u32,
    pub mode: SerialMode,
    pub data_bits: DataBits,
    pub flow_control: FlowControl,
    pub parity: Parity,
    pub stop_bits: StopBits,
    /// USB identity of the connected device, learned on the first successful
    /// connection. Used to track the device across kernel renames on re-plug
    /// (e.g. /dev/ttyUSB0 -> /dev/ttyUSB1 on Linux). `None` for non-USB ports.
    pub usb_id: Option<UsbPortInfo>,
}

#[derive(Default)]
pub struct SerialSetup {
    pub port: Option<String>,
    pub baudrate: Option<u32>,
    pub data_bits: Option<DataBits>,
    pub flow_control: Option<FlowControl>,
    pub parity: Option<Parity>,
    pub stop_bits: Option<StopBits>,
}

pub struct SerialConnections {
    logger: Logger,
    tx: Consumer<Arc<TimedBytes>>,
    rx: Producer<Arc<TimedBytes>>,
    plugin_engine_cmd_sender: Sender<PluginEngineCommand>,
    latency: u64,
    headless: bool,
}

pub enum SerialCommand {
    Connect,
    Disconnect,
    Exit,
    Setup(SerialSetup),
    SendFile {
        path: String,
    },
    /// Bytes the simulated device sends, read from the `sim` port.
    SimSend(Vec<u8>),
}

#[derive(Copy, Clone)]
pub enum SerialMode {
    DoNotConnect,
    Reconnecting,
    Connected,
}

/// What enumerating the connected port revealed about its USB identity.
enum PortIdentity {
    /// Enumeration failed; nothing was learned, so leave any stored identity be.
    Unknown,
    /// The port enumerated but isn't a USB device (or is no longer listed).
    NonUsb,
    /// The port is a USB device with this identity.
    Usb(UsbPortInfo),
}

pub struct SerialInterface;

impl SerialShared {
    pub fn new(setup: SerialSetup) -> Self {
        Self {
            port: setup.port.clone().unwrap_or("".to_string()),
            baudrate: setup.baudrate.unwrap_or(0),
            data_bits: setup.data_bits.unwrap_or(DataBits::Eight),
            flow_control: setup.flow_control.unwrap_or(FlowControl::None),
            parity: setup.parity.unwrap_or(Parity::None),
            stop_bits: setup.stop_bits.unwrap_or(StopBits::One),
            usb_id: None,
            mode: if !setup.port.unwrap_or("".to_string()).is_empty()
                && setup.baudrate.unwrap_or(0) != 0
            {
                SerialMode::Reconnecting
            } else {
                SerialMode::DoNotConnect
            },
        }
    }
}

impl SerialInterface {
    const NEW_LINE_TIMEOUT_MS: u128 = 1_000;
    const SERIAL_TIMEOUT_MS: u64 = 100;
    /// Minimum gap between reconnect attempts. Each attempt may enumerate every
    /// serial port (to follow a renamed device), so retrying in a tight loop
    /// while a device is unplugged would waste CPU and churn sysfs on Linux.
    const RECONNECT_INTERVAL_MS: u64 = 500;

    /// Drops what was sent while the port is not connected: queued, it would
    /// go out on the next connection, long after it was meant to.
    fn discard_unsent(tx: &Consumer<Arc<TimedBytes>>, logger: &Logger, warned: &mut bool) {
        // Once per disconnection: a plugin polling an unplugged device would
        // otherwise add a warning to the history on every poll.
        if tx.discard() > 0 && !*warned {
            *warned = true;
            warning!(
                logger,
                "Not connected: messages are dropped, not sent, until the port connects"
            );
        }
    }

    fn set_mode(shared: Arc<RwLock<InterfaceShared>>, mode: Option<SerialMode>) {
        let Some(mode) = mode else {
            return;
        };

        let mut sw = shared.write().expect("Cannot get serial lock for write");
        let sw = match sw.deref_mut() {
            InterfaceShared::Serial(sw) => sw,
            _ => unreachable!(
                "SerialInterface should only be used with Serial shared. This is a bug. Please, report it."
            ),
        };

        sw.mode = mode;
    }

    fn wait(latency: u64) {
        if latency > 0 {
            sleep(Duration::from_micros(latency));
        } else {
            yield_now();
        }
    }

    pub fn task(
        shared: Arc<RwLock<InterfaceShared>>,
        connections: SerialConnections,
        cmd_receiver: Receiver<InterfaceCommand>,
    ) {
        let SerialConnections {
            logger,
            tx,
            rx,
            plugin_engine_cmd_sender,
            latency,
            headless,
        } = connections;
        let mut line = vec![];
        let mut buffer = [0u8];
        let mut serial = None;
        let mut now = Instant::now();
        let mut last_reconnect: Option<Instant> = None;
        let mut transfer: Option<FileTransfer> = None;
        // Last open failure reported, so the 500ms reconnect loop logs each
        // distinct error once instead of every attempt (issue #243).
        let mut last_open_error: Option<String> = None;
        let mut unsent_warned = false;

        'task_loop: loop {
            if let Ok(InterfaceCommand::Serial(cmd)) = cmd_receiver.try_recv() {
                let new_mode = match cmd {
                    SerialCommand::Connect => Self::connect(
                        shared.clone(),
                        &mut serial,
                        &logger,
                        &plugin_engine_cmd_sender,
                        &mut last_open_error,
                    ),
                    SerialCommand::Disconnect => {
                        last_open_error = None;
                        Self::disconnect(
                            shared.clone(),
                            &mut serial,
                            &logger,
                            &plugin_engine_cmd_sender,
                        )
                    }
                    SerialCommand::Exit => break 'task_loop,
                    SerialCommand::Setup(setup) => {
                        // New settings may fail differently (or the same way,
                        // which the user should hear about again).
                        last_open_error = None;
                        Self::setup(
                            shared.clone(),
                            setup,
                            &mut serial,
                            &logger,
                            &plugin_engine_cmd_sender,
                        )
                    }
                    SerialCommand::SendFile { path } => {
                        Self::start_file_transfer(&shared, &mut transfer, &path, &logger);
                        None
                    }
                    SerialCommand::SimSend(bytes) => {
                        if let Some(Port::Sim(sim)) = serial.as_mut() {
                            sim.send_from_device(&bytes);
                        }
                        None
                    }
                };
                Self::set_mode(shared.clone(), new_mode);
            }

            let mode = {
                let sr = shared.read().expect("Cannot get serial shared for read");
                match sr.deref() {
                    InterfaceShared::Serial(sr_ref) => sr_ref.mode,
                    _ => unreachable!(
                        "SerialInterface should only be used with Serial shared. This is a bug. Please, report it."
                    ),
                }
            };

            // A transfer only makes progress while connected; if the link
            // dropped (unplug, reconnect, manual disconnect), abort it rather
            // than later resuming mid-stream into a device that may have reset.
            if !matches!(mode, SerialMode::Connected)
                && let Some(t) = transfer.take()
            {
                warning!(
                    logger,
                    "File transfer of \"{}\" aborted: serial disconnected",
                    t.name()
                );
            }

            match mode {
                SerialMode::DoNotConnect => {
                    Self::discard_unsent(&tx, &logger, &mut unsent_warned);
                    Self::wait(latency);
                    continue 'task_loop;
                }
                SerialMode::Reconnecting => {
                    // Throttle attempts (see RECONNECT_INTERVAL_MS); the first
                    // one after a disconnect still fires immediately for quick
                    // recovery, since the previous attempt is far in the past.
                    let due = last_reconnect.is_none_or(|t| {
                        t.elapsed() >= Duration::from_millis(Self::RECONNECT_INTERVAL_MS)
                    });
                    if due {
                        last_reconnect = Some(Instant::now());
                        // The read lock is released above before connecting:
                        // `connect` may take a write lock to record a renamed path.
                        let new_mode = Self::connect(
                            shared.clone(),
                            &mut serial,
                            &logger,
                            &plugin_engine_cmd_sender,
                            &mut last_open_error,
                        );
                        Self::set_mode(shared.clone(), new_mode);
                    } else {
                        Self::discard_unsent(&tx, &logger, &mut unsent_warned);
                        Self::wait(latency);
                        continue 'task_loop;
                    }
                }
                SerialMode::Connected => {
                    // Clear the throttle so a fresh disconnect reconnects
                    // immediately, even if it happens soon after the last attempt.
                    last_reconnect = None;
                }
            }

            let Some(mut ser) = serial.take() else {
                Self::discard_unsent(&tx, &logger, &mut unsent_warned);
                Self::wait(latency);
                continue 'task_loop;
            };
            unsent_warned = false;

            if let Ok(data_to_send) = tx.try_recv()
                && ser.write_all(data_to_send.message.as_slice()).is_err()
            {
                error!(logger, "Cannot send: {:?}", data_to_send.message);
            }

            // Stream the next chunk of an in-progress file transfer straight to
            // the wire (never through the `tx` display bus).
            Self::pump_file_transfer(&mut transfer, &mut ser, &logger);

            match ser.read(&mut buffer) {
                Ok(_) => {
                    now = Instant::now();
                    if headless {
                        // Headless forwards each byte the moment it arrives, so
                        // shell prompts and ANSI sequences (which carry no
                        // newline) appear live instead of waiting for `\n` or
                        // the idle-flush below.
                        rx.produce(Arc::new(TimedBytes {
                            timestamp: Local::now(),
                            message: vec![buffer[0]],
                        }));
                    } else {
                        line.push(buffer[0]);
                        if buffer[0] == b'\n' {
                            rx.produce(Arc::new(TimedBytes {
                                timestamp: Local::now(),
                                message: std::mem::take(&mut line),
                            }));
                            now = Instant::now();
                        }
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::TimedOut => {}
                Err(ref e)
                    if e.kind() == io::ErrorKind::PermissionDenied
                        || e.kind() == io::ErrorKind::BrokenPipe =>
                {
                    let _ = Self::disconnect(
                        shared.clone(),
                        &mut Some(ser),
                        &logger,
                        &plugin_engine_cmd_sender,
                    );
                    Self::set_mode(shared.clone(), Some(SerialMode::Reconnecting));
                    Self::wait(latency);
                    continue 'task_loop;
                }
                Err(_) => {}
            }

            if now.elapsed().as_millis() > Self::NEW_LINE_TIMEOUT_MS {
                now = Instant::now();

                if !line.is_empty() {
                    rx.produce(Arc::new(TimedBytes {
                        timestamp: Local::now(),
                        message: std::mem::take(&mut line),
                    }));
                }
            }

            serial = Some(ser);

            Self::wait(latency);
        }
    }

    fn connect(
        shared: Arc<RwLock<InterfaceShared>>,
        serial: &mut Option<Port>,
        logger: &Logger,
        plugin_engine_cmd_sender: &Sender<PluginEngineCommand>,
        last_open_error: &mut Option<String>,
    ) -> Option<SerialMode> {
        // Snapshot the connection settings and release the lock: opening a port
        // and enumerating devices can block, and on success `connect` takes a
        // write lock to persist a learned USB identity or a renamed path.
        let (mode, port, baudrate, data_bits, flow_control, parity, stop_bits, usb_id) = {
            let sr = shared
                .read()
                .expect("Cannot get serial share lock for read");
            let sr = match sr.deref() {
                InterfaceShared::Serial(sr) => sr,
                _ => unreachable!(
                    "SerialInterface::connect should only be called with Serial shared. This is a bug. Please, report it."
                ),
            };
            (
                sr.mode,
                sr.port.clone(),
                sr.baudrate,
                sr.data_bits,
                sr.flow_control,
                sr.parity,
                sr.stop_bits,
                sr.usb_id.clone(),
            )
        };

        if let SerialMode::Connected = mode {
            return None;
        }

        let open = |port: &str| {
            if port == SIM_PORT {
                let sim = SimPort::new(plugin_engine_cmd_sender.clone());
                return Ok((Port::Sim(sim), true));
            }
            Self::open_device(
                serialport::new(port, baudrate)
                    .data_bits(data_bits)
                    .flow_control(flow_control)
                    .parity(parity)
                    .stop_bits(stop_bits)
                    .timeout(Duration::from_millis(Self::SERIAL_TIMEOUT_MS)),
            )
            .map(|(port, baud_applied)| (Port::Device(port), baud_applied))
        };

        // Try the known path first. If it's gone but we know the device's USB
        // identity, look for the same device under a new name — the Linux
        // re-plug rename from issue #53 (e.g. ttyUSB0 -> ttyUSB1).
        let mut connected_port = port.clone();
        let mut connect_res = open(&connected_port);
        if connect_res.is_err()
            && let Some(usb_id) = &usb_id
            && let Some(new_port) = Self::find_renamed_port(&connected_port, usb_id)
            && new_port != connected_port
            && let Ok(ser) = open(&new_port)
        {
            connected_port = new_port;
            connect_res = Ok(ser);
        }

        match connect_res {
            Ok((ser, baud_applied)) => {
                let is_sim = matches!(ser, Port::Sim(_));
                *serial = Some(ser);
                *last_open_error = None;

                // Reconcile the stored USB identity with the device we actually
                // opened: learn it on the first connection, refresh it if a
                // different device now sits on this path, and clear it for a
                // non-USB port. This keeps later rename scans pointed at the
                // current device instead of a previously connected one. A failed
                // enumeration (`Unknown`) keeps the current value, so a transient
                // lookup error never wipes a learned identity.
                let identity = if is_sim {
                    PortIdentity::NonUsb
                } else {
                    Self::connected_identity(&connected_port)
                };
                let desired_usb_id = match identity {
                    PortIdentity::Unknown => usb_id.clone(),
                    PortIdentity::NonUsb => None,
                    PortIdentity::Usb(info) => Some(info),
                };
                let usb_id_changed = desired_usb_id != usb_id;
                // Record any path change too, so the status bar reflects where
                // we actually reconnected.
                let renamed = connected_port != port;
                if renamed || usb_id_changed {
                    let mut sw = shared.write().expect("Cannot get serial lock for write");
                    if let InterfaceShared::Serial(sw) = sw.deref_mut() {
                        if renamed {
                            sw.port = connected_port.clone();
                        }
                        if usb_id_changed {
                            sw.usb_id = desired_usb_id;
                        }
                    }
                }

                if renamed {
                    warning!(
                        logger,
                        "Serial device moved from \"{}\" to \"{}\"",
                        port,
                        connected_port
                    );
                }
                if !baud_applied {
                    warning!(
                        logger,
                        "\"{}\" refused the baud rate, as a pseudo-terminal does on macOS: {}bps is not applied",
                        connected_port,
                        baudrate
                    );
                }
                success!(
                    logger,
                    "Connected at \"{}\" with {}bps",
                    connected_port,
                    baudrate
                );
                let _ = plugin_engine_cmd_sender.send(PluginEngineCommand::SerialConnected {
                    port: connected_port,
                    baudrate,
                });
                Some(SerialMode::Connected)
            }
            Err(err) => {
                let _ = serial.take();
                // Never swallow the reason: a port that lists fine but won't
                // open (permissions, held by another program, a driver that
                // rejects the termios settings) used to leave the status bar
                // red with no explanation at all (issue #243).
                let message = Self::open_error_message(&port, &err);
                if last_open_error.as_ref() != Some(&message) {
                    error!(logger, "{}", message);
                    *last_open_error = Some(message);
                }
                match mode {
                    SerialMode::Reconnecting => None,
                    _ => Some(SerialMode::Reconnecting),
                }
            }
        }
    }

    /// Opens the device `builder` describes and returns whether its baud rate
    /// was applied: a macOS pseudo-terminal refuses one, so it opens without.
    fn open_device(builder: SerialPortBuilder) -> serialport::Result<(SerialPort, bool)> {
        let opened = builder.clone().open_native();
        #[cfg(target_os = "macos")]
        if let Err(err) = &opened
            && Self::refuses_baud_rate(err)
        {
            return builder.baud_rate(0).open_native().map(|port| (port, false));
        }
        opened.map(|port| (port, true))
    }

    /// Whether `err` is the `ENOTTY` macOS returns for the baud rate ioctl
    /// (`IOSSIOSPEED`) of a device that has none, such as a pseudo-terminal.
    #[cfg(target_os = "macos")]
    fn refuses_baud_rate(err: &serialport::Error) -> bool {
        err.kind == serialport::ErrorKind::Unknown && err.description == "Not a typewriter"
    }

    /// The log line for a failed open of `port`: the OS error plus, for the
    /// failures with a well-known fix, a hint on what to do about it.
    fn open_error_message(port: &str, err: &serialport::Error) -> String {
        let mut message = format!("Cannot open \"{}\": {}", port, err.description);
        if let Some(hint) = Self::open_error_hint(port, err) {
            message.push_str(". ");
            message.push_str(&hint);
        }
        message.push_str(". Retrying...");
        message
    }

    /// A remedy for open failures whose cause is common and fixable outside
    /// scope. `serialport` maps EACCES to `PermissionDenied`, but EBUSY only
    /// survives as its `strerror` text ("Device or resource busy").
    fn open_error_hint(port: &str, err: &serialport::Error) -> Option<String> {
        match err.kind {
            serialport::ErrorKind::Io(io::ErrorKind::PermissionDenied) => {
                Some(Self::permission_hint(port))
            }
            _ if err.description.to_lowercase().contains("busy") => Some(
                "Another program is using the port (on Linux, ModemManager often grabs /dev/ttyACM*)"
                    .to_string(),
            ),
            _ => None,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn permission_hint(_port: &str) -> String {
        "Check that your user has read/write access to the port".to_string()
    }

    #[cfg(target_os = "linux")]
    fn permission_hint(port: &str) -> String {
        Self::group_hint(&Self::port_group(port))
    }

    #[cfg(target_os = "linux")]
    fn group_hint(group: &PortGroup) -> String {
        match group {
            PortGroup::Join(name) => format!(
                "Add your user to the port's group, `{name}` (`sudo usermod -aG {name} $USER`), and log in again"
            ),
            PortGroup::NoneSuitable => {
                "No group you should join has access to the port: grant your user read/write access to it, e.g. with a udev rule"
                    .to_string()
            }
            PortGroup::Unknown => {
                "Add your user to the port's group (usually `dialout` or `uucp`) and log in again"
                    .to_string()
            }
        }
    }

    /// The group that owns `port`. It is read from the device because its name
    /// depends on the distribution: `dialout` on Debian and Fedora, `uucp` on
    /// Arch.
    #[cfg(target_os = "linux")]
    fn port_group(port: &str) -> PortGroup {
        use std::os::unix::fs::MetadataExt;

        let Ok(metadata) = std::fs::metadata(port) else {
            return PortGroup::Unknown;
        };
        if metadata.gid() == 0 || metadata.mode() & 0o060 != 0o060 {
            return PortGroup::NoneSuitable;
        }
        match nix::unistd::Group::from_gid(metadata.gid().into()) {
            Ok(Some(group)) => PortGroup::Join(group.name),
            _ => PortGroup::Unknown,
        }
    }

    /// Inspect the currently-available port named `port` to classify its USB
    /// identity. A failed enumeration is reported as `Unknown` (distinct from a
    /// non-USB port) so callers can avoid discarding a learned identity over a
    /// transient lookup error.
    fn connected_identity(port: &str) -> PortIdentity {
        let Ok(ports) = serialport::available_ports() else {
            return PortIdentity::Unknown;
        };
        ports
            .into_iter()
            .find_map(
                |SerialPortInfo {
                     port_name,
                     port_type,
                 }| match port_type {
                    SerialPortType::UsbPort(info) if port_name == port => Some(info),
                    _ => None,
                },
            )
            .map_or(PortIdentity::NonUsb, PortIdentity::Usb)
    }

    /// Find where the device identified by `usb_id` moved to after its original
    /// path `current_port` disappeared. Returns `None` (so we keep retrying the
    /// same path) when `current_port` is still present — then the open failure
    /// was transient (busy/permission), not a rename, and scanning could pick a
    /// different identical adapter. Also `None` when no matching device is found.
    fn find_renamed_port(current_port: &str, usb_id: &UsbPortInfo) -> Option<String> {
        let ports = serialport::available_ports().ok()?;

        // The original path still exists: not a rename, don't go looking.
        if ports.iter().any(|p| p.port_name == current_port) {
            return None;
        }

        ports.into_iter().find_map(
            |SerialPortInfo {
                 port_name,
                 port_type,
             }| match port_type {
                SerialPortType::UsbPort(info) if Self::usb_matches(usb_id, &info) => {
                    Some(port_name)
                }
                _ => None,
            },
        )
    }

    /// Whether `candidate` is the same physical device as the `stored` identity.
    /// Vendor and product ids must always match. If we learned a serial number
    /// for the device, the candidate must report the same one — a serial is
    /// stable across re-plugs, so a candidate lacking it (or reporting another)
    /// is a different unit. Only when the device reports no serial at all (many
    /// cheap adapters don't) do we fall back to vid+pid alone.
    fn usb_matches(stored: &UsbPortInfo, candidate: &UsbPortInfo) -> bool {
        if stored.vid != candidate.vid || stored.pid != candidate.pid {
            return false;
        }

        match &stored.serial_number {
            Some(stored_serial) => candidate.serial_number.as_deref() == Some(stored_serial),
            None => true,
        }
    }

    fn disconnect(
        shared: Arc<RwLock<InterfaceShared>>,
        serial: &mut Option<Port>,
        logger: &Logger,
        plugin_engine_cmd_sender: &Sender<PluginEngineCommand>,
    ) -> Option<SerialMode> {
        let _ = serial.take();
        let sr = shared.read().expect("Cannot get serial lock for read");
        let sr = match sr.deref() {
            InterfaceShared::Serial(sr) => sr,
            _ => unreachable!(
                "SerialInterface::disconnect should only be called with Serial shared. This is a bug. Please, report it."
            ),
        };

        if let SerialMode::Connected = sr.mode {
            warning!(
                logger,
                "Disconnected from \"{}\" with {}bps",
                sr.port,
                sr.baudrate
            );
            let _ = plugin_engine_cmd_sender.send(PluginEngineCommand::SerialDisconnected {
                port: sr.port.clone(),
                baudrate: sr.baudrate,
            });
        }

        match sr.mode {
            SerialMode::DoNotConnect => None,
            _ => Some(SerialMode::DoNotConnect),
        }
    }

    fn setup(
        shared: Arc<RwLock<InterfaceShared>>,
        setup: SerialSetup,
        serial: &mut Option<Port>,
        logger: &Logger,
        plugin_engine_cmd_sender: &Sender<PluginEngineCommand>,
    ) -> Option<SerialMode> {
        let mut has_changes = false;
        let mut sw = shared
            .write()
            .expect("Cannot get serial shared lock for write");
        let sw_ref = match sw.deref_mut() {
            InterfaceShared::Serial(sw) => sw,
            _ => unreachable!(
                "SerialInterface::setup should only be called with Serial shared. This is a bug. Please, report it."
            ),
        };

        if let Some(port) = setup.port {
            // A new port may be a different physical device, so drop the learned
            // USB identity: otherwise a reconnect from the new path could scan
            // and re-attach to the *previous* device. It's re-learned on the
            // next successful connection.
            if sw_ref.port != port {
                sw_ref.usb_id = None;
            }
            sw_ref.port = port;
            has_changes = true;
        }

        if let Some(baudrate) = setup.baudrate {
            sw_ref.baudrate = baudrate;
            has_changes = true;
        }

        if let Some(databits) = setup.data_bits {
            sw_ref.data_bits = databits;
            has_changes = true;
        }

        if let Some(flow_control) = setup.flow_control {
            sw_ref.flow_control = flow_control;
            has_changes = true;
        }

        if let Some(parity) = setup.parity {
            sw_ref.parity = parity;
            has_changes = true;
        }

        if let Some(stop_bits) = setup.stop_bits {
            sw_ref.stop_bits = stop_bits;
            has_changes = true;
        }

        let last_mode = sw_ref.mode;
        if has_changes {
            drop(sw);
            let _ = Self::disconnect(shared.clone(), serial, logger, plugin_engine_cmd_sender);

            match last_mode {
                SerialMode::Reconnecting => None,
                _ => Some(SerialMode::Reconnecting),
            }
        } else {
            None
        }
    }

    /// Arm a file transfer. Requires an active connection (so the user gets
    /// immediate feedback instead of a transfer that silently waits) and refuses
    /// to overlap with one already running; the file read and kickoff log are
    /// handled by [`FileTransfer::load`].
    fn start_file_transfer(
        shared: &Arc<RwLock<InterfaceShared>>,
        transfer: &mut Option<FileTransfer>,
        path: &str,
        logger: &Logger,
    ) {
        let connected = {
            let sr = shared.read().expect("Cannot get serial shared for read");
            matches!(sr.deref(), InterfaceShared::Serial(sr) if matches!(sr.mode, SerialMode::Connected))
        };
        if !connected {
            error!(logger, "Cannot send \"{}\": serial is not connected", path);
            return;
        }

        if let Some(t) = transfer {
            error!(
                logger,
                "Cannot send \"{}\": already sending \"{}\"",
                path,
                t.name()
            );
            return;
        }

        *transfer = FileTransfer::load(path, logger);
    }

    /// Write the next chunk of an active transfer to `ser`, clearing it on
    /// completion or write error. Called every loop iteration; a no-op when
    /// idle.
    fn pump_file_transfer<W: Write>(
        transfer: &mut Option<FileTransfer>,
        ser: &mut W,
        logger: &Logger,
    ) {
        let done = {
            let Some(t) = transfer.as_mut() else {
                return;
            };
            let chunk = t.next_chunk(CHUNK_SIZE);
            // A single non-blocking write (not write_all): on a slow link the OS
            // buffer may take only part of the chunk, so advance by what was
            // accepted and retry the rest next iteration. This keeps the task
            // loop from blocking on the wire and mirrors the RTT path.
            match ser.write(chunk) {
                Ok(written) => t.advance(written, logger),
                Err(ref e)
                    if e.kind() == io::ErrorKind::TimedOut
                        || e.kind() == io::ErrorKind::WouldBlock =>
                {
                    // Buffer full / write timed out: nothing sent, retry later.
                    false
                }
                Err(err) => {
                    error!(logger, "Failed to send \"{}\": {}", t.name(), err);
                    true
                }
            }
        };
        if done {
            *transfer = None;
        }
    }
}

impl SerialConnections {
    pub fn new(
        logger: Logger,
        tx: Consumer<Arc<TimedBytes>>,
        rx: Producer<Arc<TimedBytes>>,
        plugin_engine_cmd_sender: Sender<PluginEngineCommand>,
        latency: u64,
        headless: bool,
    ) -> Self {
        Self {
            logger,
            tx,
            rx,
            plugin_engine_cmd_sender,
            latency,
            headless,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn a_pseudo_terminal_opens_without_its_baud_rate() {
        use serialport::SerialPort as _;

        let (_master, slave) = serialport::TTYPort::pair().expect("create a PTY pair");
        let name = slave.name().expect("the slave has a name");
        drop(slave);

        let (_port, baud_applied) =
            SerialInterface::open_device(serialport::new(name, 115_200)).expect("open the PTY");

        assert!(!baud_applied);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_enotty_counts_as_a_refused_baud_rate() {
        let missing = serialport::Error::new(
            serialport::ErrorKind::Io(io::ErrorKind::NotFound),
            "No such file or directory",
        );

        assert!(!SerialInterface::refuses_baud_rate(&missing));
    }

    /// Drive the generic file-transfer pump against an in-memory writer to
    /// confirm the serial glue streams every byte verbatim and clears the
    /// transfer once done. (The progress/throttle logic itself is covered by
    /// the `file_transfer` module's own tests.)
    #[test]
    fn pump_streams_all_bytes_then_clears() {
        let (logger, _rx) = Logger::new("test".to_string());
        let path = std::env::temp_dir()
            .join(format!("scope_serial_pump_{}.bin", std::process::id()))
            .to_str()
            .unwrap()
            .to_string();
        let data: Vec<u8> = (0..CHUNK_SIZE * 2 + 9).map(|i| i as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let mut transfer = FileTransfer::load(&path, &logger);
        let mut wire = Vec::new();
        let mut iterations = 0;
        while transfer.is_some() {
            SerialInterface::pump_file_transfer(&mut transfer, &mut wire, &logger);
            iterations += 1;
            assert!(iterations <= 8, "must converge");
        }

        assert_eq!(wire, data, "every byte reaches the wire, in order");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn open_error_message_reports_port_and_os_error() {
        let err = serialport::Error::new(
            serialport::ErrorKind::Unknown,
            "Settings did not apply correctly",
        );
        assert_eq!(
            SerialInterface::open_error_message("/dev/ttyACM0", &err),
            "Cannot open \"/dev/ttyACM0\": Settings did not apply correctly. Retrying..."
        );
    }

    #[test]
    fn open_error_hint_for_permission_denied() {
        let err = serialport::Error::new(
            serialport::ErrorKind::Io(io::ErrorKind::PermissionDenied),
            "Permission denied",
        );
        let message = SerialInterface::open_error_message("/dev/ttyACM0", &err);
        assert!(message.starts_with("Cannot open \"/dev/ttyACM0\": Permission denied. "));
        assert!(message.ends_with(". Retrying..."));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn permission_hint_names_the_group_of_the_port() {
        let hint = SerialInterface::group_hint(&PortGroup::Join("uucp".to_string()));
        assert!(hint.contains("`sudo usermod -aG uucp $USER`"));
        assert!(!hint.contains("dialout"));

        for group in [PortGroup::NoneSuitable, PortGroup::Unknown] {
            assert!(!SerialInterface::group_hint(&group).contains("usermod"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn port_group_is_read_from_the_device() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let set_mode = |mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o660);
        let gid = file.as_file().metadata().unwrap().gid();
        let expected = match nix::unistd::Group::from_gid(gid.into()).unwrap() {
            _ if gid == 0 => PortGroup::NoneSuitable,
            Some(group) => PortGroup::Join(group.name),
            None => PortGroup::Unknown,
        };
        assert_eq!(SerialInterface::port_group(path), expected);

        // Joining a group that has no access to the port would not help.
        set_mode(0o600);
        assert_eq!(SerialInterface::port_group(path), PortGroup::NoneSuitable);

        assert_eq!(
            SerialInterface::port_group("/dev/no-such-port"),
            PortGroup::Unknown
        );
    }

    #[test]
    fn open_error_hint_for_busy_port() {
        // EBUSY reaches us as `Unknown` + its strerror text.
        let err = serialport::Error::new(serialport::ErrorKind::Unknown, "Device or resource busy");
        assert!(
            SerialInterface::open_error_hint("/dev/ttyACM0", &err)
                .is_some_and(|hint| hint.contains("Another program"))
        );
    }

    #[test]
    fn open_error_hint_absent_for_missing_port() {
        let err = serialport::Error::new(
            serialport::ErrorKind::Io(io::ErrorKind::NotFound),
            "No such file or directory",
        );
        assert_eq!(SerialInterface::open_error_hint("/dev/ttyACM0", &err), None);
    }

    fn usb(vid: u16, pid: u16, serial: Option<&str>) -> UsbPortInfo {
        UsbPortInfo {
            vid,
            pid,
            serial_number: serial.map(str::to_string),
            manufacturer: None,
            product: None,
            interface: None,
        }
    }

    #[test]
    fn matches_same_device_by_serial_number() {
        let a = usb(0x10c4, 0xea60, Some("ABC123"));
        let b = usb(0x10c4, 0xea60, Some("ABC123"));
        assert!(SerialInterface::usb_matches(&a, &b));
    }

    #[test]
    fn rejects_different_serial_number() {
        let a = usb(0x10c4, 0xea60, Some("ABC123"));
        let b = usb(0x10c4, 0xea60, Some("XYZ789"));
        assert!(!SerialInterface::usb_matches(&a, &b));
    }

    #[test]
    fn rejects_candidate_without_serial_when_stored_has_one() {
        // A serial number is stable across re-plugs, so a same-vid/pid device
        // that reports none is a different unit, not the one we learned.
        let stored = usb(0x10c4, 0xea60, Some("ABC123"));
        assert!(!SerialInterface::usb_matches(
            &stored,
            &usb(0x10c4, 0xea60, None)
        ));
    }

    #[test]
    fn rejects_different_vid_or_pid() {
        let a = usb(0x10c4, 0xea60, Some("ABC123"));
        assert!(!SerialInterface::usb_matches(
            &a,
            &usb(0x0403, 0xea60, Some("ABC123"))
        ));
        assert!(!SerialInterface::usb_matches(
            &a,
            &usb(0x10c4, 0x6001, Some("ABC123"))
        ));
    }

    #[test]
    fn falls_back_to_vid_pid_when_serial_number_absent() {
        // Cheap adapters (e.g. CH340) report no serial number: vid+pid is then
        // the best signal we have, so a match on those alone is accepted.
        let stored = usb(0x1a86, 0x7523, None);
        assert!(SerialInterface::usb_matches(
            &stored,
            &usb(0x1a86, 0x7523, None)
        ));
        assert!(SerialInterface::usb_matches(
            &stored,
            &usb(0x1a86, 0x7523, Some("whatever"))
        ));
    }
}
