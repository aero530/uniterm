//! Transport abstraction over serial and SSH.
//!
//! An enum rather than a trait object: async trait methods are not dyn-compatible, and with
//! two variants an enum is both simpler and cheaper than pulling in `async-trait`.
//!
//! The session loop is written against this, so adding the reconnect button (plan task 3)
//! means driving one state machine rather than two.

use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::{ClearBuffer, SerialPort, SerialStream};

use super::ssh::SshTransport;
use crate::discovery;

/// Size of each serial read.
const READ_BUFFER: usize = 8192;
/// When closing, give up on unsent serial data after this long without any of it moving.
const DRAIN_STALL: Duration = Duration::from_secs(1);
/// Longest that closing may be held up by unsent serial data, even if it is still moving.
const DRAIN_LIMIT: Duration = Duration::from_secs(5);

/// What came back from the link.
pub enum Incoming {
    /// Received bytes.
    Data(Vec<u8>),
    /// The link ended. `None` is a clean end, `Some` carries the reason.
    Closed(Option<String>),
    /// The remote program finished on its own, e.g. the user typed `exit`. Not a drop.
    Exited(String),
}

/// A live connection.
pub enum Transport {
    Serial(SerialTransport),
    Ssh(SshTransport),
}

impl Transport {
    /// Wait for the next bytes, or for the link to end.
    pub async fn recv(&mut self) -> Incoming {
        match self {
            Self::Serial(serial) => serial.recv().await,
            Self::Ssh(ssh) => ssh.recv().await,
        }
    }

    pub async fn send(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            Self::Serial(serial) => serial.send(data).await,
            Self::Ssh(ssh) => ssh.send(data).await,
        }
    }

    /// Tell the far end the terminal size changed. A no-op for serial, which has no concept
    /// of one.
    pub async fn resize(&mut self, columns: u16, rows: u16) -> Result<(), String> {
        match self {
            Self::Serial(_) => Ok(()),
            Self::Ssh(ssh) => ssh.resize(columns, rows).await,
        }
    }

    /// Periodic liveness check.
    ///
    /// Serial polls for the port still being present, which is how an unplugged USB adapter
    /// is noticed. SSH relies on russh's keepalive, which surfaces a dead link by closing the
    /// channel, so there is nothing to poll.
    pub async fn check_alive(&mut self) -> Option<String> {
        match self {
            Self::Serial(serial) => serial.check_alive().await,
            Self::Ssh(_) => None,
        }
    }

    /// Close the link. `abandon` discards data that is still waiting to go out, for when a
    /// send has already been given up on.
    pub async fn close(self, abandon: bool) {
        match self {
            Self::Serial(serial) => serial.close(abandon).await,
            Self::Ssh(ssh) => ssh.close().await,
        }
    }
}

/// A live serial port.
pub struct SerialTransport {
    stream: SerialStream,
    name: String,
    buffer: Vec<u8>,
}

impl SerialTransport {
    pub fn new(stream: SerialStream, name: String) -> Self {
        Self {
            stream,
            name,
            buffer: vec![0; READ_BUFFER],
        }
    }

    async fn recv(&mut self) -> Incoming {
        match self.stream.read(&mut self.buffer).await {
            // A real end-of-stream. The Tauri build treated this as `break` and reported
            // success, so the UI kept showing a connected port.
            Ok(0) => Incoming::Closed(Some("Port closed the connection.".to_owned())),
            Ok(count) => Incoming::Data(self.buffer[..count].to_vec()),
            Err(e) => Incoming::Closed(Some(format!("Read failed: {e}"))),
        }
    }

    async fn send(&mut self, data: &[u8]) -> Result<(), String> {
        self.stream
            .write_all(data)
            .await
            .map_err(|e| format!("Write failed: {e}"))
    }

    /// Let queued data out, then discard whatever will not go.
    ///
    /// On Windows the handle stays open until its last write completes, even after being
    /// dropped. With flow control on and the device holding us off that never happens, and the
    /// port could not be opened again until the application exited.
    async fn close(mut self, abandon: bool) {
        if abandon || !self.drain().await {
            let _ = self.stream.clear(ClearBuffer::Output);
        }
    }

    /// Wait for the output queue to empty. Returns false if it stopped moving.
    async fn drain(&mut self) -> bool {
        let started = Instant::now();
        let mut moved_at = started;
        let mut remaining = u32::MAX;
        loop {
            match self.stream.bytes_to_write() {
                Ok(0) | Err(_) => return true,
                Ok(left) if left < remaining => {
                    remaining = left;
                    moved_at = Instant::now();
                }
                Ok(_) => {}
            }
            if moved_at.elapsed() >= DRAIN_STALL || started.elapsed() >= DRAIN_LIMIT {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn check_alive(&mut self) -> Option<String> {
        let name = self.name.clone();
        // Enumeration is a blocking syscall, so it does not belong inline in an async task.
        let present = tokio::task::spawn_blocking(move || discovery::port_present(&name))
            .await
            .unwrap_or(true);
        if present {
            None
        } else {
            Some(format!("{} disappeared (device unplugged?).", self.name))
        }
    }
}

/// Open a serial port.
pub fn open_serial(settings: &crate::settings::SerialSettings) -> Result<Transport, String> {
    let builder = tokio_serial::new(&settings.name, settings.baud_rate)
        .data_bits(settings.data_bits.into())
        .flow_control(settings.flow_control.into())
        .parity(settings.parity.into())
        .stop_bits(settings.stop_bits.into());

    match SerialStream::open(&builder) {
        Ok(stream) => Ok(Transport::Serial(SerialTransport::new(
            stream,
            settings.name.clone(),
        ))),
        Err(e) => Err(format!("Unable to open {}: {e}", settings.name)),
    }
}
