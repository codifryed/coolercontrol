// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What to show of a graphics card beyond its model: who made the chip and the card, its VBIOS
//! and its memory. Display only, and read once when the card is detected.

use crate::device::{self, DeviceDetail, DeviceDetailKey, MAX_DEVICE_DETAILS};
use crate::repositories::hwmon::devices::{PciDeviceNames, PciIds};
use std::ops::Not;

const BYTES_PER_MIB: u64 = 1024 * 1024;
const BYTES_PER_GIB: u64 = 1024 * BYTES_PER_MIB;

/// What was read of one card. Each part is absent when the card or its driver does not say.
/// Borrowed, as the facts are only read to build the details.
#[derive(Debug, Default)]
pub struct GpuFacts<'a> {
    /// The subsystem names are the card's maker and its name for the card.
    pub pci: Option<&'a PciDeviceNames>,
    pub vbios_version: Option<&'a str>,
    pub memory_bytes: Option<u64>,
}

impl GpuFacts<'_> {
    /// Every fact but one the model already states, in a fixed order.
    pub fn details(&self, model: Option<&str>) -> Vec<DeviceDetail> {
        let mut details = self.pci.map(PciDeviceNames::details).unwrap_or_default();
        let vbios_version = self
            .vbios_version
            .map(str::trim)
            .filter(|version| version.is_empty().not());
        if let Some(version) = vbios_version {
            details.push(DeviceDetail {
                key: DeviceDetailKey::VbiosVersion,
                value: version.to_owned(),
            });
        }
        if let Some(memory) = self.memory_bytes.and_then(format_memory) {
            details.push(DeviceDetail {
                key: DeviceDetailKey::VideoMemory,
                value: memory,
            });
        }
        details.retain(|detail| Some(detail.value.as_str()) != model);
        assert!(details.len() <= MAX_DEVICE_DETAILS);
        device::bound_detail_values(&mut details);
        details
    }
}

/// A card's memory as it is sold: in GB, or in MB below one. Drivers report under the nominal
/// size, 12 868 124 672 bytes for a 12 GB card and 34 190 917 632 for a 32 GB one, so the size
/// is rounded to the nearest half GB rather than cut. Halves, as cards of 1.5 GB were sold.
fn format_memory(bytes: u64) -> Option<String> {
    if bytes == 0 {
        return None;
    }
    // Halves of a GiB, rounded half up. Widened so that no size overflows.
    let half_gib = u128::from(BYTES_PER_GIB / 2);
    let halves = (u128::from(bytes) + half_gib / 2) / half_gib;
    if halves >= 2 {
        let whole = halves / 2;
        if halves.is_multiple_of(2) {
            return Some(format!("{whole} GB"));
        }
        return Some(format!("{whole}.5 GB"));
    }
    let mebibytes = bytes.saturating_add(BYTES_PER_MIB / 2) / BYTES_PER_MIB;
    Some(format!("{} MB", mebibytes.max(1)))
}

/// NVML packs two ids into each of its PCI values: the device id in the high 16 bits and the
/// vendor id in the low 16, as `0x2B8510DE` for device `2B85` of vendor `10DE`. A card without a
/// subsystem id is looked up with a zero one, which names nothing.
pub fn nvml_pci_ids(pci_device_id: u32, pci_sub_system_id: Option<u32>) -> PciIds {
    let (device_id, vendor_id) = split_ids(pci_device_id);
    let (subsystem_device_id, subsystem_vendor_id) = split_ids(pci_sub_system_id.unwrap_or(0));
    (
        vendor_id,
        device_id,
        subsystem_vendor_id,
        subsystem_device_id,
    )
}

