use crate::plugin::engine::PluginEngineCommand;
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::mpsc::Sender,
};

/// The port name that opens a [`SimPort`] instead of a device.
pub const SIM_PORT: &str = "sim";

/// A serial port with no device behind it: plugins play the device, getting
/// what is written to it in `on_sim_recv` and answering with `sim.send`.
pub struct SimPort {
    from_device: VecDeque<u8>,
    plugin_engine: Sender<PluginEngineCommand>,
}

impl SimPort {
    pub fn new(plugin_engine: Sender<PluginEngineCommand>) -> Self {
        Self {
            from_device: VecDeque::new(),
            plugin_engine,
        }
    }

    /// Queues `bytes` as sent by the simulated device, to be read back.
    pub fn send_from_device(&mut self, bytes: &[u8]) {
        self.from_device.extend(bytes);
    }
}

impl Read for SimPort {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.from_device.is_empty() {
            return Err(io::ErrorKind::TimedOut.into());
        }

        let len = buf.len().min(self.from_device.len());
        for (dst, src) in buf.iter_mut().zip(self.from_device.drain(..len)) {
            *dst = src;
        }
        Ok(len)
    }
}

impl Write for SimPort {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.plugin_engine.send(PluginEngineCommand::SimReceived {
            message: buf.to_vec(),
        });
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn reading_with_nothing_from_the_device_times_out() {
        let (sender, _receiver) = channel();
        let mut port = SimPort::new(sender);

        let err = port.read(&mut [0u8; 4]).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn bytes_from_the_device_are_read_in_order_across_reads() {
        let (sender, _receiver) = channel();
        let mut port = SimPort::new(sender);
        port.send_from_device(b"OK");
        port.send_from_device(b"\r\n");

        let mut first = [0u8; 3];
        let mut rest = [0u8; 3];
        assert_eq!(port.read(&mut first).unwrap(), 3);
        assert_eq!(port.read(&mut rest).unwrap(), 1);

        assert_eq!(&first, b"OK\r");
        assert_eq!(rest[0], b'\n');
        assert!(port.read(&mut rest).is_err());
    }

    #[test]
    fn each_write_reaches_the_plugin_engine_whole() {
        let (sender, receiver) = channel();
        let mut port = SimPort::new(sender);

        assert_eq!(port.write(b"AT\r\n").unwrap(), 4);

        match receiver.try_recv() {
            Ok(PluginEngineCommand::SimReceived { message }) => assert_eq!(message, b"AT\r\n"),
            _ => panic!("the write must reach the plugin engine as SimReceived"),
        }
    }
}
