// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The machine's identity from the firmware's DMI table, for the sensors that belong to the
//! board itself and so have no model of their own.

use crate::device::{DeviceDetail, DeviceDetailKey};
use crate::repositories::hwmon::identity::{IdentityReader, Stalled};
use std::ops::Not;
use std::path::Path;

const DMI_ID_DIR: &str = "/sys/class/dmi/id";
/// The sysfs root of the devices the board's own firmware or Super-I/O drivers register.
const PLATFORM_DEVICES_DIR: &str = "/sys/devices/platform/";
/// The SMBIOS chassis types of a machine sold as one unit, whose product name is the name its
/// owner knows: Portable, Laptop, Notebook, Sub Notebook, Tablet, Convertible and Detachable.
const PORTABLE_CHASSIS_TYPES: [u8; 7] = [8, 9, 10, 14, 30, 31, 32];
/// What firmware vendors leave in a field they never filled in, in lower case.
const PLACEHOLDERS: [&str; 9] = [
    "to be filled by o.e.m.",
    "default string",
    "system product name",
    "system version",
    "not applicable",
    "not specified",
    "none",
    "n/a",
    "invalid",
];
/// Lenovo puts the machine type, such as `20XWCTO1WW`, in the product name and the name on the
/// lid in the product version.
const VENDOR_LENOVO: &str = "lenovo";

/// Whether a canonical device path belongs to the platform bus.
pub fn is_platform_device(device_path: &str) -> bool {
    device_path.starts_with(PLATFORM_DEVICES_DIR)
}

/// What the DMI table says of the machine. A field the firmware left blank, or filled with a
/// placeholder, is None. The serial numbers are left unread: the kernel keeps them to root,
/// and device info reaches every API client.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DmiInfo {
    pub system_vendor: Option<String>,
    pub system_product: Option<String>,
    pub system_version: Option<String>,
    pub board_vendor: Option<String>,
    pub board_name: Option<String>,
    pub board_version: Option<String>,
    pub bios_version: Option<String>,
    pub bios_date: Option<String>,
    /// Whether the chassis is a laptop's or a tablet's.
    pub is_portable: bool,
}

impl DmiInfo {
    /// The running machine's. All None on a machine without a DMI table, as most ARM boards are.
    pub async fn read(reader: &IdentityReader) -> Result<Self, Stalled> {
        Self::read_from(Path::new(DMI_ID_DIR), reader).await
    }

    async fn read_from(dmi_dir: &Path, reader: &IdentityReader) -> Result<Self, Stalled> {
        let chassis_type = reader.text(&dmi_dir.join("chassis_type")).await?;
        let is_portable = chassis_type
            .and_then(|chassis_type| chassis_type.trim().parse::<u8>().ok())
            .is_some_and(|chassis_type| PORTABLE_CHASSIS_TYPES.contains(&chassis_type));
        Ok(Self {
            system_vendor: field(dmi_dir, "sys_vendor", reader).await?,
            system_product: field(dmi_dir, "product_name", reader).await?,
            system_version: field(dmi_dir, "product_version", reader).await?,
            board_vendor: field(dmi_dir, "board_vendor", reader).await?,
            board_name: field(dmi_dir, "board_name", reader).await?,
            board_version: field(dmi_dir, "board_version", reader).await?,
            bios_version: field(dmi_dir, "bios_version", reader).await?,
            bios_date: field(dmi_dir, "bios_date", reader).await?,
            is_portable,
        })
    }

    /// The name of the machine a board sensor sits on: the product for a laptop, whose board
    /// name is an internal code, and the motherboard for anything else. None when the firmware
    /// names neither.
    pub fn machine_name(&self) -> Option<&str> {
        if self.is_portable {
            if let Some(product_name) = self.product_name() {
                return Some(product_name);
            }
        }
        self.board_name.as_deref()
    }

    fn product_name(&self) -> Option<&str> {
        let is_lenovo = self
            .system_vendor
            .as_deref()
            .is_some_and(|vendor| vendor.eq_ignore_ascii_case(VENDOR_LENOVO));
        if is_lenovo {
            if let Some(version) = self.system_version.as_deref() {
                return Some(version);
            }
        }
        self.system_product.as_deref()
    }

    /// Every field the firmware filled in, system first.
    pub fn details(&self) -> impl Iterator<Item = DeviceDetail> + '_ {
        [
            (DeviceDetailKey::SystemVendor, &self.system_vendor),
            (DeviceDetailKey::SystemProduct, &self.system_product),
            (DeviceDetailKey::SystemVersion, &self.system_version),
            (DeviceDetailKey::BoardVendor, &self.board_vendor),
            (DeviceDetailKey::BoardName, &self.board_name),
            (DeviceDetailKey::BoardVersion, &self.board_version),
            (DeviceDetailKey::BiosVersion, &self.bios_version),
            (DeviceDetailKey::BiosDate, &self.bios_date),
        ]
        .into_iter()
        .filter_map(|(key, value)| {
            let value = value.clone()?;
            Some(DeviceDetail { key, value })
        })
    }
}

