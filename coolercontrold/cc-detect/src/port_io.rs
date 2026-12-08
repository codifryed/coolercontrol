// SPDX-FileCopyrightText: 2026 Guy Boldon, megadjc and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;

#[cfg(target_arch = "x86_64")]
use std::fs::{File, OpenOptions};
#[cfg(target_arch = "x86_64")]
use std::io::{Read, Seek, SeekFrom, Write};

#[derive(Debug)]
pub enum PortIoError {
    OpenFailed(std::io::Error),
    IoFailed(std::io::Error),
}

impl fmt::Display for PortIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenFailed(e) => write!(f, "failed to open /dev/port: {e}"),
            Self::IoFailed(e) => write!(f, "port I/O failed: {e}"),
        }
    }
}

impl std::error::Error for PortIoError {}

/// Trait for I/O port access - enables mocking in tests.
pub trait PortIo {
    /// # Errors
    ///
    /// * [`PortIoError::OpenFailed`]: The `/dev/port` device could not be opened.
    /// * [`PortIoError::IoFailed`]: A seek/read/write operation on the port failed.
    fn inb(&mut self, port: u16) -> Result<u8, PortIoError>;

    /// # Errors
    ///
    /// * [`PortIoError::IoFailed`]: A seek/read/write operation on the port failed.
    fn outb(&mut self, port: u16, value: u8) -> Result<(), PortIoError>;
}

#[cfg(target_arch = "x86_64")]
pub struct DevPort {
    file: File,
}

#[cfg(target_arch = "x86_64")]
impl DevPort {
    /// # Errors
    ///
    /// * [`PortIoError::OpenFailed`]: The `/dev/port` device could not be opened.
    pub fn open() -> Result<Self, PortIoError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/port")
            .map_err(PortIoError::OpenFailed)?;
        Ok(Self { file })
    }
}

#[cfg(target_arch = "x86_64")]
impl PortIo for DevPort {
    fn inb(&mut self, port: u16) -> Result<u8, PortIoError> {
        self.file
            .seek(SeekFrom::Start(u64::from(port)))
            .map_err(PortIoError::IoFailed)?;
        let mut buf = [0u8; 1];
        self.file
            .read_exact(&mut buf)
            .map_err(PortIoError::IoFailed)?;
        Ok(buf[0])
    }

    fn outb(&mut self, port: u16, value: u8) -> Result<(), PortIoError> {
        self.file
            .seek(SeekFrom::Start(u64::from(port)))
            .map_err(PortIoError::IoFailed)?;
        self.file.write_all(&[value]).map_err(PortIoError::IoFailed)
    }
}

#[cfg(test)]
pub struct MockPortIo {
    read_sequence: Vec<u8>,
    read_index: usize,
    pub writes: Vec<(u16, u8)>,
}

#[cfg(test)]
impl MockPortIo {
    #[must_use]
    pub fn new(read_sequence: Vec<u8>) -> Self {
        Self {
            read_sequence,
            read_index: 0,
            writes: Vec::new(),
        }
    }
}

#[cfg(test)]
impl PortIo for MockPortIo {
    fn inb(&mut self, _port: u16) -> Result<u8, PortIoError> {
        if self.read_index < self.read_sequence.len() {
            let value = self.read_sequence[self.read_index];
            self.read_index += 1;
            return Ok(value);
        }
        // Reads as an absent chip, the ID superio's probes treat as "nothing here".
        Ok(0xFF)
    }

    fn outb(&mut self, port: u16, value: u8) -> Result<(), PortIoError> {
        self.writes.push((port, value));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mock_port_io_sequence() {
        let mut mock = MockPortIo::new(vec![0x87, 0x12]);
        assert_eq!(mock.inb(0x2E).unwrap(), 0x87);
        assert_eq!(mock.inb(0x2F).unwrap(), 0x12);
        assert_eq!(mock.inb(0x2E).unwrap(), 0xFF);
    }

    #[test]
    fn test_mock_port_io_writes() {
        let mut mock = MockPortIo::new(vec![]);
        mock.outb(0x2E, 0x20).unwrap();
        mock.outb(0x2E, 0x07).unwrap();
        assert_eq!(mock.writes, vec![(0x2E, 0x20), (0x2E, 0x07)]);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[cfg(feature = "gated-tests")]
    fn test_dev_port_error_handling() {
        // The result depends on permissions: it only must not panic.
        let result = DevPort::open();
        let _ = result;
    }
}
