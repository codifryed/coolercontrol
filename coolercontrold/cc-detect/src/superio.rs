// SPDX-FileCopyrightText: 2026 Guy Boldon, megadjc and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Super-I/O two-path detection algorithm.
//!
//! Implements the detection approach from the TsunamiMommy/lm-sensors fork:
//! 1. **Fast path (non-invasive)**: Read chip ID without entering config mode
//! 2. **Fallback path**: Enter config mode with family-specific password sequences
//!
//! This prevents hardware issues, especially on Gigabyte motherboards where
//! sending entry sequences can interfere with ITE chips.

use log::{debug, info, warn};

use crate::chip_db::{ChipDatabase, ChipEntry, ChipFamily};
use crate::chips_custom::{all_custom_chips, BaseRegisters, CustomChip, ITE_ESPI_BRIDGE_ID};
use crate::port_io::{PortIo, PortIoError};

/// Standard Super-I/O register addresses (PNP ISA spec).
const DEVIDREG_HI: u8 = 0x20;
const DEVIDREG_LO: u8 = 0x21;
const LOGDEVREG: u8 = 0x07;
const ACTREG: u8 = 0x30;
const ACTMASK: u8 = 0x01;
const BASEREG_MSB: u8 = 0x60;
const BASEREG_LSB: u8 = 0x61;
const SCH56XX_BASEREG_LSB: u8 = 0x66;
const SCH56XX_BASEREG_MSB: u8 = 0x67;

/// Drivers claim an 8-byte aligned range, so they drop the low three bits
/// before checking for an unset address.
const BASE_ADDRESS_MASK: u16 = !0x07;

/// Drivers that skip a chip whose sensor device is switched off. Every other
/// known driver switches it on itself or does not check.
const DRIVERS_REFUSING_INACTIVE: [&str; 8] = [
    "f71805f", "f71882fg", "it87", "pc87360", "pc87427", "sch5627", "sch5636", "vt1211",
];

pub const SUPERIO_ADDRS: [(u16, u16); 2] = [(0x2E, 0x2F), (0x4E, 0x4F)];

#[derive(Debug, Clone)]
pub struct DetectedChip {
    pub name: String,
    pub driver: String,
    pub address: u16,
    pub base_address: u16,
    pub device_id: u16,
    pub features: Vec<String>,
    pub active: bool,
}

impl DetectedChip {
    /// Whether the firmware left the sensor device in a state the chip's driver
    /// refuses. Says nothing about whether that driver knows the chip.
    #[must_use]
    pub fn is_firmware_disabled(&self) -> bool {
        // The aligned address is what drivers use, so 0x0001 also counts as unset.
        if self.base_address & BASE_ADDRESS_MASK == 0 {
            return true;
        }
        if self.active {
            return false;
        }
        DRIVERS_REFUSING_INACTIVE.contains(&self.driver.as_str())
    }
}

pub fn detect_superio(port_io: &mut dyn PortIo, db: &ChipDatabase) -> Vec<DetectedChip> {
    let custom_chips = all_custom_chips();
    let mut detected = Vec::new();

    for &(addr_reg, data_reg) in &SUPERIO_ADDRS {
        debug!("Probing Super-I/O at address 0x{addr_reg:02X}/0x{data_reg:02X}");

        let mut unknown_id: Option<u16> = None;

        match try_fast_path(port_io, addr_reg, data_reg, db) {
            Ok((Some(chip), _)) => {
                info!(
                    "Detected {} at 0x{:02X} id:0x{:04X} (driver: {}) (Fast path)",
                    chip.name, addr_reg, chip.device_id, chip.driver
                );
                detected.push(chip);
                continue;
            }
            Ok((None, id)) => {
                unknown_id = id;
                debug!("No chip detected at 0x{addr_reg:02X} (Fast path)");
            }
            Err(err) => {
                debug!("Error at 0x{addr_reg:02X} (Fast path): {err}");
            }
        }

        match try_fallback_path(port_io, addr_reg, data_reg, db, &custom_chips) {
            Ok((Some(chip), _)) => {
                info!(
                    "Detected {} at 0x{:02X} id:0x{:04X} (driver: {}) (Fallback path)",
                    chip.name, addr_reg, chip.device_id, chip.driver
                );
                detected.push(chip);
                unknown_id = None; // Chip found; clear any fast-path unknown.
            }
            Ok((None, id)) => {
                if unknown_id.is_none() {
                    unknown_id = id;
                }
                debug!("No chip detected at 0x{addr_reg:02X} (Fallback path)");
            }
            Err(err) => {
                debug!("Error at 0x{addr_reg:02X} (Fallback path): {err}");
            }
        }

        // Single consolidated log per address for any unrecognized device ID.
        if let Some(id) = unknown_id {
            info!(
                "Unrecognized Super-I/O chip at 0x{addr_reg:02X} id:0x{id:04X}, \
                 no known driver to load"
            );
        }
    }

    detected
}