/// The high and low 16 bits.
fn split_ids(packed: u32) -> (u16, u16) {
    let [high_1, high_0, low_1, low_0] = packed.to_be_bytes();
    (
        u16::from_be_bytes([high_1, high_0]),
        u16::from_be_bytes([low_1, low_0]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyed(details: &[DeviceDetail]) -> Vec<(DeviceDetailKey, &str)> {
        details
            .iter()
            .map(|detail| (detail.key, detail.value.as_str()))
            .collect()
    }

    /// Goal: a card shows its chip maker, its own maker, its VBIOS and its memory, and does not
    /// repeat its model.
    /// Method: what a real Radeon reports, with the PCI device name as the model.
    #[test]
    fn details_state_what_the_model_leaves_out() {
        let pci = PciDeviceNames {
            vendor_name: Some("Advanced Micro Devices, Inc. [AMD/ATI]".to_owned()),
            device_name: Some("Navi 22 [Radeon RX 6700 XT]".to_owned()),
            subvendor_name: Some("Micro-Star International Co., Ltd. [MSI]".to_owned()),
            subdevice_name: None,
        };
        let facts = GpuFacts {
            pci: Some(&pci),
            vbios_version: Some("113-V399TRIO-3OC\n"),
            memory_bytes: Some(12_868_124_672),
        };

        let details = facts.details(Some("Navi 22 [Radeon RX 6700 XT]"));

        assert_eq!(
            keyed(&details),
            vec![
                (
                    DeviceDetailKey::PciVendor,
                    "Advanced Micro Devices, Inc. [AMD/ATI]"
                ),
                (
                    DeviceDetailKey::PciSubsystemVendor,
                    "Micro-Star International Co., Ltd. [MSI]"
                ),
                (DeviceDetailKey::VbiosVersion, "113-V399TRIO-3OC"),
                (DeviceDetailKey::VideoMemory, "12 GB"),
            ]
        );
    }

    /// Goal: a card that says nothing has no details, and a blank VBIOS is not shown.
    /// Method: empty facts, then a whitespace-only version and no memory.
    #[test]
    fn nothing_known_gives_nothing() {
        assert!(GpuFacts::default().details(None).is_empty());
        let blank = GpuFacts {
            vbios_version: Some(" \n"),
            memory_bytes: Some(0),
            ..Default::default()
        };
        assert!(blank.details(None).is_empty());
    }

    /// Goal: a value the card made too long is cut before it is shown.
    /// Method: a VBIOS version a page long, as a sysfs attribute can be.
    #[test]
    fn details_bound_what_the_card_supplies() {
        let vbios_version = "9".repeat(4096);
        let facts = GpuFacts {
            vbios_version: Some(&vbios_version),
            ..Default::default()
        };

        let details = facts.details(None);

        assert_eq!(
            keyed(&details),
            vec![(
                DeviceDetailKey::VbiosVersion,
                &vbios_version[..device::DEVICE_DETAIL_VALUE_LEN_MAX]
            )]
        );
    }

    /// Goal: memory reads as the size the card is sold as.
    /// Method: sizes a little under nominal, as drivers report them, and one below a GB.
    #[test]
    fn memory_is_rounded_to_the_nominal_size() {
        assert_eq!(format_memory(12_868_124_672).as_deref(), Some("12 GB"));
        assert_eq!(format_memory(25_757_220_864).as_deref(), Some("24 GB"));
        assert_eq!(format_memory(34_190_917_632).as_deref(), Some("32 GB"));
        assert_eq!(format_memory(17_094_934_528).as_deref(), Some("16 GB"));
        assert_eq!(format_memory(8 * BYTES_PER_GIB).as_deref(), Some("8 GB"));
        assert_eq!(
            format_memory(3 * BYTES_PER_GIB / 2).as_deref(),
            Some("1.5 GB")
        );
        assert_eq!(
            format_memory(512 * BYTES_PER_MIB).as_deref(),
            Some("512 MB")
        );
        assert_eq!(format_memory(1).as_deref(), Some("1 MB"));
        assert_eq!(format_memory(0), None);
        assert!(format_memory(u64::MAX).is_some());
    }

    /// Goal: NVML's packed ids come apart into the four ids the PCI database is keyed by.
    /// Method: a packed device and subsystem id, then a card with no subsystem id.
    #[test]
    fn nvml_ids_are_unpacked() {
        assert_eq!(
            nvml_pci_ids(0x2B85_10DE, Some(0x4169_1458)),
            (0x10DE, 0x2B85, 0x1458, 0x4169)
        );
        assert_eq!(nvml_pci_ids(0x2B85_10DE, None), (0x10DE, 0x2B85, 0, 0));
    }
}
