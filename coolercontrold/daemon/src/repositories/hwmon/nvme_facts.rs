// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What sysfs says of an `NVMe` drive beyond its name: its size and the `PCIe` link it is on.
//! Attributes the kernel holds in memory, so reading them wakes no drive.

use crate::repositories::hwmon::identity::IdentityReader;
use std::path::Path;

/// The unit of a block device's `size` attribute, whatever its sector size.
const SIZE_UNIT_BYTES: u64 = 512;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NvmeFacts {
    pub capacity_bytes: Option<u64>,
    /// The link the drive is on, as `PCIe 4.0 x4`.
    pub interface: Option<String>,
}

/// Reads the facts of the controller at the canonical path `controller`, as
/// `.../0000:04:00.0/nvme/nvme2`. A read that fails leaves its fact out, and one that stalls
/// ends the reads.
///
/// The size is that of the first namespace, which is the whole drive on all but enterprise
/// drives carved into several. It is read at `nvme2n1` only. Under native multipath a drive
/// that can have several controllers names its namespace `nvme2c2n1` instead, and has no size
/// here: finding it takes a directory listing, which the reader's worker does not offer.
pub async fn read(controller: &Path, reader: &IdentityReader) -> NvmeFacts {
    let mut facts = NvmeFacts::default();
    let controller_name = controller.file_name().and_then(|name| name.to_str());
    if let Some(controller_name) = controller_name {
        let size_path = controller.join(format!("{controller_name}n1")).join("size");
        // A stall is remembered under the namespace, which the link is not read from. Reading
        // on would park a second worker on the same drive.
        let Ok(size) = reader.text(&size_path).await else {
            return facts;
        };
        facts.capacity_bytes = size.as_deref().and_then(capacity_bytes);
    }
    facts.interface = read_interface(controller, reader).await;
    facts
}

/// The link's width is read only once its speed is known.
async fn read_interface(controller: &Path, reader: &IdentityReader) -> Option<String> {
    // The controller's `device` is the PCI device, which holds the link's state.
    let pci_device = controller.join("device");
    let speed = reader
        .text(&pci_device.join("current_link_speed"))
        .await
        .unwrap_or_default()?;
    let width = reader
        .text(&pci_device.join("current_link_width"))
        .await
        .unwrap_or_default();
    interface(&speed, width.as_deref())
}

fn capacity_bytes(size: &str) -> Option<u64> {
    let units = size.trim().parse::<u64>().ok()?;
    if units == 0 {
        return None;
    }
    units.checked_mul(SIZE_UNIT_BYTES)
}

/// The link as its `PCIe` generation and lane count. The kernel states the speed per lane, as
/// `16.0 GT/s PCIe`, and each generation has its own. None for a speed that is no generation's,
/// as `Unknown`.
fn interface(speed: &str, width: Option<&str>) -> Option<String> {
    let rate = speed.split_whitespace().next()?;
    let generation = match rate.strip_suffix(".0").unwrap_or(rate) {
        "2.5" => "1.0",
        "5" => "2.0",
        "8" => "3.0",
        "16" => "4.0",
        "32" => "5.0",
        "64" => "6.0",
        _ => return None,
    };
    let lanes = width
        .and_then(|width| width.trim().parse::<u8>().ok())
        .filter(|lanes| *lanes > 0);
    match lanes {
        Some(lanes) => Some(format!("PCIe {generation} x{lanes}")),
        None => Some(format!("PCIe {generation}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs;
    use crate::repositories::hwmon::device_io::DeviceIo;
    use std::time::Duration;

    /// Goal: the link reads as its generation and lanes, for each way the kernel writes a speed.
    /// Method: speeds as current and older kernels give them, with and without a lane count.
    #[test]
    fn the_link_is_named_by_its_generation() {
        assert_eq!(
            interface("16.0 GT/s PCIe\n", Some("4\n")).as_deref(),
            Some("PCIe 4.0 x4")
        );
        assert_eq!(
            interface("32.0 GT/s PCIe", Some("4")).as_deref(),
            Some("PCIe 5.0 x4")
        );
        assert_eq!(
            interface("8 GT/s", Some("2")).as_deref(),
            Some("PCIe 3.0 x2")
        );
        assert_eq!(
            interface("2.5 GT/s PCIe", Some("1")).as_deref(),
            Some("PCIe 1.0 x1")
        );
        assert_eq!(
            interface("5.0 GT/s PCIe", None).as_deref(),
            Some("PCIe 2.0")
        );
        assert_eq!(
            interface("16.0 GT/s PCIe", Some("0")).as_deref(),
            Some("PCIe 4.0")
        );
        assert_eq!(interface("Unknown", Some("4")), None);
        assert_eq!(interface("", Some("4")), None);
    }

    /// Goal: the size is counted in the 512 byte units sysfs uses, and a blank one is none.
    /// Method: the size a real 2 TB drive reports, then zero, text and an overflowing count.
    #[test]
    fn the_size_is_in_sysfs_units() {
        assert_eq!(capacity_bytes("3907029168\n"), Some(2_000_398_934_016));
        assert_eq!(capacity_bytes("0\n"), None);
        assert_eq!(capacity_bytes("big"), None);
        assert_eq!(capacity_bytes("18446744073709551615"), None);
    }

    /// Goal: the facts are read from the first namespace and the PCI device, and a controller
    /// with neither has none.
    /// Method: a controller directory laid out as the kernel does, empty and then filled.
    #[test]
    fn facts_are_read_from_the_controller() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let controller = tmp.path().join("0000:04:00.0/nvme/nvme2");
            let namespace = controller.join("nvme2n1");
            let pci_device = controller.join("device");
            cc_fs::create_dir_all(&namespace).await.unwrap();
            cc_fs::create_dir_all(&pci_device).await.unwrap();
            let reader = IdentityReader::inline();

            assert_eq!(read(&controller, &reader).await, NvmeFacts::default());

            for (path, content) in [
                (namespace.join("size"), "8001573552\n"),
                (pci_device.join("current_link_speed"), "16.0 GT/s PCIe\n"),
                (pci_device.join("current_link_width"), "4\n"),
            ] {
                cc_fs::write(path, content.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let facts = read(&controller, &reader).await;
            assert_eq!(facts.capacity_bytes, Some(4_096_805_658_624));
            assert_eq!(facts.interface.as_deref(), Some("PCIe 4.0 x4"));
        });
    }

    /// Goal: a drive whose size read stalls is not read again for its link, so it parks one
    /// worker and not two.
    /// Method: a filled controller read through a wedged worker whose replacement answers. A
    /// link read that went out would come back with the link.
    #[test]
    fn a_stalled_size_ends_the_reads() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let controller = tmp.path().join("0000:04:00.0/nvme/nvme2");
            let namespace = controller.join("nvme2n1");
            let pci_device = controller.join("device");
            cc_fs::create_dir_all(&namespace).await.unwrap();
            cc_fs::create_dir_all(&pci_device).await.unwrap();
            for (path, content) in [
                (namespace.join("size"), "8001573552\n"),
                (pci_device.join("current_link_speed"), "16.0 GT/s PCIe\n"),
                (pci_device.join("current_link_width"), "4\n"),
            ] {
                cc_fs::write(path, content.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let (wedged, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));
            let reader = IdentityReader::with_io(wedged, |_, _| DeviceIo::default());

            let facts = read(&controller, &reader).await;

            assert_eq!(facts, NvmeFacts::default());
        });
    }
}
