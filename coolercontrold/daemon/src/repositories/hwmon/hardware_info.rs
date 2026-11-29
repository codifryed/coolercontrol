// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What an hwmon device's hardware is: a short model to show it under, and the details that
//! model leaves out. Display only, and read once when the device is detected.

use crate::device::{self, DeviceDetail, DeviceDetailKey, MAX_DEVICE_DETAILS};
use crate::repositories::hwmon::ata_identity::{self, AtaIdentity, RotationRate};
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::devices::{self, HidNames, PciDeviceNames};
use crate::repositories::hwmon::dmi::{self, DmiInfo};
use crate::repositories::hwmon::identity::IdentityReader;
use crate::repositories::hwmon::nvme_facts;
use crate::repositories::hwmon::spd5118;
use std::ops::Not;
use std::path::Path;

/// The name the `NVMe` driver gives its hwmon device.
const NVME_DEVICE_NAME: &str = "nvme";
const BYTES_PER_MB: u128 = 1_000_000;
const BYTES_PER_GB: u128 = 1000 * BYTES_PER_MB;
const GB_PER_TB: u128 = 1000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HardwareInfo {
    pub model: Option<String>,
    pub details: Vec<DeviceDetail>,
}

/// Everything read about a device, before a model is chosen from it.
#[derive(Debug, Default)]
struct Facts {
    /// The device's own `model` attribute, as a drive has.
    own_model: Option<String>,
    firmware_version: Option<String>,
    /// The device's own PCI names, or those of the PCI device it is a part of.
    pci: Option<PciDeviceNames>,
    hid: Option<HidNames>,
    /// The memory module's model, from its SPD.
    dimm_model: Option<String>,
    /// Who made the device, where something other than its HID strings says: a memory module's
    /// SPD, or an `NVMe` drive's PCI vendor.
    maker: Option<String>,
    /// Set only for a board sensor: a platform device with no identity of its own.
    dmi: Option<DmiInfo>,
    /// Set only for a drive.
    capacity_bytes: Option<u64>,
    rotation_rate: Option<RotationRate>,
    form_factor: Option<&'static str>,
    /// The link a drive is on, as `SATA 6.0 Gb/s` or `PCIe 4.0 x4`.
    interface: Option<String>,
}

/// Reads what there is to know of the device at `path`. A read that stalls leaves its part out:
/// the device is kept either way.
pub async fn detect(
    path: &Path,
    hwmon_name: &str,
    identity: &IdentityReader,
    io: &DeviceIo,
) -> HardwareInfo {
    let facts = gather(path, hwmon_name, identity, io).await;
    let model = facts.model(hwmon_name);
    let details = facts.details(model.as_deref());
    HardwareInfo { model, details }
}

async fn gather(path: &Path, hwmon_name: &str, identity: &IdentityReader, io: &DeviceIo) -> Facts {
    // Resolved once: each resolution is a `realpath`, and one that fails is logged.
    let device_path = devices::get_static_device_path_str(path);
    let device = device_path.as_deref().map(Path::new);
    let scsi_model = devices::get_device_model_name(path, identity)
        .await
        .unwrap_or_default();
    // A SATA drive's own answer, where there is one, is whole. Its SCSI attributes are cut short.
    let ata = read_ata_identity(path, scsi_model.as_deref(), identity).await;
    let mut facts = Facts {
        own_model: ata.model.or(scsi_model),
        firmware_version: match ata.firmware_revision {
            Some(revision) => Some(revision),
            None => devices::get_device_firmware_version(path, identity)
                .await
                .unwrap_or_default(),
        },
        pci: read_pci_names(path, device, identity).await,
        hid: devices::get_hid_names(path, device, identity)
            .await
            .unwrap_or_default(),
        capacity_bytes: ata.capacity_bytes,
        rotation_rate: ata.rotation_rate,
        form_factor: ata.form_factor,
        interface: ata.interface.map(str::to_owned),
        ..Default::default()
    };
    if hwmon_name == NVME_DEVICE_NAME {
        if let Some(controller) = device {
            let nvme = nvme_facts::read(controller, identity).await;
            facts.capacity_bytes = nvme.capacity_bytes;
            facts.interface = nvme.interface;
        }
    }
    let mut spd_maker = None;
    if spd5118::affects(hwmon_name) {
        let module = spd5118::read_identity(path, io).await;
        facts.dimm_model = module.model;
        spd_maker = module.maker;
    }
    facts.maker = maker(hwmon_name, facts.pci.as_ref(), spd_maker);
    if facts.has_own_identity().not() {
        let is_platform_device = device_path.as_deref().is_some_and(dmi::is_platform_device);
        if is_platform_device {
            facts.dmi = DmiInfo::read(identity).await.ok();
        }
    }
    facts
}

