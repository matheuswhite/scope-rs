use std::sync::mpsc::{Receiver, Sender};

use crate::{
    infra::task::Task,
    interfaces::{
        rtt_if::{RttCommand, RttConnections, RttInterface, RttSetup, RttShared},
        serial_if::{SerialCommand, SerialConnections, SerialInterface, SerialSetup, SerialShared},
    },
};

pub mod file_transfer;
pub mod rtt_elf;
pub mod rtt_if;
pub mod serial_if;
pub mod sim_port;

pub type InterfaceTask = Task<InterfaceShared, InterfaceCommand>;

pub enum InterfaceCommand {
    Rtt(RttCommand),
    Serial(SerialCommand),
}

pub enum InterfaceShared {
    Rtt(RttShared),
    Serial(SerialShared),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterfaceType {
    Rtt,
    Serial,
}

impl InterfaceTask {
    pub fn spawn_serial_interface(
        connections: SerialConnections,
        cmd_sender: Sender<InterfaceCommand>,
        cmd_receiver: Receiver<InterfaceCommand>,
        setup: SerialSetup,
    ) -> Self {
        Self::new(
            InterfaceShared::Serial(SerialShared::new(setup)),
            connections,
            SerialInterface::task,
            cmd_sender,
            cmd_receiver,
        )
    }

    pub fn spawn_rtt_interface(
        connections: RttConnections,
        cmd_sender: Sender<InterfaceCommand>,
        cmd_receiver: Receiver<InterfaceCommand>,
        setup: RttSetup,
    ) -> Self {
        Self::new(
            InterfaceShared::Rtt(RttShared::new(setup)),
            connections,
            RttInterface::task,
            cmd_sender,
            cmd_receiver,
        )
    }
}

/// Whether the interface is still trying to connect, as opposed to connected
/// or idle (started without a port, or disconnected by the user).
pub fn is_trying_to_connect(shared: &crate::infra::task::Shared<InterfaceShared>) -> bool {
    let shared = shared.read().expect("Cannot get interface lock for read");
    match &*shared {
        InterfaceShared::Serial(serial) => {
            matches!(serial.mode, serial_if::SerialMode::Reconnecting)
        }
        InterfaceShared::Rtt(rtt) => matches!(rtt.mode, rtt_if::RttMode::Reconnecting),
    }
}