/// The second value is an unrecognized device ID, for the caller's consolidated log.
fn try_fast_path(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    db: &ChipDatabase,
) -> Result<(Option<DetectedChip>, Option<u16>), PortIoError> {
    let id = read_device_id(port_io, addr_reg, data_reg)?;
    debug!("Fast path read ID at 0x{addr_reg:02X}: 0x{id:04X}");

    if id == 0x0000 || id == 0xFFFF {
        // 0x0000/0xFFFF = no chip/not readable, config mode entry required.
        return Ok((None, None));
    }

    if id == ITE_ESPI_BRIDGE_ID {
        warn!(
            "ITE eSPI-to-LPC Bridge detected at 0x{addr_reg:02X}. \
             The Super-I/O chip is behind an eSPI bus and may be \
             inaccessible until the next system restart."
        );
        return Ok((None, None));
    }

    if let Some((_, chip)) = db.find_chip(id) {
        if chip.has_driver() {
            let base_addr = read_base_address(
                port_io,
                addr_reg,
                data_reg,
                chip.logdev,
                BaseRegisters::Standard,
            )?;
            let active = read_activation(port_io, addr_reg, data_reg, chip.logdev)?;
            return Ok((
                Some(DetectedChip {
                    name: chip.name.clone(),
                    driver: chip.driver.clone(),
                    address: addr_reg,
                    base_address: base_addr,
                    device_id: id,
                    features: chip.features.clone(),
                    active,
                }),
                None,
            ));
        }
        info!(
            "Detected {} at 0x{addr_reg:02X} id:0x{id:04X} (no driver) (Fast path)",
            chip.name
        );
        return Ok((None, None));
    }
    debug!("Unrecognized chip at 0x{addr_reg:02X} id:0x{id:04X} (Fast path)");

    Ok((None, Some(id)))
}

/// The second value is the first unrecognized device ID seen across all families, for the
/// caller's consolidated log.
fn try_fallback_path(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    db: &ChipDatabase,
    custom_chips: &[(usize, Vec<CustomChip>)],
) -> Result<(Option<DetectedChip>, Option<u16>), PortIoError> {
    // Ensure clean state before probing.
    exit_superio(port_io, addr_reg, data_reg)?;

    let mut unknown_id: Option<u16> = None;

    for (family_idx, family) in db.families.iter().enumerate() {
        let family_custom_chips: Vec<&CustomChip> = custom_chips
            .iter()
            .filter(|(idx, _)| *idx == family_idx)
            .flat_map(|(_, chips)| chips.iter())
            .collect();

        match probe_family(port_io, addr_reg, data_reg, family, &family_custom_chips) {
            Ok((Some(chip), _)) => {
                exit_superio(port_io, addr_reg, data_reg)?;
                return Ok((Some(chip), None));
            }
            Ok((None, id)) => {
                if unknown_id.is_none() {
                    unknown_id = id;
                }
                exit_superio(port_io, addr_reg, data_reg)?;
            }
            Err(err) => {
                // Always try to exit config mode even on error.
                let _ = exit_superio(port_io, addr_reg, data_reg);
                debug!(
                    "Error probing family {} at 0x{:02X}: {}",
                    family.name, addr_reg, err
                );
            }
        }
    }

    Ok((None, unknown_id))
}