/// The drive's ATA identity, or an empty one unless its SCSI model confirms it: the page is
/// not always filled as expected, and a wrong reading of it is still printable text.
async fn read_ata_identity(
    path: &Path,
    scsi_model: Option<&str>,
    identity: &IdentityReader,
) -> AtaIdentity {
    let ata = ata_identity::read(path, identity)
        .await
        .unwrap_or_default()
        .unwrap_or_default();
    let is_confirmed = scsi_model.is_some_and(|scsi_model| ata.is_confirmed_by(scsi_model));
    if is_confirmed {
        ata
    } else {
        AtaIdentity::default()
    }
}

/// The device's own PCI names, or those of the PCI device that the device at the canonical
/// path `device` is a part of.
async fn read_pci_names(
    path: &Path,
    device: Option<&Path>,
    identity: &IdentityReader,
) -> Option<PciDeviceNames> {
    let own_names = devices::get_device_pci_names(path, identity)
        .await
        .unwrap_or_default();
    if own_names.is_some() {
        return own_names;
    }
    devices::get_parent_pci_names(device?, identity)
        .await
        .unwrap_or_default()
}

/// Who made the device named `hwmon_name`: an `NVMe` drive's PCI vendor, or else the maker a
/// memory module's SPD gives. PCI names say nothing of the maker of any other device.
fn maker(
    hwmon_name: &str,
    pci: Option<&PciDeviceNames>,
    spd_maker: Option<&str>,
) -> Option<String> {
    if hwmon_name == NVME_DEVICE_NAME {
        return pci.and_then(nvme_maker);
    }
    spd_maker.map(str::to_owned)
}

/// Who made an `NVMe` drive, as far as its PCI ids say: the drive answers with no maker's
/// name, only these ids. The subsystem vendor is whoever built the drive around the controller.
fn nvme_maker(pci: &PciDeviceNames) -> Option<String> {
    pci.subvendor_name
        .clone()
        .or_else(|| pci.vendor_name.clone())
}

/// A drive's size as it is sold: in decimal units, so a drive of 2 000 398 934 016 bytes is
/// `2 TB`. Whole GB below a TB, and TB to two places, which tells a 1.92 TB drive from a 2 TB one.
fn format_capacity(bytes: u64) -> Option<String> {
    if bytes == 0 {
        return None;
    }
    // Widened so that rounding overflows for no size.
    let bytes = u128::from(bytes);
    let gigabytes = (bytes + BYTES_PER_GB / 2) / BYTES_PER_GB;
    if gigabytes == 0 {
        let megabytes = (bytes + BYTES_PER_MB / 2) / BYTES_PER_MB;
        return Some(format!("{} MB", megabytes.max(1)));
    }
    if gigabytes < GB_PER_TB {
        return Some(format!("{gigabytes} GB"));
    }
    let hundredths_per_tb = BYTES_PER_GB * GB_PER_TB / 100;
    let hundredths = (bytes + hundredths_per_tb / 2) / hundredths_per_tb;
    let (whole, fraction) = (hundredths / 100, hundredths % 100);
    if fraction == 0 {
        return Some(format!("{whole} TB"));
    }
    if fraction.is_multiple_of(10) {
        return Some(format!("{whole}.{} TB", fraction / 10));
    }
    Some(format!("{whole}.{fraction:02} TB"))
}

