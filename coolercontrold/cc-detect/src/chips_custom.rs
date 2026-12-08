// SPDX-FileCopyrightText: 2026 Guy Boldon, megadjc and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Chips requiring custom detection logic beyond simple ID matching.

use log::debug;

use crate::chip_db::ChipEntry;
use crate::port_io::{PortIo, PortIoError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseRegisters {
    /// MSB at 0x60, LSB at 0x61.
    Standard,
    /// MSB at 0x67, LSB at 0x66, as `sensors-detect` and kernel `sch56xx-common` define them.
    Sch56xx,
}

pub struct CustomChip {
    pub entry: ChipEntry,
    pub base_registers: BaseRegisters,
    /// Called after the standard config mode entry for the family.
    pub detect: fn(&mut dyn PortIo, u16, u16) -> Result<bool, PortIoError>,
}

/// SMSC non-standard chips identify through register 0x0D instead of 0x20.
#[must_use]
pub fn custom_smsc_ns_chips() -> Vec<CustomChip> {
    // None has a sensor driver, so there are no actionable entries.
    Vec::new()
}

#[must_use]
pub fn custom_smsc_chips() -> Vec<CustomChip> {
    vec![
        // SCH5627 uses registers 0x66/0x67 for base address instead of 0x60/0x61
        CustomChip {
            entry: ChipEntry {
                name: "SMSC SCH5627 Super IO".into(),
                driver: "sch5627".into(),
                devid: 0xC6,
                devid_mask: 0xFF,
                logdev: 0x0C,
                features: vec!["voltage".into(), "fan".into(), "temp".into()],
            },
            base_registers: BaseRegisters::Sch56xx,
            detect: smsc_sch5627_detect,
        },
        // SCH5636 uses registers 0x66/0x67 for base address instead of 0x60/0x61
        CustomChip {
            entry: ChipEntry {
                name: "SMSC SCH5636 Super IO".into(),
                driver: "sch5636".into(),
                devid: 0xC7,
                devid_mask: 0xFF,
                logdev: 0x0C,
                features: vec!["voltage".into(), "fan".into(), "temp".into()],
            },
            base_registers: BaseRegisters::Sch56xx,
            detect: smsc_sch5636_detect,
        },
    ]
}

fn smsc_sch5627_detect(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
) -> Result<bool, PortIoError> {
    port_io.outb(addr_reg, 0x20)?;
    let id = port_io.inb(data_reg)?;
    if id == 0xC6 {
        debug!("SCH5627 detected via custom detection (non-standard base regs 0x66/0x67)");
        return Ok(true);
    }
    Ok(false)
}

fn smsc_sch5636_detect(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
) -> Result<bool, PortIoError> {
    port_io.outb(addr_reg, 0x20)?;
    let id = port_io.inb(data_reg)?;
    if id == 0xC7 {
        debug!("SCH5636 detected via custom detection (non-standard base regs 0x66/0x67)");
        return Ok(true);
    }
    Ok(false)
}

/// National Semiconductor chips that share the same device ID but are
/// differentiated by register 0x27.
#[must_use]
pub fn custom_natsemi_chips() -> Vec<CustomChip> {
    vec![CustomChip {
        entry: ChipEntry {
            name: "Nat. Semi. PC8374L Super IO Sensors".into(),
            driver: String::new(), // driver "to-be-written" in upstream
            devid: 0xF1,
            devid_mask: 0xFF,
            logdev: 0x08,
            features: vec!["voltage".into(), "fan".into(), "temp".into()],
        },
        base_registers: BaseRegisters::Standard,
        detect: pc8374l_detect,
    }]
}

fn pc8374l_detect(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
) -> Result<bool, PortIoError> {
    port_io.outb(addr_reg, 0x20)?;
    let id = port_io.inb(data_reg)?;
    if id != 0xF1 {
        return Ok(false);
    }
    port_io.outb(addr_reg, 0x27)?;
    let rev = port_io.inb(data_reg)?;
    debug!("PC8374L/WPCD377I disambiguation: reg 0x27 = 0x{rev:02X}");
    Ok(rev < 0x80) // PC8374L has rev < 0x80, WPCD377I has rev >= 0x80
}

/// Family indices: 0=ITE, 1=Winbond, 2=NatSemi, 3=SMSC
#[must_use]
pub fn all_custom_chips() -> Vec<(usize, Vec<CustomChip>)> {
    vec![(2, custom_natsemi_chips()), (3, custom_smsc_chips())]
}

/// The ITE eSPI-to-LPC bridge ID. When detected in the fast path, it means
/// the real Super-I/O chip is behind an eSPI bus and inaccessible.
pub const ITE_ESPI_BRIDGE_ID: u16 = 0x8883;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port_io::MockPortIo;

    #[test]
    fn test_pc8374l_detect_positive() {
        let mut mock = MockPortIo::new(vec![
            0xF1, // devid
            0x11, // reg 0x27
        ]);
        let result = pc8374l_detect(&mut mock, 0x2E, 0x2F).unwrap();
        assert!(result);
    }

    #[test]
    fn test_pc8374l_detect_wpcd377i() {
        let mut mock = MockPortIo::new(vec![
            0xF1, // devid
            0x91, // reg 0x27
        ]);
        let result = pc8374l_detect(&mut mock, 0x2E, 0x2F).unwrap();
        assert!(!result);
    }

    #[test]
    fn test_pc8374l_detect_wrong_id() {
        let mut mock = MockPortIo::new(vec![0xE1]);
        let result = pc8374l_detect(&mut mock, 0x2E, 0x2F).unwrap();
        assert!(!result);
    }

    #[test]
    fn test_sch5627_detect_positive() {
        let mut mock = MockPortIo::new(vec![0xC6]);
        let result = smsc_sch5627_detect(&mut mock, 0x2E, 0x2F).unwrap();
        assert!(result);
    }

    #[test]
    fn test_sch5627_detect_negative() {
        let mut mock = MockPortIo::new(vec![0x00]);
        let result = smsc_sch5627_detect(&mut mock, 0x2E, 0x2F).unwrap();
        assert!(!result);
    }

    #[test]
    fn test_all_custom_chips() {
        let chips = all_custom_chips();
        assert!(!chips.is_empty());
        let natsemi = &chips[0];
        assert_eq!(natsemi.0, 2);
        let smsc = &chips[1];
        assert_eq!(smsc.0, 3);
        assert_eq!(smsc.1.len(), 2);
    }
}