fn try_custom_chip_detection(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    custom_chips: &[&CustomChip],
) -> Result<Option<DetectedChip>, PortIoError> {
    for custom_chip in custom_chips {
        match (custom_chip.detect)(port_io, addr_reg, data_reg) {
            Ok(true) => {
                debug!("Custom chip detected: {}", custom_chip.entry.name);
                if custom_chip.entry.has_driver() {
                    let (base_addr, active) = read_chip_details(
                        port_io,
                        addr_reg,
                        data_reg,
                        &custom_chip.entry,
                        custom_chip.base_registers,
                    )?;
                    return Ok(Some(DetectedChip {
                        name: custom_chip.entry.name.clone(),
                        driver: custom_chip.entry.driver.clone(),
                        address: addr_reg,
                        base_address: base_addr,
                        device_id: custom_chip.entry.devid,
                        features: custom_chip.entry.features.clone(),
                        active,
                    }));
                }
            }
            Ok(false) => {}
            Err(err) => {
                debug!(
                    "Custom detection error for {}: {}",
                    custom_chip.entry.name, err
                );
            }
        }
    }
    Ok(None)
}

/// The second value is an unrecognized device ID. A recognized but driverless chip returns
/// `(None, None)`.
fn probe_family(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    family: &ChipFamily,
    custom_chips: &[&CustomChip],
) -> Result<(Option<DetectedChip>, Option<u16>), PortIoError> {
    debug!("Probing family: {} at 0x{:02X}", family.name, addr_reg);

    let entry_seq = family.entry_sequence(addr_reg);
    for &byte in entry_seq {
        port_io.outb(addr_reg, byte)?;
    }

    if let Some(chip) = try_custom_chip_detection(port_io, addr_reg, data_reg, custom_chips)? {
        return Ok((Some(chip), None));
    }

    let id = read_device_id(port_io, addr_reg, data_reg)?;
    debug!("Family {}: read device ID 0x{:04X}", family.name, id);

    if id == 0x0000 || id == 0xFFFF {
        return Ok((None, None));
    }

    let mut matched_no_driver = false;
    for chip in &family.chips {
        if chip.matches_id(id) {
            if !chip.has_driver() {
                info!(
                    "Detected {} at 0x{addr_reg:02X} id:0x{id:04X} (no driver) (Family: {})",
                    chip.name, family.name
                );
                matched_no_driver = true;
                continue;
            }
            debug!("Matched chip: {} (driver: {})", chip.name, chip.driver);
            let (base_addr, active) =
                read_chip_details(port_io, addr_reg, data_reg, chip, BaseRegisters::Standard)?;
            return Ok((
                Some(DetectedChip {
                    name: chip.name.clone(),
                    driver: chip.driver.clone(),
                    address: addr_reg,
                    base_address: base_addr,
                    device_id: id,
                    features: chip.features.clone(),
                    active,
                }),
                None,
            ));
        }
    }

    // A no-driver match means the chip is recognized -- don't report it as unknown.
    if matched_no_driver {
        return Ok((None, None));
    }

    debug!(
        "Unrecognized chip at 0x{addr_reg:02X} id:0x{id:04X} (Family: {})",
        family.name
    );
    Ok((None, Some(id)))
}

fn read_device_id(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
) -> Result<u16, PortIoError> {
    port_io.outb(addr_reg, DEVIDREG_HI)?;
    let hi = port_io.inb(data_reg)?;
    port_io.outb(addr_reg, DEVIDREG_LO)?;
    let lo = port_io.inb(data_reg)?;
    Ok(u16::from(hi) << 8 | u16::from(lo))
}

fn read_chip_details(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    chip: &ChipEntry,
    base_registers: BaseRegisters,
) -> Result<(u16, bool), PortIoError> {
    let base_addr = read_base_address(port_io, addr_reg, data_reg, chip.logdev, base_registers)?;
    let active = read_activation(port_io, addr_reg, data_reg, chip.logdev)?;
    Ok((base_addr, active))
}

fn read_base_address(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    logdev: u8,
    base_registers: BaseRegisters,
) -> Result<u16, PortIoError> {
    port_io.outb(addr_reg, LOGDEVREG)?;
    port_io.outb(data_reg, logdev)?;

    let (msb_reg, lsb_reg) = match base_registers {
        BaseRegisters::Standard => (BASEREG_MSB, BASEREG_LSB),
        BaseRegisters::Sch56xx => (SCH56XX_BASEREG_MSB, SCH56XX_BASEREG_LSB),
    };
    // MSB first, as sensors-detect reads them.
    port_io.outb(addr_reg, msb_reg)?;
    let msb = port_io.inb(data_reg)?;
    port_io.outb(addr_reg, lsb_reg)?;
    let lsb = port_io.inb(data_reg)?;
    Ok(u16::from(msb) << 8 | u16::from(lsb))
}