impl Facts {
    /// Whether the device says anything of itself, in which case the board's name is not its.
    fn has_own_identity(&self) -> bool {
        let sources = [
            self.own_model.is_some(),
            self.pci.is_some(),
            self.hid.is_some(),
            self.dimm_model.is_some(),
        ];
        sources.contains(&true)
    }

    /// The short name: what the device says of itself, then what its PCI ids, HID strings or
    /// memory module say, then the board it is part of.
    fn model(&self, hwmon_name: &str) -> Option<String> {
        if self.own_model.is_some() {
            return self.own_model.clone();
        }
        let pci_model = self
            .pci
            .as_ref()
            .and_then(|names| names.subdevice_name.as_ref().or(names.device_name.as_ref()));
        if pci_model.is_some() {
            return pci_model.cloned();
        }
        let hid_product = self.hid.as_ref().and_then(|names| names.product.as_ref());
        if hid_product.is_some() {
            return hid_product.cloned();
        }
        if self.dimm_model.is_some() {
            return self.dimm_model.clone();
        }
        let machine_name = self.dmi.as_ref().and_then(DmiInfo::machine_name)?;
        Some(dmi::board_model(machine_name, hwmon_name))
    }

    /// Every fact but the one the model already states, in a fixed order. A serial number is
    /// never one of them: it identifies the owner's own unit, and this is shown and shared.
    fn details(&self, model: Option<&str>) -> Vec<DeviceDetail> {
        let hid = self.hid.as_ref();
        let manufacturer = hid
            .and_then(|names| names.manufacturer.as_ref())
            .or(self.maker.as_ref());
        let own = [
            (DeviceDetailKey::Manufacturer, manufacturer.cloned()),
            (
                DeviceDetailKey::Product,
                hid.and_then(|names| names.product.clone()),
            ),
            (
                DeviceDetailKey::FirmwareVersion,
                self.firmware_version.clone(),
            ),
            (
                DeviceDetailKey::Capacity,
                self.capacity_bytes.and_then(format_capacity),
            ),
            (
                DeviceDetailKey::RotationRate,
                self.rotation_rate.map(|rate| rate.to_string()),
            ),
            (
                DeviceDetailKey::FormFactor,
                self.form_factor.map(str::to_owned),
            ),
            (DeviceDetailKey::Interface, self.interface.clone()),
        ];
        let mut details = Vec::with_capacity(MAX_DEVICE_DETAILS);
        details.extend(own.into_iter().filter_map(|(key, value)| {
            let value = value?;
            Some(DeviceDetail { key, value })
        }));
        if let Some(pci) = self.pci.as_ref() {
            details.extend(pci.details());
        }
        if let Some(dmi) = self.dmi.as_ref() {
            details.extend(dmi.details());
        }
        details.retain(|detail| Some(detail.value.as_str()) != model);
        // A PCI vendor that only says the manufacturer over again.
        details.retain(|detail| {
            let is_vendor = matches!(
                detail.key,
                DeviceDetailKey::PciVendor | DeviceDetailKey::PciSubsystemVendor
            );
            if is_vendor.not() {
                return true;
            }
            let repeats_manufacturer = Some(&detail.value) == manufacturer;
            repeats_manufacturer.not()
        });
        assert!(details.len() <= MAX_DEVICE_DETAILS);
        device::bound_detail_values(&mut details);
        details.shrink_to_fit();
        details
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs;
    use crate::repositories::hwmon::ddr5_spd;

    fn keys_of(details: &[DeviceDetail]) -> Vec<DeviceDetailKey> {
        details.iter().map(|detail| detail.key).collect()
    }

    fn value_of(details: &[DeviceDetail], key: DeviceDetailKey) -> Option<&str> {
        details
            .iter()
            .find(|detail| detail.key == key)
            .map(|detail| detail.value.as_str())
    }

    /// Sets the IDENTIFY words of a 2 TB 5400 RPM laptop drive on a 6.0 Gb/s link, in an ATA
    /// information page: the link speed, 48-bit addresses and their sector count, the form
    /// factor and the rotation rate.
    fn set_drive_fact_words(page: &mut [u8]) {
        let words: [(usize, u16); 6] = [
            (77, 0x0006),
            (83, 0x4400),
            (100, 0x88B0),
            (101, 0xE8E0),
            (168, 0x0003),
            (217, 5400),
        ];
        for (index, value) in words {
            let offset = 60 + index * 2;
            page[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        }
    }

    fn msi_board() -> DmiInfo {
        DmiInfo {
            system_vendor: Some("Micro-Star International Co., Ltd.".to_owned()),
            board_name: Some("MAG X870 TOMAHAWK WIFI (MS-7E51)".to_owned()),
            bios_version: Some("1.A67".to_owned()),
            ..Default::default()
        }
    }

    /// Goal: the model is the most specific name there is, in a fixed order of preference.
    /// Method: facts holding every source at once, then with each better one taken away.
    #[test]
    fn model_prefers_the_most_specific_source() {
        let mut facts = Facts {
            own_model: Some("WD_BLACK SN850X 1000GB".to_owned()),
            pci: Some(PciDeviceNames {
                vendor_name: Some("Sandisk Corp".to_owned()),
                device_name: Some("WD Black SN850X NVMe SSD".to_owned()),
                subvendor_name: Some("Sandisk Corp".to_owned()),
                subdevice_name: Some("SN850X Subsystem".to_owned()),
            }),
            hid: Some(HidNames {
                manufacturer: None,
                product: Some("OCTO".to_owned()),
            }),
            dimm_model: Some("G.Skill 24 GB DDR5".to_owned()),
            dmi: Some(msi_board()),
            ..Default::default()
        };
        assert_eq!(
            facts.model("nvme").as_deref(),
            Some("WD_BLACK SN850X 1000GB")
        );
        facts.own_model = None;
        assert_eq!(facts.model("nvme").as_deref(), Some("SN850X Subsystem"));
        if let Some(pci) = facts.pci.as_mut() {
            pci.subdevice_name = None;
        }
        assert_eq!(
            facts.model("nvme").as_deref(),
            Some("WD Black SN850X NVMe SSD")
        );
        facts.pci = None;
        assert_eq!(facts.model("octo").as_deref(), Some("OCTO"));
        facts.hid = None;
        assert_eq!(
            facts.model("spd5118").as_deref(),
            Some("G.Skill 24 GB DDR5")
        );
        facts.dimm_model = None;
        assert_eq!(
            facts.model("nct6687").as_deref(),
            Some("MAG X870 TOMAHAWK WIFI (nct6687)")
        );
        facts.dmi = None;
        assert_eq!(facts.model("nct6687"), None);
    }

    /// Goal: the details state what the short model leaves out, and do not repeat the model.
    /// Method: the Octo, whose product is its model, and a board sensor, whose model is a
    /// shortened board name.
    #[test]
    fn details_hold_what_the_model_leaves_out() {
        let octo = Facts {
            hid: Some(HidNames {
                manufacturer: Some("Aqua Computer GmbH & Co. KG".to_owned()),
                product: Some("OCTO".to_owned()),
            }),
            ..Default::default()
        };
        let model = octo.model("octo");
        let details = octo.details(model.as_deref());
        assert_eq!(keys_of(&details), vec![DeviceDetailKey::Manufacturer]);
        assert_eq!(
            value_of(&details, DeviceDetailKey::Manufacturer),
            Some("Aqua Computer GmbH & Co. KG")
        );

        let board_sensor = Facts {
            dmi: Some(msi_board()),
            ..Default::default()
        };
        let model = board_sensor.model("nct6687");
        let details = board_sensor.details(model.as_deref());
        assert_eq!(
            keys_of(&details),
            vec![
                DeviceDetailKey::SystemVendor,
                DeviceDetailKey::BoardName,
                DeviceDetailKey::BiosVersion
            ]
        );
        assert_eq!(
            value_of(&details, DeviceDetailKey::BoardName),
            Some("MAG X870 TOMAHAWK WIFI (MS-7E51)")
        );
    }

    /// Goal: an NVMe drive and a memory module name their manufacturer, and a PCI vendor that
    /// repeats it is not shown again.
    /// Method: a drive whose two PCI vendors agree, one whose controller is another maker's,
    /// and a module with its SPD's maker.
    #[test]
    fn details_name_the_manufacturer_once() {
        let pci = PciDeviceNames {
            vendor_name: Some("Sandisk Corp".to_owned()),
            device_name: Some("WD Black SN850X NVMe SSD".to_owned()),
            subvendor_name: Some("Sandisk Corp".to_owned()),
            subdevice_name: None,
        };
        let drive = Facts {
            own_model: Some("WD_BLACK SN850X 1000GB".to_owned()),
            maker: nvme_maker(&pci),
            pci: Some(pci),
            ..Default::default()
        };
        let details = drive.details(drive.model("nvme").as_deref());
        assert_eq!(
            keys_of(&details),
            vec![DeviceDetailKey::Manufacturer, DeviceDetailKey::PciDevice]
        );
        assert_eq!(
            value_of(&details, DeviceDetailKey::Manufacturer),
            Some("Sandisk Corp")
        );

        let pci = PciDeviceNames {
            vendor_name: Some("Phison Electronics Corporation".to_owned()),
            subvendor_name: Some("Corsair".to_owned()),
            ..Default::default()
        };
        assert_eq!(nvme_maker(&pci).as_deref(), Some("Corsair"));
        let drive = Facts {
            maker: nvme_maker(&pci),
            pci: Some(pci),
            ..Default::default()
        };
        assert_eq!(
            keys_of(&drive.details(None)),
            vec![DeviceDetailKey::Manufacturer, DeviceDetailKey::PciVendor]
        );
        assert_eq!(nvme_maker(&PciDeviceNames::default()), None);

        let module = Facts {
            dimm_model: Some("G.Skill 24 GB DDR5 (F5-8400J4052G24G)".to_owned()),
            maker: Some("G.Skill".to_owned()),
            ..Default::default()
        };
        let details = module.details(module.model("spd5118").as_deref());
        assert_eq!(keys_of(&details), vec![DeviceDetailKey::Manufacturer]);
        assert_eq!(
            value_of(&details, DeviceDetailKey::Manufacturer),
            Some("G.Skill")
        );
    }

    /// Goal: a drive's size reads as the size it is sold as.
    /// Method: the byte counts real drives report, and the edges of each unit.
    #[test]
    fn capacity_is_in_the_units_drives_are_sold_in() {
        assert_eq!(format_capacity(2_000_398_934_016).as_deref(), Some("2 TB"));
        assert_eq!(format_capacity(1_000_204_886_016).as_deref(), Some("1 TB"));
        assert_eq!(
            format_capacity(4_096_805_658_624).as_deref(),
            Some("4.1 TB")
        );
        assert_eq!(
            format_capacity(1_920_383_410_176).as_deref(),
            Some("1.92 TB")
        );
        assert_eq!(
            format_capacity(18_000_207_937_536).as_deref(),
            Some("18 TB")
        );
        assert_eq!(format_capacity(160_041_885_696).as_deref(), Some("160 GB"));
        assert_eq!(format_capacity(999_499_999_999).as_deref(), Some("999 GB"));
        assert_eq!(format_capacity(999_500_000_000).as_deref(), Some("1 TB"));
        assert_eq!(format_capacity(256_060_514_304).as_deref(), Some("256 GB"));
        assert_eq!(format_capacity(64_000_000).as_deref(), Some("64 MB"));
        assert_eq!(format_capacity(1).as_deref(), Some("1 MB"));
        assert_eq!(format_capacity(0), None);
        assert!(format_capacity(u64::MAX).is_some());
    }

    /// Goal: a drive's facts follow its firmware, in a fixed order, and a fact that is not
    /// known has no row.
    /// Method: a hard drive with every fact, then a drive with only a size.
    #[test]
    fn details_state_what_a_drive_reports() {
        let drive = Facts {
            own_model: Some("ST2000LX001-1RG174".to_owned()),
            firmware_version: Some("SDM1".to_owned()),
            capacity_bytes: Some(2_000_398_934_016),
            rotation_rate: Some(RotationRate::Rpm(5400)),
            form_factor: Some("2.5 inch"),
            interface: Some("SATA 6.0 Gb/s".to_owned()),
            ..Default::default()
        };
        let details = drive.details(drive.model("drivetemp").as_deref());
        assert_eq!(
            keys_of(&details),
            vec![
                DeviceDetailKey::FirmwareVersion,
                DeviceDetailKey::Capacity,
                DeviceDetailKey::RotationRate,
                DeviceDetailKey::FormFactor,
                DeviceDetailKey::Interface,
            ]
        );
        assert_eq!(value_of(&details, DeviceDetailKey::Capacity), Some("2 TB"));
        assert_eq!(
            value_of(&details, DeviceDetailKey::RotationRate),
            Some("5400 RPM")
        );

        let sized_only = Facts {
            capacity_bytes: Some(4_096_805_658_624),
            ..Default::default()
        };
        let details = sized_only.details(None);
        assert_eq!(keys_of(&details), vec![DeviceDetailKey::Capacity]);
    }

    /// Goal: a value the hardware made too long is cut before it is shown.
    /// Method: a firmware revision a page long, as a sysfs attribute can be.
    #[test]
    fn details_bound_what_the_hardware_supplies() {
        let facts = Facts {
            firmware_version: Some("9".repeat(4096)),
            ..Default::default()
        };

        let details = facts.details(None);

        assert_eq!(
            value_of(&details, DeviceDetailKey::FirmwareVersion).map(str::len),
            Some(device::DEVICE_DETAIL_VALUE_LEN_MAX)
        );
    }

    /// Goal: a device with nothing known about it has no model and no details.
    /// Method: empty facts.
    #[test]
    fn nothing_known_gives_nothing() {
        let facts = Facts::default();
        assert!(facts.has_own_identity().not());
        assert_eq!(facts.model("hwmon3"), None);
        assert!(facts.details(None).is_empty());
    }

    /// Goal: a device off the platform bus is never given the board's name or its details, and a
    /// drive's own attributes are read as they are.
    /// Method: a device directory without attributes, then with a drive's. Neither sits under
    /// the platform bus, so the host's DMI table is not read.
    #[test]
    fn detect_keeps_the_board_off_other_devices() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let device = tmp.path().join("device");
            cc_fs::create_dir_all(&device).await.unwrap();
            let identity = IdentityReader::inline();
            let io = DeviceIo::default();

            let info = detect(tmp.path(), "nct6687", &identity, &io).await;
            assert_eq!(info, HardwareInfo::default());

            for (attribute, content) in [
                ("model", "WD_BLACK SN850X 1000GB  \n"),
                ("firmware_rev", "620311WD\n"),
                ("serial", "23011A801234\n"),
            ] {
                cc_fs::write(device.join(attribute), content.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let info = detect(tmp.path(), "nvme", &identity, &io).await;
            assert_eq!(info.model.as_deref(), Some("WD_BLACK SN850X 1000GB"));
            // The drive's serial is there to read, and stays out.
            assert_eq!(
                keys_of(&info.details),
                vec![DeviceDetailKey::FirmwareVersion]
            );
            assert_eq!(
                value_of(&info.details, DeviceDetailKey::FirmwareVersion),
                Some("620311WD")
            );
        });
    }

    /// Goal: a memory module found by detection names the maker its SPD gives.
    /// Method: a device directory holding a G.Skill module's SPD as its `eeprom`.
    #[test]
    fn detect_names_a_memory_modules_maker() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let device = tmp.path().join("device");
            cc_fs::create_dir_all(&device).await.unwrap();
            let eeprom = ddr5_spd::TestSpd::g_skill_24_gb().bytes();
            cc_fs::write(device.join("eeprom"), eeprom).await.unwrap();

            let info = detect(
                tmp.path(),
                "spd5118",
                &IdentityReader::inline(),
                &DeviceIo::default(),
            )
            .await;

            assert_eq!(
                info.model.as_deref(),
                Some("G.Skill 24 GB DDR5 (F5-8400J4052G24G)")
            );
            assert_eq!(
                value_of(&info.details, DeviceDetailKey::Manufacturer),
                Some("G.Skill")
            );
        });
    }

    /// Goal: the maker comes from the PCI names for an NVMe drive only, and from the SPD for a
    /// memory module.
    /// Method: hand-built PCI names under an NVMe and a GPU hwmon name, then a module's SPD
    /// maker. No PCI ID database is read.
    #[test]
    fn maker_follows_the_kind_of_device() {
        let pci = PciDeviceNames {
            vendor_name: Some("Sandisk Corp".to_owned()),
            device_name: Some("WD Black SN850X NVMe SSD".to_owned()),
            ..Default::default()
        };

        assert_eq!(
            maker(NVME_DEVICE_NAME, Some(&pci), None).as_deref(),
            Some("Sandisk Corp")
        );
        assert_eq!(maker(NVME_DEVICE_NAME, None, None), None);
        assert_eq!(maker("amdgpu", Some(&pci), None), None);
        assert_eq!(
            maker("spd5118", None, Some("G.Skill")).as_deref(),
            Some("G.Skill")
        );
    }

    /// Goal: a SATA drive shows its whole model and firmware revision, not the cut SCSI ones,
    /// and the facts its page states.
    /// Method: a drive directory with the SCSI attributes and an ATA information page whose
    /// IDENTIFY strings are longer than those attributes, with a drive's fact words set.
    #[test]
    fn detect_prefers_a_sata_drives_own_answer() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let device = tmp.path().join("device");
            cc_fs::create_dir_all(&device).await.unwrap();
            // Each character pair is swapped, as ATA strings are.
            let mut page = vec![0_u8; 572];
            page[1] = 0x89;
            page[56] = 0xEC;
            page[60 + 46..60 + 54].copy_from_slice(b"P41CEL40");
            page[60 + 54..60 + 74].copy_from_slice(b"NIET LSSSD2AWB61G0L3");
            set_drive_fact_words(&mut page);
            for (attribute, content) in [
                ("model", b"INTEL SSDSA2BW16\n".to_vec()),
                ("rev", b"4PC1\n".to_vec()),
                ("vpd_pg89", page),
            ] {
                cc_fs::write(device.join(attribute), content).await.unwrap();
            }

            let info = detect(
                tmp.path(),
                "drivetemp",
                &IdentityReader::inline(),
                &DeviceIo::default(),
            )
            .await;

            assert_eq!(info.model.as_deref(), Some("INTEL SSDSA2BW160G3L"));
            assert_eq!(
                value_of(&info.details, DeviceDetailKey::FirmwareVersion),
                Some("4PC1LE04")
            );
            for (key, value) in [
                (DeviceDetailKey::Capacity, "2 TB"),
                (DeviceDetailKey::RotationRate, "5400 RPM"),
                (DeviceDetailKey::FormFactor, "2.5 inch"),
                (DeviceDetailKey::Interface, "SATA 6.0 Gb/s"),
            ] {
                assert_eq!(value_of(&info.details, key), Some(value));
            }
        });
    }

    /// Goal: an NVMe drive found by detection shows its size and the link it is on.
    /// Method: an hwmon directory whose `device` links to a controller laid out as the kernel
    /// does, under a PCI device without ids, so no PCI ID database is read.
    #[test]
    fn detect_reads_an_nvme_drives_facts() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let controller = tmp.path().join("0000:04:00.0/nvme/nvme2");
            let namespace = controller.join("nvme2n1");
            let pci_device = controller.join("device");
            let hwmon = controller.join("hwmon3");
            for dir in [&namespace, &pci_device, &hwmon] {
                cc_fs::create_dir_all(dir).await.unwrap();
            }
            std::os::unix::fs::symlink(&controller, hwmon.join("device")).unwrap();
            for (path, content) in [
                (controller.join("model"), "WD_BLACK SN850X 4000GB  \n"),
                (namespace.join("size"), "8001573552\n"),
                (pci_device.join("current_link_speed"), "16.0 GT/s PCIe\n"),
                (pci_device.join("current_link_width"), "4\n"),
            ] {
                cc_fs::write(path, content.as_bytes().to_vec())
                    .await
                    .unwrap();
            }

            let info = detect(
                &hwmon,
                "nvme",
                &IdentityReader::inline(),
                &DeviceIo::default(),
            )
            .await;

            assert_eq!(info.model.as_deref(), Some("WD_BLACK SN850X 4000GB"));
            assert_eq!(
                keys_of(&info.details),
                vec![DeviceDetailKey::Capacity, DeviceDetailKey::Interface]
            );
            assert_eq!(
                value_of(&info.details, DeviceDetailKey::Capacity),
                Some("4.1 TB")
            );
            assert_eq!(
                value_of(&info.details, DeviceDetailKey::Interface),
                Some("PCIe 4.0 x4")
            );

            // The same files under another driver's name are no drive's.
            let info = detect(
                &hwmon,
                "nct6687",
                &IdentityReader::inline(),
                &DeviceIo::default(),
            )
            .await;
            assert!(info.details.is_empty());
        });
    }

    /// Goal: a page that does not agree with the drive's SCSI model is not believed, for the
    /// model, the firmware revision or the drive's facts, and the SCSI values are kept.
    /// Method: the same drive with its IDENTIFY strings in the other byte order, as a
    /// big-endian kernel leaves them. They parse to printable text that is not the drive's.
    #[test]
    fn detect_keeps_the_scsi_values_when_the_page_disagrees() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let device = tmp.path().join("device");
            cc_fs::create_dir_all(&device).await.unwrap();
            let mut page = vec![0_u8; 572];
            page[1] = 0x89;
            page[56] = 0xEC;
            page[60 + 46..60 + 54].copy_from_slice(b"4PC1LE04");
            page[60 + 54..60 + 74].copy_from_slice(b"INTEL SSDSA2BW160G3L");
            set_drive_fact_words(&mut page);
            for (attribute, content) in [
                ("model", b"INTEL SSDSA2BW16\n".to_vec()),
                ("rev", b"4PC1\n".to_vec()),
                ("vpd_pg89", page),
            ] {
                cc_fs::write(device.join(attribute), content).await.unwrap();
            }

            let info = detect(
                tmp.path(),
                "drivetemp",
                &IdentityReader::inline(),
                &DeviceIo::default(),
            )
            .await;

            assert_eq!(info.model.as_deref(), Some("INTEL SSDSA2BW16"));
            assert_eq!(
                value_of(&info.details, DeviceDetailKey::FirmwareVersion),
                Some("4PC1")
            );
            assert_eq!(
                keys_of(&info.details),
                vec![DeviceDetailKey::FirmwareVersion]
            );
        });
    }
}