/// The model of a board sensor, i.e. `MAG X870 TOMAHAWK WIFI (nct6687)`. The driver's name is
/// part of it since a board can carry more than one such sensor.
pub fn board_model(machine_name: &str, hwmon_name: &str) -> String {
    debug_assert!(machine_name.is_empty().not());
    debug_assert!(hwmon_name.is_empty().not());
    format!("{} ({hwmon_name})", without_board_code(machine_name))
}

/// Drops the code some vendors append in parentheses, as MSI does in
/// `MAG X870 TOMAHAWK WIFI (MS-7E51)`, so the model does not end in two parentheticals.
fn without_board_code(machine_name: &str) -> &str {
    if machine_name.ends_with(')').not() {
        return machine_name;
    }
    match machine_name.rfind(" (") {
        // A name that is nothing but a parenthetical is kept whole.
        Some(code_index) if code_index > 0 => machine_name[..code_index].trim_end(),
        _ => machine_name,
    }
}

/// One DMI field, or None when it is absent, blank or a placeholder.
async fn field(
    dmi_dir: &Path,
    name: &str,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let text = reader.text(&dmi_dir.join(name)).await?;
    Ok(text.as_deref().and_then(meaningful))
}

fn meaningful(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if PLACEHOLDERS.contains(&text.to_ascii_lowercase().as_str()) {
        return None;
    }
    Some(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs;

    /// Reads a DMI directory holding each `(field, value)`.
    async fn dmi_of(fields: &[(&str, &str)]) -> DmiInfo {
        let dir = tempfile::tempdir().unwrap();
        for (name, value) in fields {
            cc_fs::write(dir.path().join(name), format!("{value}\n").into_bytes())
                .await
                .unwrap();
        }
        DmiInfo::read_from(dir.path(), &IdentityReader::inline())
            .await
            .unwrap()
    }

    /// Goal: a desktop is named by its motherboard, not by the product fields a board vendor
    /// fills with a code or leaves alone.
    /// Method: the DMI strings of an MSI desktop board.
    #[test]
    fn a_desktop_is_named_by_its_board() {
        cc_fs::test_runtime(async {
            let dmi = dmi_of(&[
                ("chassis_type", "3"),
                ("sys_vendor", "Micro-Star International Co., Ltd."),
                ("product_name", "MS-7E51"),
                ("board_name", "MAG X870 TOMAHAWK WIFI (MS-7E51)"),
            ])
            .await;
            assert!(dmi.is_portable.not());
            assert_eq!(dmi.machine_name(), Some("MAG X870 TOMAHAWK WIFI (MS-7E51)"));
        });
    }

    /// Goal: a laptop is named by its product, since its board name is an internal code.
    /// Method: a Dell notebook, then a Lenovo one, which keeps its name in the product version.
    #[test]
    fn a_laptop_is_named_by_its_product() {
        cc_fs::test_runtime(async {
            let dmi = dmi_of(&[
                ("chassis_type", "10"),
                ("sys_vendor", "Dell Inc."),
                ("product_name", "XPS 13 9310"),
                ("product_version", ""),
                ("board_name", "0MRT12"),
            ])
            .await;
            assert!(dmi.is_portable);
            assert_eq!(dmi.machine_name(), Some("XPS 13 9310"));

            let dmi = dmi_of(&[
                ("chassis_type", "10"),
                ("sys_vendor", "LENOVO"),
                ("product_name", "20XWCTO1WW"),
                ("product_version", "ThinkPad X1 Carbon Gen 9"),
                ("board_name", "20XWCTO1WW"),
            ])
            .await;
            assert_eq!(dmi.machine_name(), Some("ThinkPad X1 Carbon Gen 9"));
        });
    }

    /// Goal: a field the firmware never filled in is not a name, and the next source is used.
    /// Method: a laptop with a placeholder product, a Lenovo with a placeholder version, and a
    /// desktop with nothing usable at all.
    #[test]
    fn a_placeholder_is_not_a_name() {
        cc_fs::test_runtime(async {
            let dmi = dmi_of(&[
                ("chassis_type", "9"),
                ("sys_vendor", "Acme"),
                ("product_name", "To Be Filled By O.E.M."),
                ("board_name", "NL5xNU"),
            ])
            .await;
            assert_eq!(dmi.system_product, None);
            assert_eq!(dmi.machine_name(), Some("NL5xNU"));

            let dmi = dmi_of(&[
                ("chassis_type", "10"),
                ("sys_vendor", "LENOVO"),
                ("product_name", "82JU"),
                ("product_version", "INVALID"),
            ])
            .await;
            assert_eq!(dmi.machine_name(), Some("82JU"));

            let dmi = dmi_of(&[
                ("chassis_type", "3"),
                ("product_name", "System Product Name"),
                ("board_name", "Default string"),
            ])
            .await;
            assert_eq!(dmi.machine_name(), None);
        });
    }

    /// Goal: a machine without a DMI table, as most ARM boards are, has no name and no details.
    /// Method: an empty DMI directory, and one whose chassis type is not a number.
    #[test]
    fn a_machine_without_dmi_has_nothing_to_say() {
        cc_fs::test_runtime(async {
            let dmi = dmi_of(&[]).await;
            assert_eq!(dmi, DmiInfo::default());
            assert_eq!(dmi.machine_name(), None);
            assert_eq!(dmi.details().count(), 0);

            let dmi = dmi_of(&[("chassis_type", "unknown")]).await;
            assert_eq!(dmi, DmiInfo::default());
        });
    }

    /// Goal: the details are the filled-in fields in a fixed order, placeholders left out, and
    /// never a serial number, which only root may read.
    /// Method: a full DMI directory with a placeholder version and the serial files a real one
    /// has, then compare the whole list.
    #[test]
    fn details_list_the_filled_in_fields_in_order() {
        cc_fs::test_runtime(async {
            let dmi = dmi_of(&[
                ("chassis_type", "3"),
                ("sys_vendor", "Micro-Star International Co., Ltd."),
                ("product_name", "MS-7E51"),
                ("product_version", "1.0"),
                ("product_serial", "SECRET-1"),
                ("board_vendor", "Micro-Star International Co., Ltd."),
                ("board_name", "MAG X870 TOMAHAWK WIFI (MS-7E51)"),
                ("board_version", "Default string"),
                ("board_serial", "SECRET-2"),
                ("bios_version", "1.A67"),
                ("bios_date", "07/02/2026"),
            ])
            .await;

            let details: Vec<(DeviceDetailKey, String)> = dmi
                .details()
                .map(|detail| (detail.key, detail.value))
                .collect();

            let vendor = "Micro-Star International Co., Ltd.".to_owned();
            assert_eq!(
                details,
                vec![
                    (DeviceDetailKey::SystemVendor, vendor.clone()),
                    (DeviceDetailKey::SystemProduct, "MS-7E51".to_owned()),
                    (DeviceDetailKey::SystemVersion, "1.0".to_owned()),
                    (DeviceDetailKey::BoardVendor, vendor),
                    (
                        DeviceDetailKey::BoardName,
                        "MAG X870 TOMAHAWK WIFI (MS-7E51)".to_owned()
                    ),
                    (DeviceDetailKey::BiosVersion, "1.A67".to_owned()),
                    (DeviceDetailKey::BiosDate, "07/02/2026".to_owned()),
                ]
            );
        });
    }

    /// Goal: only a device under the platform bus counts as the board's own.
    /// Method: real paths of a Super-I/O chip, a WMI sensor, a PCI device and a virtual one.
    #[test]
    fn only_a_platform_bus_path_is_a_platform_device() {
        assert!(is_platform_device("/sys/devices/platform/nct6687.2592"));
        assert!(is_platform_device(
            "/sys/devices/platform/PNP0C14:03/wmi_bus/wmi_bus-PNP0C14:03/466747A0"
        ));
        assert!(is_platform_device("/sys/devices/pci0000:00/0000:00:18.3").not());
        assert!(is_platform_device("/sys/devices/virtual/thermal/thermal_zone0").not());
        assert!(is_platform_device("").not());
    }

    /// Goal: two sensors on one board stay distinguishable.
    /// Method: the same machine name with two driver names.
    #[test]
    fn a_board_model_carries_the_driver_name() {
        let board = "ROG STRIX X670E-E GAMING WIFI";
        assert_eq!(
            board_model(board, "nct6799"),
            "ROG STRIX X670E-E GAMING WIFI (nct6799)"
        );
        assert_ne!(board_model(board, "nct6799"), board_model(board, "asusec"));
    }

    /// Goal: a board code in parentheses is dropped, and nothing else is.
    /// Method: an MSI board name, then names with a parenthetical that is not a trailing code.
    #[test]
    fn a_board_model_drops_a_trailing_board_code() {
        assert_eq!(
            board_model("MAG X870 TOMAHAWK WIFI (MS-7E51)", "nct6687"),
            "MAG X870 TOMAHAWK WIFI (nct6687)"
        );
        assert_eq!(
            without_board_code("B650 (rev 1.0) AORUS"),
            "B650 (rev 1.0) AORUS"
        );
        assert_eq!(without_board_code("(MS-7E51)"), "(MS-7E51)");
        assert_eq!(without_board_code("X570 Taichi"), "X570 Taichi");
    }
}