fn read_activation(
    port_io: &mut dyn PortIo,
    addr_reg: u16,
    data_reg: u16,
    logdev: u8,
) -> Result<bool, PortIoError> {
    port_io.outb(addr_reg, LOGDEVREG)?;
    port_io.outb(data_reg, logdev)?;

    port_io.outb(addr_reg, ACTREG)?;
    let act = port_io.inb(data_reg)?;
    Ok((act & ACTMASK) != 0)
}

fn exit_superio(port_io: &mut dyn PortIo, addr_reg: u16, data_reg: u16) -> Result<(), PortIoError> {
    // SMSC/Winbond exit: write 0xAA to address register
    port_io.outb(addr_reg, 0xAA)?;
    // PNP-ISA "Return to Wait For Key" state
    port_io.outb(addr_reg, 0x02)?;
    port_io.outb(data_reg, 0x02)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port_io::MockPortIo;
    use std::ops::Not;

    fn make_test_db() -> ChipDatabase {
        ChipDatabase::load_compiled()
    }

    /// Values are returned in sequence for any `inb()` call regardless of port.
    fn mock_for_full_scan(mut reads: Vec<u8>) -> MockPortIo {
        // Pad with 0xFF for any remaining reads (fallback families, 2nd address, etc.)
        reads.resize(200, 0xFF);
        MockPortIo::new(reads)
    }

    fn chip_of(driver: &str, base_address: u16, active: bool) -> DetectedChip {
        DetectedChip {
            name: "Test Chip".into(),
            driver: driver.into(),
            address: 0x2E,
            base_address,
            device_id: 0x8613,
            features: Vec::new(),
            active,
        }
    }

    #[test]
    fn chip_without_a_base_address_is_firmware_disabled() {
        for driver in ["it87", "nct6775"] {
            for base_address in [0x0000, 0x0007] {
                assert!(chip_of(driver, base_address, true).is_firmware_disabled());
            }
            assert!(chip_of(driver, 0x0008, true).is_firmware_disabled().not());
            assert!(chip_of(driver, 0x0A30, true).is_firmware_disabled().not());
        }
    }

    #[test]
    fn inactive_chip_is_firmware_disabled_only_if_its_driver_refuses_it() {
        assert!(chip_of("it87", 0x0A30, false).is_firmware_disabled());
        assert!(chip_of("sch5627", 0x0A00, false).is_firmware_disabled());
        assert!(chip_of("nct6775", 0x0290, false)
            .is_firmware_disabled()
            .not());
        assert!(chip_of("nct6687", 0x0A20, false)
            .is_firmware_disabled()
            .not());
    }

    /// A driver missing from both lists would have its inactive chips reported
    /// as unsupported, so a new one has to be looked up in the kernel source.
    #[test]
    fn every_driver_is_classified_by_what_it_does_with_an_inactive_chip() {
        const DRIVERS_ACCEPTING_INACTIVE: [&str; 8] = [
            "dme1737",
            "nct6683",
            "nct6687",
            "nct6775",
            "smsc47b397",
            "smsc47m1",
            "w83627ehf",
            "w83627hf",
        ];
        let mut known: Vec<String> = crate::chip_db::compiled_drivers().to_vec();
        known.extend(
            all_custom_chips()
                .into_iter()
                .flat_map(|(_, chips)| chips)
                .filter(|chip| chip.entry.has_driver())
                .map(|chip| chip.entry.driver),
        );
        known.sort();
        known.dedup();

        let mut classified = [
            DRIVERS_REFUSING_INACTIVE.as_slice(),
            DRIVERS_ACCEPTING_INACTIVE.as_slice(),
        ]
        .concat();
        classified.sort_unstable();
        assert_eq!(classified, known);
    }

    #[test]
    fn test_fast_path_detects_ite_chip() {
        let mut mock = mock_for_full_scan(vec![
            0x86, 0x86, // fast path device ID at 0x2E
            0x02, 0x90, // base address
            0x01, // activation
        ]);
        let db = make_test_db();
        let results = detect_superio(&mut mock, &db);

        assert!(!results.is_empty(), "should detect at least one chip");
        let chip = &results[0];
        assert_eq!(chip.driver, "it87");
        assert!(chip.name.contains("IT8686E"));
        assert_eq!(chip.address, 0x2E);
        assert_eq!(chip.base_address, 0x0290);
        assert!(chip.active);
    }

    #[test]
    fn sch5627_reads_base_from_0x66() {
        let mut mock = MockPortIo::new(vec![
            0xC6, // device ID
            0x02, // base address high byte
            0x80, // base address low byte
            0x01, // activation
        ]);
        let smsc_chips = crate::chips_custom::custom_smsc_chips();
        let sch5627: Vec<&CustomChip> = smsc_chips.iter().take(1).collect();

        let chip = try_custom_chip_detection(&mut mock, 0x2E, 0x2F, &sch5627)
            .unwrap()
            .expect("the SCH5627 is detected");

        assert_eq!(chip.driver, "sch5627");
        assert_eq!(chip.base_address, 0x0280);
        assert!(chip.active);
        let selected: Vec<u8> = mock
            .writes
            .iter()
            .filter(|(port, _)| *port == 0x2E)
            .map(|(_, register)| *register)
            .collect();
        let msb_at = selected.iter().position(|&register| register == 0x67);
        let lsb_at = selected.iter().position(|&register| register == 0x66);
        assert!(msb_at.is_some_and(|msb_at| lsb_at.is_some_and(|lsb_at| msb_at < lsb_at)));
        assert!(selected.contains(&BASEREG_MSB).not());
    }

    #[test]
    fn test_fast_path_no_chip() {
        let mut mock = mock_for_full_scan(vec![]);
        let db = make_test_db();
        let results = detect_superio(&mut mock, &db);
        assert!(results.is_empty(), "should detect no chips");
    }

    #[test]
    fn test_espi_bridge_warning() {
        let mut mock = mock_for_full_scan(vec![
            0x88, 0x83, // eSPI bridge ID at 0x2E fast path
        ]);
        let db = make_test_db();
        let results = detect_superio(&mut mock, &db);
        assert!(results.is_empty());
    }

    #[test]
    fn test_fast_path_unknown_id() {
        // 0xABCD is a valid device ID that is in no chip family.
        let mut mock = mock_for_full_scan(vec![0xAB, 0xCD]);
        let db = make_test_db();
        let results = detect_superio(&mut mock, &db);
        assert!(
            results.is_empty(),
            "unrecognized device ID should not produce a detection"
        );
    }

    #[test]
    fn test_fallback_unknown_id() {
        // The fast path reads 0x0000, so the ITE fallback reads 0xABCD: valid, in no family.
        let mut mock = mock_for_full_scan(vec![0x00, 0x00, 0xAB, 0xCD]);
        let db = make_test_db();
        let results = detect_superio(&mut mock, &db);
        assert!(
            results.is_empty(),
            "unrecognized device ID in fallback should not produce a detection"
        );
    }

    #[test]
    fn test_read_device_id() {
        let mut mock = MockPortIo::new(vec![0x86, 0x86]);
        let id = read_device_id(&mut mock, 0x2E, 0x2F).unwrap();
        assert_eq!(id, 0x8686);
    }

    #[test]
    fn test_exit_superio_writes() {
        let mut mock = MockPortIo::new(vec![]);
        exit_superio(&mut mock, 0x2E, 0x2F).unwrap();
        assert_eq!(mock.writes, vec![(0x2E, 0xAA), (0x2E, 0x02), (0x2F, 0x02)]);
    }

    #[test]
    fn test_fallback_detects_winbond_chip() {
        // Fallback order is ITE, Winbond, NatSemi, SMSC, and ITE has no custom chips, so the
        // Winbond device ID follows two fast path reads and two ITE reads.
        let mut reads = vec![0x00; 4]; // fast path (2) + ITE devid (2)
        reads.extend([0x52, 0x00]); // Winbond family: W83627HF ID (8-bit devid)
        reads.extend([0x02, 0x90]); // base address
        reads.extend([0x01]); // activation
        reads.resize(200, 0xFF);
        let mut mock = MockPortIo::new(reads);
        let db = make_test_db();
        let results = detect_superio(&mut mock, &db);

        assert!(!results.is_empty(), "should detect Winbond chip");
        let chip = &results[0];
        assert_eq!(chip.driver, "w83627hf");
        assert!(chip.name.contains("W83627HF"));
    }
}
