// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::pci_ids;
use crate::cc_fs;
use crate::device::{DeviceDetail, DeviceDetailKey, UID};
use crate::repositories::hwmon::hwmon_repo::HwmonDriverInfo;
use crate::repositories::hwmon::identity::{IdentityReader, Stalled};
use crate::rt;
use glob::{glob, GlobResult};
use log::{debug, info, warn};
use regex::Regex;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use std::path::{Path, PathBuf};

thread_local! {
    static UEVENT_CACHE: RefCell<HashMap<PathBuf, HashMap<String, String>>> =
        RefCell::new(HashMap::new());
}

// controllable fans:
const GLOB_PWM_PATH: &str = "/sys/class/hwmon/hwmon*/pwm*";
// temps:
const GLOB_TEMP_PATH: &str = "/sys/class/hwmon/hwmon*/temp*_input";
// rpm-read-only fans:
const GLOB_FAN_PATH: &str = "/sys/class/hwmon/hwmon*/fan*_input";
// CentOS has an intermediate /device directory:
const GLOB_PWM_PATH_CENTOS: &str = "/sys/class/hwmon/hwmon*/device/pwm*";
const GLOB_TEMP_PATH_CENTOS: &str = "/sys/class/hwmon/hwmon*/device/temp*_input";
const GLOB_FAN_PATH_CENTOS: &str = "/sys/class/hwmon/hwmon*/device/fan*_input";
/// PCI slot of AMD node 0's northbridge / data fabric function, per `k10temp.c`.
const AMD_NODE0_PCI_SLOT: u8 = 0x18;
/// A PCI slot is five bits wide, so 0x18 through 0x1f bounds the nodes it can hold.
const AMD_MAX_NODES: u8 = 8;
const PATTERN_PWN_PATH_NUMBER: &str = r".*/pwm\d+$";
const PATTERN_HWMON_PATH_NUMBER: &str = r"/(?P<hwmon>hwmon)(?P<number>\d+)";
// const NODE_PATH: &str = "/sys/devices/system/node"; // NOT USED until hwmon driver fixed
// these are devices that are handled by other repos (liqiuidctl/gpu) and need not be duplicated
pub const HWMON_DEVICE_NAME_BLACKLIST: [&str; 1] = [
    "amdgpu", // GPU Repo handles this
];
// The hardware report names the GPU repository as this list's reason, which is
// only true while the GPU repository is the only thing in it.
const _: () = assert!(HWMON_DEVICE_NAME_BLACKLIST.len() == 1);
const LAPTOP_DEVICE_NAMES: [&str; 3] = ["thinkpad", "asus-nb-wmi", "asus_fan"];
pub const DEVICE_NAME_THINK_PAD: &str = "thinkpad";
pub const DEVICE_NAME_APPLE_SMC: &str = "applesmc";
/// The hwmon name. `macsmc-hwmon`, with a hyphen, is only the platform driver's name.
pub const DEVICE_NAME_MAC_SMC: &str = "macsmc_hwmon";
/// The temperature sensors on memory modules: the DDR5 SPD hub and the DDR4 JC-42.4 sensor.
const DIMM_DEVICE_NAMES: [&str; 2] = ["spd5118", "jc42"];
/// The highest 7-bit i2c address.
const I2C_ADDRESS_MAX: u16 = 0x7f;
/// How a `HID_ID` starts for a USB device: the bus type, `BUS_USB` in `linux/input.h`.
const HID_ID_BUS_USB: &str = "0003:";
/// The subsystems whose devices are a part of the PCI device above them, not a device attached
/// to it: a network card's PHY, a wireless card's radio, and an `NVMe` drive's controller, which
/// is the drive.
const PCI_PART_SUBSYSTEMS: [&str; 3] = ["mdio_bus", "ieee80211", "nvme"];
/// How far above such a device its PCI device can sit: a PHY is three levels down, in
/// `<pci device>/mdio_bus/<bus>/<phy>`.
const PCI_PART_ANCESTORS_MAX: usize = 4;
/// The subsystem of a PCI device itself.
const PCI_SUBSYSTEM: &str = "pci";

struct GlobPaths {
    pwm: String,
    pwm_centos: String,
    temp: String,
    temp_centos: String,
    fan: String,
    fan_centos: String,
}

impl Default for GlobPaths {
    fn default() -> Self {
        Self {
            pwm: GLOB_PWM_PATH.to_string(),
            pwm_centos: GLOB_PWM_PATH_CENTOS.to_string(),
            temp: GLOB_TEMP_PATH.to_string(),
            temp_centos: GLOB_TEMP_PATH_CENTOS.to_string(),
            fan: GLOB_FAN_PATH.to_string(),
            fan_centos: GLOB_FAN_PATH_CENTOS.to_string(),
        }
    }
}

/// Get distinct sorted hwmon paths that have either fan controls or temps.
/// We additionally need to check for `CentOS` style paths.
pub fn find_all_hwmon_device_paths() -> Vec<PathBuf> {
    find_all_hwmon_device_paths_inner(&GlobPaths::default())
}

/// Note: checking for both path types works because we are specifically looking for pwm and
/// temp files. Just checking base paths would not work due to the same "device" directory.
fn find_all_hwmon_device_paths_inner(glob_paths: &GlobPaths) -> Vec<PathBuf> {
    let pwm_glob_results = glob(&glob_paths.pwm)
        .unwrap()
        .chain(glob(&glob_paths.pwm_centos).unwrap())
        .collect::<Vec<GlobResult>>();
    let regex_pwm_path = Regex::new(PATTERN_PWN_PATH_NUMBER).unwrap();
    let mut base_paths = pwm_glob_results
        .into_iter()
        .filter_map(Result::ok)
        .filter(|path| path.is_absolute())
        // search for only pwm\d+ files (no _mode, _enable, etc):
        .filter(|path| regex_pwm_path.is_match(path.to_str().expect("Path should be UTF-8")))
        .map(|path| path.parent().unwrap().to_path_buf())
        .collect::<Vec<PathBuf>>();
    let temp_glob_results = glob(&glob_paths.temp)
        .unwrap()
        .chain(glob(&glob_paths.temp_centos).unwrap())
        .collect::<Vec<GlobResult>>();
    let fan_glob_results = glob(&glob_paths.fan)
        .unwrap()
        .chain(glob(&glob_paths.fan_centos).unwrap())
        .collect::<Vec<GlobResult>>();
    base_paths.append(&mut convert_glob_results_to_valid_paths(temp_glob_results));
    base_paths.append(&mut convert_glob_results_to_valid_paths(fan_glob_results));
    deduplicate_and_sort_paths(base_paths)
}

fn convert_glob_results_to_valid_paths(glob_results: Vec<GlobResult>) -> Vec<PathBuf> {
    glob_results
        .into_iter()
        .filter_map(Result::ok)
        .filter(|path| path.is_absolute())
        .map(|path| path.parent().unwrap().to_path_buf())
        .collect()
}

fn deduplicate_and_sort_paths(base_paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut sorted_path_list = base_paths
        .into_iter()
        .collect::<HashSet<PathBuf>>()
        .into_iter()
        .collect::<Vec<PathBuf>>();
    sorted_path_list.sort();
    sorted_path_list
}

/// Returns the found device "name" or if not found, the hwmon number
pub async fn get_device_name(base_path: &Path, reader: &IdentityReader) -> Result<String, Stalled> {
    if let Some(contents) = reader.text(&base_path.join("name")).await? {
        Ok(contents.trim().to_string())
    } else {
        // hwmon\d+ should always exist in the path (from previous search)
        let captures = Regex::new(PATTERN_HWMON_PATH_NUMBER)
            .unwrap()
            .captures(base_path.to_str().unwrap())
            .unwrap();
        let hwmon_number = captures.name("number").unwrap().as_str().to_string();
        let hwmon_name = format!("Hwmon#{hwmon_number}");
        info!(
            "Hwmon driver at location: {} has no name set, using default: {}",
            base_path.display(),
            hwmon_name
        );
        Ok(hwmon_name)
    }
}

/// Some drivers like thinkpad should have an automatic fallback for safety reasons.
pub fn device_needs_pwm_fallback(device_name: &str) -> bool {
    LAPTOP_DEVICE_NAMES.contains(&device_name)
}

/// Returns the device model name if it exists.
/// This is common for some hardware, like hard drives, and helps differentiate similar devices.
pub async fn get_device_model_name(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let model = reader.text(&device_path(base_path).join("model")).await?;
    Ok(model.map(|model| model.trim().to_string()))
}

/// Gets the real device path under /sys. It contains additional sysfs files
/// outside of hardware monitoring. All `HWMon` devices should have this path.
///
/// NOT stable across boots: SCSI/SAS/SATA disks embed probe-order `hostN` / `ataN`, and i2c
/// clients embed the registration-order bus number `i2c-N`.
/// Note: Some 'Virtual' `HWMon` drivers do not have `device` paths, but the `base_path`
/// is the same as the `device` path of normal drivers (/hwmon/hwmon* not in it).
pub fn get_static_device_path_str(base_path: &Path) -> Option<String> {
    get_canonical_path_str(&device_path(base_path)).or_else(|| {
        // for Virtual HWMon drivers with no `device` path:
        get_canonical_path_str(base_path)
            .filter(|path| path.contains("devices") && path.contains("hwmon").not())
    })
}

/// Returns the sysfs device path for a given `base_path`.
///
/// If the `base_path` already ends with "device", it is assumed to be a `CentOS` style path
/// and is returned as is. Otherwise, the "device" component is appended to the `base_path`.
///
/// # Examples
///
/// * For a `CentOS` style path, `device_path("/sys/class/hwmon/hwmon0/device")` would return
///   `"/sys/class/hwmon/hwmon0/device"`.
/// * For a standard Linux style path, `device_path("/sys/class/hwmon/hwmon0")` would return
///   `"/sys/class/hwmon/hwmon0/device"`.
pub fn device_path(base_path: &Path) -> PathBuf {
    // CentOS style path:
    if base_path.ends_with("device") {
        base_path.to_path_buf()
    } else {
        base_path.join("device")
    }
}

fn get_canonical_path_str(path: &Path) -> Option<String> {
    cc_fs::canonicalize(path)
        .inspect_err(|err| warn!("Error getting device path from {}, {err}", path.display()))
        .ok()
        .and_then(|path| path.to_str().map(ToOwned::to_owned))
}

/// Creates a unique identifier for a device.
/// The preferred order of identifiers is:
///
/// 1. device serial number
/// 2. SCSI wwid (`sd` disks only)
/// 3. i2c adapter and client (i2c clients only)
/// 4. realpath under /sys
/// 5. PCI ID
/// 6. device name
///
/// The purpose of this is to ensure that we have unique IDs for device settings that persist
/// across boots and hardware changes if possible.
///
/// The wwid and i2c rungs sit below the serial so a device that already resolves by serial is
/// not re-keyed for no gain. Uniqueness is handled separately by `Device::assign_unique`.
pub async fn get_device_unique_id(
    base_path: &Path,
    device_name: &str,
    reader: &IdentityReader,
) -> Result<UID, Stalled> {
    if let Some(serial) = get_device_serial_number(base_path, reader).await? {
        return Ok(serial);
    }
    if let Some(wwid) = get_scsi_device_wwid(base_path, reader).await? {
        return Ok(wwid);
    }
    if let Some(i2c_client) = get_i2c_client_id(base_path, reader).await? {
        return Ok(i2c_client);
    }
    get_location_based_id(base_path, device_name, reader).await
}

/// What `get_device_unique_id` returned before the `wwid` and i2c rungs, so the migration can
/// find what an older release wrote. Identical to the current chain for any device with a serial.
pub async fn get_legacy_device_unique_id(
    base_path: &Path,
    device_name: &str,
    reader: &IdentityReader,
) -> Result<UID, Stalled> {
    if let Some(serial) = get_device_serial_number(base_path, reader).await? {
        return Ok(serial);
    }
    get_location_based_id(base_path, device_name, reader).await
}

/// Location-derived tail shared by both chains so they cannot drift.
async fn get_location_based_id(
    base_path: &Path,
    device_name: &str,
    reader: &IdentityReader,
) -> Result<UID, Stalled> {
    if let Some(device_path) = get_static_device_path_str(base_path) {
        return Ok(device_path);
    }
    let uevent = get_device_uevent_details(base_path, reader).await?;
    match uevent.get("PCI_ID") {
        Some(vendor_and_model_id) => Ok(vendor_and_model_id.to_owned()),
        None => Ok(device_name.to_owned()),
    }
}

/// Returns an i2c client's identity as its adapter's parent, the adapter's own name and the
/// client's address or firmware name, none of which move across boots. The canonical path carries
/// the kernel-assigned bus number (`.../i2c-15/15-0050`), and that number follows adapter
/// registration order, so on a machine whose GPU drivers register DDC and AUX adapters the `SMBus`
/// adapter and every client on it are re-keyed between boots.
///
/// The adapter's own name is part of the identifier because one controller registers several
/// ports (`SMBus PIIX4 adapter port 0 at 0b00`, `port 2 at 0b00`, `port 1 at 0b20`) under a
/// single PCI function, and the same client address can appear on more than one of them.
///
/// Deliberately absent from `get_legacy_device_unique_id`, so `migrate_legacy_device_uid`
/// carries an affected device's saved settings onto this identity exactly once.
pub async fn get_i2c_client_id(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let Some(location) = i2c_client_location(base_path) else {
        return Ok(None);
    };
    let Some(name) = reader.text(&location.adapter.join("name")).await? else {
        return Ok(None);
    };
    let Some(adapter_name) = normalize_sysfs_identifier(&name) else {
        return Ok(None);
    };
    debug_assert!(location.controller.is_empty().not());
    debug_assert!(adapter_name.is_empty().not());
    Ok(Some(format!(
        "{}/{adapter_name}/{}",
        location.controller, location.client
    )))
}

/// Where an i2c client sits, from its canonical path alone.
struct I2cClientLocation {
    adapter: PathBuf,
    controller: String,
    client: String,
}

fn i2c_client_location(base_path: &Path) -> Option<I2cClientLocation> {
    // Quiet on failure: the location fallback already reports a device with no `device` link.
    let device = cc_fs::canonicalize(device_path(base_path)).ok()?;
    let adapter = device.parent()?;
    let bus = i2c_bus_number(adapter)?;
    let controller = adapter.parent()?;
    // A nested adapter (mux, bridge) keeps an outer bus number in its parent path and in its
    // own name, so it would only trade one unstable identity for another.
    if controller
        .ancestors()
        .any(|ancestor| i2c_bus_number(ancestor).is_some())
    {
        return None;
    }
    let client = device.file_name()?.to_str()?;
    // A firmware-enumerated client is named for its node (`i2c-ITE8853:00`), not its bus.
    let client = client
        .strip_prefix(bus)
        .and_then(|address| address.strip_prefix('-'))
        .unwrap_or(client);
    if client.is_empty() {
        return None;
    }
    Some(I2cClientLocation {
        adapter: adapter.to_path_buf(),
        controller: controller.to_str()?.to_owned(),
        client: client.to_owned(),
    })
}

/// The bus number of an `i2c-N` adapter directory.
fn i2c_bus_number(adapter: &Path) -> Option<&str> {
    let bus = adapter.file_name()?.to_str()?.strip_prefix("i2c-")?;
    if bus.is_empty() {
        return None;
    }
    bus.bytes().all(|byte| byte.is_ascii_digit()).then_some(bus)
}

/// Gives every memory module's temperature sensor a display name. Runs after the UIDs are
/// resolved, so the saved settings of a renamed device stay attached to it.
pub fn name_dimm_devices(hwmon_drivers: &mut [HwmonDriverInfo]) {
    for driver in hwmon_drivers {
        if let Some(name) = dimm_display_name(&driver.name, &driver.path) {
            driver.name = name;
        }
    }
}

/// The display name of a memory module's temperature sensor, `DIMM 0x51`. These drivers report
/// no label, so every module would otherwise show under the bare driver name. The i2c address
/// is what tells them apart: it is fixed by the slot, where the bus number is not.
fn dimm_display_name(device_name: &str, base_path: &Path) -> Option<String> {
    if DIMM_DEVICE_NAMES.contains(&device_name).not() {
        return None;
    }
    let location = i2c_client_location(base_path)?;
    // A firmware-named client carries no address and fails to parse here.
    let address = u16::from_str_radix(&location.client, 16).ok()?;
    if address > I2C_ADDRESS_MAX {
        return None;
    }
    Some(format!("DIMM 0x{address:02x}"))
}

/// Returns the SCSI `wwid`, which only a `scsi_device` exposes, so this doubles as the test
/// for whether the device is an `sd` disk. Behind a USB bridge it identifies the BRIDGE, which
/// is why `assign_unique` stays load bearing.
pub async fn get_scsi_device_wwid(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let raw = reader.text(&device_path(base_path).join("wwid")).await?;
    Ok(raw.and_then(|raw| normalize_sysfs_identifier(&raw)))
}

const VPD_PAGE_UNIT_SERIAL: u8 = 0x80;
/// Peripheral type, page code, then a 2 byte length.
const VPD_HEADER_LEN: usize = 4;

/// The drive serial from VPD page 0x80, used only as a collision tiebreaker. Must NOT be folded
/// into `get_device_serial_number`: that feeds the legacy chain, so the migration would see no
/// change and skip these drives.
pub async fn get_scsi_vpd_serial(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let page = reader
        .bytes(&device_path(base_path).join("vpd_pg80"))
        .await?;
    Ok(page.and_then(|page| parse_vpd_unit_serial(&page)))
}

/// Split out from the read so the byte handling is testable. The field is padded with spaces
/// on some drives and NULs on others, so both are trimmed.
fn parse_vpd_unit_serial(page: &[u8]) -> Option<String> {
    if page.len() < VPD_HEADER_LEN {
        return None;
    }
    if page[1] != VPD_PAGE_UNIT_SERIAL {
        return None;
    }
    let declared_len = usize::from(u16::from_be_bytes([page[2], page[3]]));
    let end = declared_len
        .checked_add(VPD_HEADER_LEN)
        .map_or(page.len(), |end| end.min(page.len()));
    let serial = std::str::from_utf8(page.get(VPD_HEADER_LEN..end)?).ok()?;
    let serial = serial.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if serial.is_empty() {
        return None;
    }
    Some(serial.to_owned())
}

/// The kernel escapes non-printables in `wwid`, so a trailing NUL run arrives as the literal
/// text `\0`. Interior padding is kept: it belongs to the T10 designator layout.
fn normalize_sysfs_identifier(raw: &str) -> Option<String> {
    let mut identifier = raw.trim();
    while let Some(stripped) = identifier.strip_suffix("\\0") {
        identifier = stripped.trim_end();
    }
    if identifier.is_empty() {
        return None;
    }
    Some(identifier.to_owned())
}

/// Returns the device serial number if found.
pub async fn get_device_serial_number(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    if let Some(serial) = reader.text(&device_path(base_path).join("serial")).await? {
        return Ok(Some(serial.trim().to_string()));
    }
    // usb hid serial numbers are here:
    let device_details = get_device_uevent_details(base_path, reader).await?;
    Ok(device_details.get("HID_UNIQ").map(ToString::to_string))
}

/// Checks if there are duplicate device names but different device paths,
/// and adjust them as necessary. i.e. nvme drivers.
///
/// Runs once the devices are accepted, for their display names only, so a stalled read keeps a
/// device's own name rather than skipping it.
pub async fn handle_duplicate_device_names(
    hwmon_drivers: &mut [HwmonDriverInfo],
    reader: &IdentityReader,
) {
    let mut duplicate_name_count_map = HashMap::new();
    for (sd_index, starting_driver) in hwmon_drivers.iter().enumerate() {
        let mut count = 0;
        for (other_index, other_driver) in hwmon_drivers.iter().enumerate() {
            if sd_index == other_index || starting_driver.name == other_driver.name {
                count += 1;
            }
        }
        duplicate_name_count_map.insert(sd_index, count);
    }
    for (driver_index, count) in duplicate_name_count_map {
        if count > 1 {
            if let Some(driver) = hwmon_drivers.get_mut(driver_index) {
                if let Ok(alternate_name) = get_alternative_device_name(driver, reader).await {
                    driver.name = alternate_name;
                }
            }
        }
    }
}

/// Searches for the best alternative name to use in case of a duplicate device name
async fn get_alternative_device_name(
    driver: &HwmonDriverInfo,
    reader: &IdentityReader,
) -> Result<String, Stalled> {
    let device_details = get_device_uevent_details(&driver.path, reader).await?;
    let name = if let Some(dev_name) = device_details.get("DEVNAME") {
        dev_name.clone()
    } else if let Some(minor_num) = device_details.get("MINOR") {
        format!("{}{}", driver.name, minor_num)
    } else if let Some(model) = driver.model.clone() {
        model
    } else {
        driver.name.clone()
    };
    Ok(name)
}

/// Gets the device's **PCI and SUBSYSTEM PCI** vendor and model names
pub async fn get_device_pci_names(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<PciDeviceNames>, Stalled> {
    let uevents = get_device_uevent_details(base_path, reader).await?;
    let Some(ids) = pci_ids_for(&uevents) else {
        return Ok(None);
    };
    Ok(lookup_pci_names(ids).await)
}

/// The **PCI and SUBSYSTEM PCI** names of the PCI device a device is a part of, for a device
/// that is not a PCI device itself, such as the PHY of a network card.
///
/// Only the subsystems in `PCI_PART_SUBSYSTEMS` qualify. Most children of a PCI device are
/// devices of their own, as a DIMM behind the `SMBus` controller or a drive behind the SATA
/// controller, and the controller's name would be wrong for them.
///
/// `device` is the canonical device path, as `get_static_device_path_str` gives it.
pub async fn get_parent_pci_names(
    device: &Path,
    reader: &IdentityReader,
) -> Result<Option<PciDeviceNames>, Stalled> {
    let Some(ids) = find_parent_pci_ids(device, reader).await? else {
        return Ok(None);
    };
    Ok(lookup_pci_names(ids).await)
}

async fn find_parent_pci_ids(
    device: &Path,
    reader: &IdentityReader,
) -> Result<Option<PciIds>, Stalled> {
    if is_part_of_pci_device(device).not() {
        return Ok(None);
    }
    for ancestor in device.ancestors().skip(1).take(PCI_PART_ANCESTORS_MAX) {
        // The radio of a USB adapter is a part of that adapter, not of the PCI USB controller
        // further up.
        if is_on_another_bus(ancestor) {
            return Ok(None);
        }
        // Not every directory on the way up is a device: `mdio_bus/` has no `uevent`.
        let Some(content) = reader.text(&ancestor.join("uevent")).await? else {
            continue;
        };
        if let Some(ids) = pci_ids_for(&parse_uevent(&content)) {
            return Ok(Some(ids));
        }
    }
    Ok(None)
}

/// Whether the device's subsystem is one whose devices are a part of the PCI device above.
fn is_part_of_pci_device(device: &Path) -> bool {
    subsystem_name(device).is_some_and(|name| PCI_PART_SUBSYSTEMS.contains(&name.as_str()))
}

/// Whether a directory above a part is a device that is neither a PCI device nor one of its
/// parts, as a USB device is. A directory that is no device, as `mdio_bus/`, is not.
fn is_on_another_bus(ancestor: &Path) -> bool {
    let Some(name) = subsystem_name(ancestor) else {
        return false;
    };
    if name == PCI_SUBSYSTEM {
        return false;
    }
    PCI_PART_SUBSYSTEMS.contains(&name.as_str()).not()
}

/// The bus or class a device belongs to, from its `subsystem` link.
fn subsystem_name(device: &Path) -> Option<String> {
    let subsystem = cc_fs::read_link(device.join("subsystem")).ok()?;
    Some(subsystem.file_name()?.to_str()?.to_owned())
}

/// The PCI ID database's names for a vendor, device, subsystem vendor and subsystem device id.
pub async fn lookup_pci_names(ids: PciIds) -> Option<PciDeviceNames> {
    // A streaming scan of a 1.3 MB file on disk, so it runs on the blocking pool.
    let lookup =
        rt::spawn_blocking(move || pci_ids::lookup_device(ids.0, ids.1, ids.2, ids.3)).await;
    let info = match lookup {
        Ok(Ok(info)) => info,
        Ok(Err(err)) => {
            debug!(
                "Could not read PCI ID database: {err}, device name information will be limited"
            );
            return None;
        }
        Err(err) => {
            debug!("PCI ID lookup failed: {err}, device name information will be limited");
            return None;
        }
    };
    Some(pci_names_from(info))
}

/// The vendor, device, subsystem vendor and subsystem device ids of a PCI device.
pub type PciIds = (u16, u16, u16, u16);

/// The ids from a PCI device's `uevent`.
fn pci_ids_for(uevents: &HashMap<String, String>) -> Option<PciIds> {
    let (vendor_id, model_id) = uevents.get("PCI_ID")?.split_once(':')?;
    let (subsys_vendor_id, subsys_model_id) = uevents.get("PCI_SUBSYS_ID")?.split_once(':')?;
    Some((
        parse_hex_str_to_u16(vendor_id)?,
        parse_hex_str_to_u16(model_id)?,
        parse_hex_str_to_u16(subsys_vendor_id)?,
        parse_hex_str_to_u16(subsys_model_id)?,
    ))
}

fn pci_names_from(info: pci_ids::PciIdLookup) -> PciDeviceNames {
    let pci_device_names = PciDeviceNames {
        vendor_name: info.vendor_name,
        device_name: info.device_name,
        subvendor_name: info.subvendor_name,
        subdevice_name: info.subdevice_name,
    };
    debug!("Found PCI Device Names: {pci_device_names:?}");
    pci_device_names
}

fn parse_hex_str_to_u16(value: &str) -> Option<u16> {
    u16::from_str_radix(value, 16).ok()
}

/// The instance id of a platform device, i.e. `1` for `/sys/devices/platform/coretemp.1`.
///
/// Drivers that own one platform device per CPU package derive this id from the CPU topology
/// rather than from probe order, so unlike the `hwmonN` index it is stable across boots.
pub fn get_platform_device_id(base_path: &Path) -> Option<u8> {
    parse_platform_device_id(&get_static_device_path_str(base_path)?)
}

/// How many platform devices a driver owns, i.e. `coretemp.0` through `coretemp.N`.
///
/// Current kernels create a `coretemp` platform device for every package zone when the driver
/// loads, and keep it while the zone's CPUs are offline. Only the hwmon device under it follows
/// CPU hotplug, so this counts the zones that exist rather than the ones with an online CPU.
pub fn count_platform_devices(driver_name: &str) -> usize {
    let pattern = format!("/sys/devices/platform/{driver_name}.*");
    glob(&pattern).map_or(0, |paths| paths.filter_map(Result::ok).count())
}

/// Only a direct child of the platform bus has an instance id we can read. A PCI address ends in
/// a function number that would otherwise parse as one, so the prefix check is load bearing.
fn parse_platform_device_id(device_path: &str) -> Option<u8> {
    let device_name = device_path.strip_prefix("/sys/devices/platform/")?;
    if device_name.contains('/') {
        return None;
    }
    let (_, instance_id) = device_name.rsplit_once('.')?;
    instance_id.parse().ok()
}

/// The AMD node whose northbridge or data fabric function this PCI device is: node N sits at PCI
/// slot `AMD_NODE0_PCI_SLOT + N`. This is the kernel's own derivation, `amd_pci_dev_to_node_id()`
/// in `k10temp.c`, and the slot is fixed by the hardware rather than by probe order.
pub fn get_amd_node_id(base_path: &Path) -> Option<u8> {
    parse_amd_node_id(&get_static_device_path_str(base_path)?)
}

/// A PCI address is `<domain>:<bus>:<slot>.<function>`, i.e. `0000:00:18.3` for node 0. Requiring
/// all three colon-separated fields keeps a platform device name from parsing as an address.
fn parse_amd_node_id(device_path: &str) -> Option<u8> {
    let device_name = device_path.rsplit('/').next()?;
    let (pci_address, _function) = device_name.rsplit_once('.')?;
    let mut address_fields = pci_address.split(':');
    let (_domain, _bus, slot) = (
        address_fields.next()?,
        address_fields.next()?,
        address_fields.next()?,
    );
    if address_fields.next().is_some() {
        return None;
    }
    let node_id = u8::from_str_radix(slot, 16)
        .ok()?
        .checked_sub(AMD_NODE0_PCI_SLOT)?;
    // A PCI slot is five bits, so 0x18..=0x1f is the whole range a node can occupy.
    (node_id < AMD_MAX_NODES).then_some(node_id)
}

pub async fn get_pci_slot_name(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    uevent_value(base_path, "PCI_SLOT_NAME", reader).await
}

/// The kernel driver bound to the device. Resolved from the `driver` link, which names the same
/// driver `uevent` would as `DRIVER`, so no attribute is read.
pub fn get_device_driver_name(base_path: &Path) -> Option<String> {
    let target = cc_fs::read_link(device_path(base_path).join("driver"))
        .or_else(|_| cc_fs::read_link(base_path.join("driver")))
        .ok()?;
    let driver = target.file_name()?.to_str()?;
    if driver.is_empty() {
        return None;
    }
    Some(driver.to_owned())
}

pub async fn get_device_mod_alias(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    uevent_value(base_path, "MODALIAS", reader).await
}

pub async fn get_device_hid_phys(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    uevent_value(base_path, "HID_PHYS", reader).await
}

/// What a HID device reports of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidNames {
    /// Only a USB device has one apart from its product name.
    pub manufacturer: Option<String>,
    /// Such as `OCTO`.
    pub product: Option<String>,
}

/// The names a HID device reports, or None for a device that is not one.
///
/// A USB device's HID name leads with its manufacturer string, which is long and often noisy, so
/// the USB device's own `product` string is preferred. On the other buses, Bluetooth among them,
/// the HID name is the product alone.
///
/// `device` is the canonical device path, as `get_static_device_path_str` gives it, or None
/// where it does not resolve.
pub async fn get_hid_names(
    base_path: &Path,
    device: Option<&Path>,
    reader: &IdentityReader,
) -> Result<Option<HidNames>, Stalled> {
    let uevents = get_device_uevent_details(base_path, reader).await?;
    let Some(hid_name) = uevents.get("HID_NAME") else {
        return Ok(None);
    };
    let mut names = HidNames {
        manufacturer: None,
        product: None,
    };
    let is_usb = uevents
        .get("HID_ID")
        .is_some_and(|hid_id| hid_id.starts_with(HID_ID_BUS_USB));
    if is_usb {
        if let Some(usb_device) = device.and_then(hid_usb_device_path) {
            let manufacturer = reader.text(&usb_device.join("manufacturer")).await?;
            names.manufacturer = manufacturer.as_deref().and_then(non_blank);
            let product = reader.text(&usb_device.join("product")).await?;
            names.product = product.as_deref().and_then(non_blank);
        }
    }
    if names.product.is_none() {
        names.product = non_blank(hid_name);
    }
    Ok(Some(names))
}

/// The firmware revision a drive reports: `firmware_rev` for `NVMe`, `rev` for SCSI and SATA.
pub async fn get_device_firmware_version(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let device = device_path(base_path);
    for attribute in ["firmware_rev", "rev"] {
        let revision = reader.text(&device.join(attribute)).await?;
        if let Some(revision) = revision.as_deref().and_then(non_blank) {
            return Ok(Some(revision));
        }
    }
    Ok(None)
}

/// The USB device a HID device belongs to: its parent is the USB interface, and the interface's
/// parent is the device that holds the string descriptors.
fn hid_usb_device_path(hid_device: &Path) -> Option<&Path> {
    let usb_interface = hid_device.parent()?;
    usb_interface.parent()
}

fn non_blank(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_owned())
}

async fn uevent_value(
    base_path: &Path,
    key: &str,
    reader: &IdentityReader,
) -> Result<Option<String>, Stalled> {
    let details = get_device_uevent_details(base_path, reader).await?;
    Ok(details.get(key).map(ToOwned::to_owned))
}

/// A stall is not cached, so a later read gets to try again.
async fn get_device_uevent_details(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<HashMap<String, String>, Stalled> {
    let cached = UEVENT_CACHE.with(|cache| cache.borrow().get(base_path).cloned());
    if let Some(details) = cached {
        return Ok(details);
    }
    let mut uevent_content = reader.text(&device_path(base_path).join("uevent")).await?;
    if uevent_content.is_none() {
        // If the `device_path` doesn't exist, try to read it from the `base_path`
        uevent_content = reader.text(&base_path.join("uevent")).await?;
    }
    let device_details = parse_uevent(uevent_content.as_deref().unwrap_or_default());
    UEVENT_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(base_path.to_path_buf(), device_details.clone());
    });
    Ok(device_details)
}

/// The `KEY=value` lines of a `uevent` file.
fn parse_uevent(content: &str) -> HashMap<String, String> {
    let mut details = HashMap::new();
    for line in content.lines() {
        if let Some((key, value)) = line.split_once('=') {
            details.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    details
}

// NOT USED UNTIL ABOVE BUG IS FIXED IN HWMON DRIVER:
// Returns the associated processor IDs.
// NOTE: This is only for AMD CPUs.
//
// The standard location of base_path/device/local_cpulist does
// not actually give the correct cpulist for multiple cpus. Seems like a kernel driver bug.
// Due to that issue, we use the "node" device, which is the only place found as of yet that
// actually gives the separate cpulist. There is currently no way to be 100% sure that the hwmon
// device lines up with which cpulist. (best guess for now, index == node)
// pub async fn get_processor_ids_from_node_cpulist(index: &usize) -> Result<Vec<u16>> {
//     let mut processor_ids = Vec::new();
//     let content = cc_fs::read_txt(
//         PathBuf::from(NODE_PATH).join(format!("node{}", index)).join("cpulist")
//     ).await?;
//     for line in content.lines() {
//         for id_range_raw in line.split(",") {
//             let id_range = id_range_raw.trim();
//             if id_range.contains("-") {
//                 if let Some((start_str, end_incl_str)) = id_range.split_once("-") {
//                     let start = start_str.parse()?;
//                     let end_incl = end_incl_str.parse()?;
//                     for id in start..=end_incl {
//                         processor_ids.push(id);
//                     }
//                 }
//             } else {
//                 processor_ids.push(id_range.parse()?);
//             }
//         }
//     }
//     processor_ids.sort_unstable();
//     Ok(processor_ids)
// }

#[allow(clippy::struct_field_names)]
#[derive(Debug, Default, Clone)]
pub struct PciDeviceNames {
    pub vendor_name: Option<String>,
    pub device_name: Option<String>,
    pub subvendor_name: Option<String>,
    pub subdevice_name: Option<String>,
}

impl PciDeviceNames {
    /// The names there are, as details, in a fixed order.
    pub fn details(&self) -> Vec<DeviceDetail> {
        let names = [
            (DeviceDetailKey::PciVendor, &self.vendor_name),
            (DeviceDetailKey::PciDevice, &self.device_name),
            (DeviceDetailKey::PciSubsystemVendor, &self.subvendor_name),
            (DeviceDetailKey::PciSubsystemDevice, &self.subdevice_name),
        ];
        names
            .into_iter()
            .filter_map(|(key, name)| {
                let value = name.clone()?;
                Some(DeviceDetail { key, value })
            })
            .collect()
    }
}

/// Tests
#[cfg(test)]
mod tests {
    use serial_test::serial;
    use std::path::Path;

    use super::*;
    use crate::device::{Device, DeviceType};
    use crate::repositories::hwmon::device_io::DeviceIo;

    /// Goal: the k10temp node id must come from the PCI slot, since that is what the kernel
    /// itself derives it from and it does not move with probe order. Method: the real device
    /// paths from a two-socket EPYC report, plus the shapes that must be rejected.
    #[test]
    fn amd_node_id_is_read_from_the_pci_slot() {
        // The two k10temp devices of a dual-socket EPYC, same domain and bus, slots 0x18 / 0x19.
        assert_eq!(
            parse_amd_node_id("/sys/devices/pci0000:00/0000:00:18.3"),
            Some(0)
        );
        assert_eq!(
            parse_amd_node_id("/sys/devices/pci0000:00/0000:00:19.3"),
            Some(1)
        );
        // A node's slot is what counts, not the domain it is reached through.
        assert_eq!(
            parse_amd_node_id("/sys/devices/pci0000:60/0000:60:1a.3"),
            Some(2)
        );
        // A platform device name must not parse as a PCI address.
        assert_eq!(parse_amd_node_id("/sys/devices/platform/coretemp.0"), None);
        assert_eq!(
            parse_amd_node_id("/sys/devices/platform/applesmc.768"),
            None
        );
        // Devices below node 0's slot are not nodes. An NVMe drive from the same report:
        assert_eq!(
            parse_amd_node_id("/sys/devices/pci0000:40/0000:40:01.2/0000:42:00.0"),
            None
        );
        // An address must have exactly the three fields a PCI address has, so that no other
        // colon-separated name can present its tail as a slot.
        assert_eq!(parse_amd_node_id("/sys/devices/weird/a:b:0000:18.3"), None);
        // Nor is anything past the five bits a PCI slot has to spend.
        assert_eq!(
            parse_amd_node_id("/sys/devices/pci0000:00/0000:00:20.3"),
            None
        );
        assert_eq!(
            parse_amd_node_id("/sys/devices/pci0000:00/0000:00:ff.3"),
            None
        );
        assert_eq!(parse_amd_node_id(""), None);
    }

    /// Goal: a coretemp zone number must be read from the platform device path, since that is
    /// the only stable tie between an hwmon device and a CPU package. Method: the real path
    /// shapes seen on multi-socket and single-socket machines, plus the shapes that must be
    /// rejected so a PCI function number is never mistaken for an instance id.
    #[test]
    fn platform_device_id_is_parsed_only_for_platform_devices() {
        assert_eq!(
            parse_platform_device_id("/sys/devices/platform/coretemp.0"),
            Some(0)
        );
        assert_eq!(
            parse_platform_device_id("/sys/devices/platform/coretemp.1"),
            Some(1)
        );
        // A PCI address ends in a function number that would parse as an instance id.
        assert_eq!(
            parse_platform_device_id("/sys/devices/pci0000:00/0000:00:18.3"),
            None
        );
        // Ids wider than a zone number belong to ISA addresses, not package instances.
        assert_eq!(
            parse_platform_device_id("/sys/devices/platform/applesmc.768"),
            None
        );
        assert_eq!(
            parse_platform_device_id("/sys/devices/platform/nct6687.2592"),
            None
        );
        // Nested platform devices are not package instances.
        assert_eq!(
            parse_platform_device_id("/sys/devices/platform/foo.0/bar.1"),
            None
        );
        // No instance suffix at all.
        assert_eq!(
            parse_platform_device_id("/sys/devices/platform/coretemp"),
            None
        );
        assert_eq!(parse_platform_device_id(""), None);
    }

    struct HwmonDeviceContext {
        /// Owns the fixture directory, which is removed when the context drops.
        _dir: tempfile::TempDir,
        test_dir: String,
        hwmon_path: PathBuf,
        hwmon_path_centos: PathBuf,
        glob_paths: GlobPaths,
    }

    async fn setup() -> HwmonDeviceContext {
        let dir = tempfile::tempdir().unwrap();
        // Identities are read through canonical paths, so `test_dir` must be canonical too.
        let test_dir = cc_fs::canonicalize(dir.path())
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let base_path_str = test_dir.clone() + "/hwmon/hwmon1/";
        let base_path_centos_str = test_dir.clone() + "/hwmon/hwmon2/device/";
        let hwmon_path = Path::new(&base_path_str).to_path_buf();
        let hwmon_path_centos = Path::new(&base_path_centos_str).to_path_buf();
        cc_fs::create_dir_all(&hwmon_path).await.unwrap();
        cc_fs::create_dir_all(&hwmon_path_centos).await.unwrap();
        let glob_pwm = hwmon_path
            .to_str()
            .unwrap()
            .to_owned()
            .replace("hwmon1", "hwmon*")
            + "pwm*";
        let glob_temp = hwmon_path
            .to_str()
            .unwrap()
            .to_owned()
            .replace("hwmon1", "hwmon*")
            + "temp*_input";
        let glob_fan = hwmon_path
            .to_str()
            .unwrap()
            .to_owned()
            .replace("hwmon1", "hwmon*")
            + "fan*_input";
        let glob_pwm_centos = hwmon_path_centos
            .to_str()
            .unwrap()
            .to_owned()
            .replace("hwmon2", "hwmon*")
            + "pwm*";
        let glob_temp_centos = hwmon_path_centos
            .to_str()
            .unwrap()
            .to_owned()
            .replace("hwmon2", "hwmon*")
            + "temp*_input";
        let glob_fan_centos = hwmon_path_centos
            .to_str()
            .unwrap()
            .to_owned()
            .replace("hwmon2", "hwmon*")
            + "fan*_input";
        HwmonDeviceContext {
            _dir: dir,
            test_dir,
            hwmon_path,
            hwmon_path_centos,
            glob_paths: GlobPaths {
                pwm: glob_pwm,
                pwm_centos: glob_pwm_centos,
                temp: glob_temp,
                temp_centos: glob_temp_centos,
                fan: glob_fan,
                fan_centos: glob_fan_centos,
            },
        }
    }

    #[test]
    #[serial]
    fn find_device_empty() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(hwmon_paths.is_empty());
        });
    }

    #[test]
    #[serial]
    fn find_pwm_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path.join("pwm1"),
                b"127".to_vec(), // duty
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 1);
        });
    }

    #[test]
    #[serial]
    fn find_pwm_device_centos() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path_centos.join("pwm1"),
                b"127".to_vec(), // duty
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 1);
        });
    }

    #[test]
    #[serial]
    fn find_temp_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                &ctx.hwmon_path.join("temp1_input"),
                b"70000".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 1);
        });
    }

    #[test]
    #[serial]
    fn find_temp_device_centos() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path_centos.join("temp1_input"),
                b"70000".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 1);
        });
    }

    #[test]
    #[serial]
    fn find_fan_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                &ctx.hwmon_path.join("fan1_input"),
                b"1200".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 1);
        });
    }

    #[test]
    #[serial]
    fn find_fan_device_centos() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path_centos.join("fan1_input"),
                b"1200".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 1);
        });
    }

    #[test]
    #[serial]
    fn find_pwm_centos_and_temp_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path_centos.join("pwm1"),
                b"127".to_vec(), // duty
            )
            .await
            .unwrap();
            cc_fs::write(
                ctx.hwmon_path.join("temp1_input"),
                b"70000".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 2);
        });
    }

    #[test]
    #[serial]
    fn find_fan_centos_and_temp_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path_centos.join("fan1_input"),
                b"1200".to_vec(), // duty
            )
            .await
            .unwrap();
            cc_fs::write(
                ctx.hwmon_path.join("temp1_input"),
                b"70000".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 2);
        });
    }

    #[test]
    #[serial]
    fn find_pwm_and_temp_centos_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path.join("pwm1"),
                b"127".to_vec(), // duty
            )
            .await
            .unwrap();
            cc_fs::write(
                ctx.hwmon_path_centos.join("temp1_input"),
                b"70000".to_vec(), // temp
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 2);
        });
    }

    #[test]
    #[serial]
    fn find_pwm_device_norm_and_centos() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(
                ctx.hwmon_path.join("pwm1"),
                b"127".to_vec(), // duty
            )
            .await
            .unwrap();

            cc_fs::write(
                ctx.hwmon_path_centos.join("pwm1"),
                b"127".to_vec(), // duty
            )
            .await
            .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 2);
        });
    }

    #[test]
    #[serial]
    fn find_temp_device_norm_and_centos() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            // given:
            cc_fs::write(ctx.hwmon_path.join("temp1_input"), b"70000".to_vec())
                .await
                .unwrap();

            cc_fs::write(ctx.hwmon_path_centos.join("temp1_input"), b"70000".to_vec())
                .await
                .unwrap();

            // when:
            let hwmon_paths = find_all_hwmon_device_paths_inner(&ctx.glob_paths);

            // then:
            assert!(!hwmon_paths.is_empty());
            assert_eq!(hwmon_paths.len(), 2);
        });
    }

    // Goal: a SCSI disk's identity comes from `wwid`, so the UID no longer
    // depends on the probe-order sysfs path. Method: write a realistic
    // `naa.` wwid and assert it is returned verbatim after normalization.
    #[test]
    #[serial]
    fn scsi_wwid_is_preferred_identifier() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("wwid"), b"naa.5000c500a1b2c3d4\n".to_vec())
                .await
                .unwrap();

            let wwid = get_scsi_device_wwid(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(wwid, Some("naa.5000c500a1b2c3d4".to_string()));
        });
    }

    // Goal: the kernel escapes a trailing NUL run in the VPD page as the
    // literal text `\0`, and pads with spaces. Both must be stripped so the
    // UID does not move if that escaping changes. Real sample taken from a
    // JMicron USB SATA bridge.
    #[test]
    #[serial]
    fn scsi_wwid_strips_escaped_nul_padding() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(
                device_dir.join("wwid"),
                b"t10.JMicron Tech            DD5641988389C\\0\\0\\0\n".to_vec(),
            )
            .await
            .unwrap();

            let wwid = get_scsi_device_wwid(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(
                wwid,
                Some("t10.JMicron Tech            DD5641988389C".to_string())
            );
        });
    }

    // Goal: a wwid that normalizes to nothing must not be treated as an
    // identity, otherwise every such device hashes to the same UID. Negative
    // space for `scsi_wwid_is_preferred_identifier`.
    #[test]
    #[serial]
    fn scsi_wwid_blank_is_not_an_identifier() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("wwid"), b"  \\0\\0 \n".to_vec())
                .await
                .unwrap();

            let wwid = get_scsi_device_wwid(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(wwid, None);
        });
    }

    // Goal: devices with no `wwid` (everything that is not an sd disk) keep
    // their existing identity chain untouched, so no other device class
    // re-keys. Method: no wwid file at all.
    #[test]
    #[serial]
    fn non_scsi_device_has_no_wwid() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();

            let wwid = get_scsi_device_wwid(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(wwid, None);
        });
    }

    // Goal: the whole point of the change. Two boots that renumber the SCSI
    // host must yield the same UID. Method: derive the id from two different
    // base paths carrying the same wwid, and assert equality; then assert a
    // different wwid still separates them (negative space).
    #[test]
    #[serial]
    fn scsi_uid_is_stable_across_host_renumbering() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let boot_one = ctx.hwmon_path.join("host6");
            let boot_two = ctx.hwmon_path.join("host7");
            let other = ctx.hwmon_path.join("host8");
            for (dir, wwid) in [
                (&boot_one, "naa.5000c500a1b2c3d4"),
                (&boot_two, "naa.5000c500a1b2c3d4"),
                (&other, "naa.5000c500dddddddd"),
            ] {
                let device_dir = dir.join("device");
                cc_fs::create_dir_all(&device_dir).await.unwrap();
                cc_fs::write(device_dir.join("wwid"), format!("{wwid}\n").into_bytes())
                    .await
                    .unwrap();
            }

            let id_one =
                get_device_unique_id(&boot_one, "ST6000VN0033-2EE", &IdentityReader::inline())
                    .await
                    .unwrap();
            let id_two =
                get_device_unique_id(&boot_two, "ST6000VN0033-2EE", &IdentityReader::inline())
                    .await
                    .unwrap();
            let id_other =
                get_device_unique_id(&other, "ST6000VN0033-2EE", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(id_one, id_two);
            assert_ne!(id_one, id_other);
        });
    }

    // Goal: the ids handed to the blocking pci.ids scan come from `uevent` exactly, and a device
    // missing either id is not looked up at all. Method: parse an RX 6700's ids, then the same
    // with the subsystem id missing and with a field that is not hex.
    #[test]
    fn pci_ids_are_read_from_uevent_before_the_lookup() {
        let uevent = |subsys: Option<&str>| {
            let mut details = HashMap::from([("PCI_ID".to_owned(), "1002:73DF".to_owned())]);
            if let Some(subsys) = subsys {
                details.insert("PCI_SUBSYS_ID".to_owned(), subsys.to_owned());
            }
            details
        };

        assert_eq!(
            pci_ids_for(&uevent(Some("1DA2:E445"))),
            Some((0x1002, 0x73df, 0x1da2, 0xe445))
        );
        assert_eq!(pci_ids_for(&uevent(None)), None);
        assert_eq!(pci_ids_for(&uevent(Some("1DA2:XYZ1"))), None);
    }

    // Goal: an identity read that gets no answer stalls the whole identity, never falling back
    // to a lower rung: a UID built from the device's location while its serial exists would key
    // its settings to a device that does not exist. Method: resolve the UID, model and name of a
    // device through a worker that never answers, beside a serial on disk.
    #[test]
    #[serial]
    fn a_stalled_identity_read_is_a_stall_and_not_a_fallback() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("serial"), b"S5GXNX0R\n".to_vec())
                .await
                .unwrap();
            let (wedged, _rx) = DeviceIo::wedged_for_test(std::time::Duration::from_millis(20));
            // Replacements whose queue is already closed, so they fail at once as unanswered.
            let reader =
                IdentityReader::with_io(wedged, |_, timeout| DeviceIo::wedged_for_test(timeout).0);

            let uid = get_device_unique_id(&ctx.hwmon_path, "nvme", &reader).await;
            let model = get_device_model_name(&ctx.hwmon_path, &reader).await;
            let name = get_device_name(&ctx.hwmon_path, &reader).await;

            assert_eq!(uid, Err(Stalled));
            assert_eq!(model, Err(Stalled));
            assert_eq!(name, Err(Stalled));
        });
    }

    // Goal: the driver name comes from the `driver` link, which auto curves rely on to skip
    // disabled drivers, and a device with no link has none. Method: a tempdir hwmon entry whose
    // `device/driver` links into a drivers directory, then one with no link.
    #[test]
    fn the_driver_name_resolves_from_the_driver_link() {
        let dir = tempfile::tempdir().unwrap();
        let driver_dir = dir.path().join("bus/platform/drivers/nct6775");
        let hwmon = dir.path().join("hwmon/hwmon1");
        let unbound = dir.path().join("hwmon/hwmon2");
        std::fs::create_dir_all(&driver_dir).unwrap();
        std::fs::create_dir_all(hwmon.join("device")).unwrap();
        std::fs::create_dir_all(unbound.join("device")).unwrap();
        std::os::unix::fs::symlink(&driver_dir, hwmon.join("device/driver")).unwrap();

        assert_eq!(get_device_driver_name(&hwmon), Some("nct6775".to_owned()));
        assert_eq!(get_device_driver_name(&unbound), None);
    }

    // Goal: the real page 0x80 layout from a Seagate ST2000LX001, whose `serial` attribute is
    // absent while the page holds the serial. Left-padded with spaces. This is the sample that
    // motivated the whole fallback, so it is pinned byte for byte.
    #[test]
    fn vpd_unit_serial_parses_a_real_space_padded_page() {
        let mut page = vec![0x00, 0x80, 0x00, 0x14];
        page.extend_from_slice(b"            WCC34KL1");

        assert_eq!(parse_vpd_unit_serial(&page), Some("WCC34KL1".to_string()));
    }

    // Goal: the other padding style seen in the wild. A JMicron USB bridge NUL-pads instead,
    // and those are real NUL bytes here, unlike the escaped `\0` text the wwid attribute shows.
    #[test]
    fn vpd_unit_serial_trims_nul_padding() {
        let mut page = vec![0x00, 0x80, 0x00, 0x10];
        page.extend_from_slice(b"DD5641988389C\0\0\0");

        assert_eq!(
            parse_vpd_unit_serial(&page),
            Some("DD5641988389C".to_string())
        );
    }

    // Goal: negative space. Anything that is not a well-formed page 0x80 must yield None so the
    // rung stays blank and `assign_unique` moves on, rather than inventing a serial from
    // unrelated bytes. Also proves no panic on short or truncated input.
    #[test]
    fn vpd_unit_serial_rejects_malformed_pages() {
        // Wrong page code (0x83 is Device Identification, not Unit Serial).
        assert_eq!(parse_vpd_unit_serial(&[0x00, 0x83, 0x00, 0x08, b'x']), None);
        // Shorter than the header.
        assert_eq!(parse_vpd_unit_serial(&[0x00, 0x80]), None);
        assert_eq!(parse_vpd_unit_serial(&[]), None);
        // Declares more payload than is present: clamp, do not panic.
        let mut truncated = vec![0x00, 0x80, 0xFF, 0xFF];
        truncated.extend_from_slice(b"AB");
        assert_eq!(parse_vpd_unit_serial(&truncated), Some("AB".to_string()));
        // All padding, so nothing identifying is left.
        let mut blank = vec![0x00, 0x80, 0x00, 0x04];
        blank.extend_from_slice(b"    ");
        assert_eq!(parse_vpd_unit_serial(&blank), None);
    }

    // Goal: the fallback must not disturb identity. A drive with no `serial` attribute but a
    // readable page 0x80 still resolves to its wwid, and its legacy id is still the sysfs path,
    // so the migration continues to fire. Guards the exact regression this design avoids:
    // folding page 0x80 into the serial tier would silently skip the migration.
    #[test]
    #[serial]
    fn vpd_serial_does_not_affect_either_identity_chain() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("wwid"), b"naa.5000c500a9068285\n".to_vec())
                .await
                .unwrap();
            let mut page = vec![0x00, 0x80, 0x00, 0x14];
            page.extend_from_slice(b"            WCC34KL1");
            cc_fs::write(device_dir.join("vpd_pg80"), page)
                .await
                .unwrap();

            let vpd_serial = get_scsi_vpd_serial(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();
            let current = get_device_unique_id(&ctx.hwmon_path, "drive", &IdentityReader::inline())
                .await
                .unwrap();
            let legacy =
                get_legacy_device_unique_id(&ctx.hwmon_path, "drive", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(vpd_serial, Some("WCC34KL1".to_string()));
            assert_eq!(current, "naa.5000c500a9068285".to_string());
            assert!(
                legacy.contains("hwmon"),
                "legacy must still be the sysfs path"
            );
            assert_ne!(current, legacy, "the migration must still fire");
        });
    }

    // Goal: a device that already resolves by serial has a stable UID and no bug, so the
    // wwid must NOT displace it. This is what keeps the migration from re-keying users who
    // were never affected. Method: supply both, assert the serial wins.
    #[test]
    #[serial]
    fn serial_outranks_scsi_wwid() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("wwid"), b"naa.5000c500a1b2c3d4\n".to_vec())
                .await
                .unwrap();
            cc_fs::write(device_dir.join("serial"), b"WD-WCC4N0803777\n".to_vec())
                .await
                .unwrap();

            let unique_id = get_device_unique_id(
                &ctx.hwmon_path,
                "ST6000VN0033-2EE",
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            assert_eq!(unique_id, "WD-WCC4N0803777".to_string());
        });
    }

    // Goal: the migration must be a no-op for the unaffected cohort. A device with a serial
    // resolves identically under the old and new chains, so no settings are ever moved for
    // it. Guards the ordering above against a future edit that silently re-keys everyone.
    #[test]
    #[serial]
    fn device_with_a_serial_is_never_migrated() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("wwid"), b"naa.5000c500a1b2c3d4\n".to_vec())
                .await
                .unwrap();
            cc_fs::write(device_dir.join("serial"), b"WD-WCC4N0803777\n".to_vec())
                .await
                .unwrap();

            let current = get_device_unique_id(&ctx.hwmon_path, "drive", &IdentityReader::inline())
                .await
                .unwrap();
            let legacy =
                get_legacy_device_unique_id(&ctx.hwmon_path, "drive", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(current, legacy, "no serial-bearing device may be re-keyed");
        });
    }

    // Goal: negative space for the above. The affected cohort, a drive with no serial, DOES
    // change identifier, since that is the whole fix. Without this the previous test could
    // be satisfied by a chain that never consults the wwid at all.
    #[test]
    #[serial]
    fn device_without_a_serial_moves_onto_its_wwid() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("wwid"), b"naa.5000c500a1b2c3d4\n".to_vec())
                .await
                .unwrap();

            let current = get_device_unique_id(&ctx.hwmon_path, "drive", &IdentityReader::inline())
                .await
                .unwrap();
            let legacy =
                get_legacy_device_unique_id(&ctx.hwmon_path, "drive", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(current, "naa.5000c500a1b2c3d4".to_string());
            assert_ne!(current, legacy, "the affected cohort must move");
            assert!(legacy.contains("hwmon"), "legacy resolved by sysfs path");
        });
    }

    /// Builds an i2c client under `test_dir`: an adapter directory `i2c-<bus>` holding a `name`
    /// file and a `<bus>-<address>` client, with the hwmon device link pointed at the client.
    async fn setup_i2c_client(ctx: &HwmonDeviceContext, bus: &str, address: &str, name: &str) {
        let adapter = format!("i2c-{bus}");
        link_i2c_device(ctx, &adapter, &format!("{bus}-{address}"), name).await;
    }

    /// As `setup_i2c_client`, with the adapter path and client directory given verbatim, for
    /// the shapes that are not a plain `<bus>-<address>` client on a top-level adapter.
    async fn link_i2c_device(ctx: &HwmonDeviceContext, adapter: &str, client: &str, name: &str) {
        let controller = Path::new(&ctx.test_dir).join("devices/pci0000:00/0000:00:14.0");
        let adapter = controller.join(adapter);
        let client = adapter.join(client);
        cc_fs::create_dir_all(&client).await.unwrap();
        cc_fs::write(adapter.join("name"), format!("{name}\n").into_bytes())
            .await
            .unwrap();
        let link = ctx.hwmon_path.join("device");
        cc_fs::remove_file(&link).await.ok();
        std::os::unix::fs::symlink(&client, &link).unwrap();
    }

    // Goal: a memory module's sensor is named for its i2c address, whichever bus number the
    // kernel handed out. Method: a DDR5 hub and a DDR4 sensor, each on a differently numbered bus.
    #[test]
    #[serial]
    fn a_dimm_sensor_is_named_for_its_address() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            setup_i2c_client(&ctx, "7", "0051", "SMBus PIIX4 adapter port 0 at 0b00").await;
            assert_eq!(
                dimm_display_name("spd5118", &ctx.hwmon_path).as_deref(),
                Some("DIMM 0x51")
            );

            let ctx = setup().await;
            setup_i2c_client(&ctx, "15", "0018", "SMBus I801 adapter at efa0").await;
            assert_eq!(
                dimm_display_name("jc42", &ctx.hwmon_path).as_deref(),
                Some("DIMM 0x18")
            );
        });
    }

    // Goal: negative space for the above. Nothing but a memory module with a readable address is
    // renamed. Method: another driver at a DIMM's address, a firmware-named client, an address
    // past the 7-bit range, and a device that is no i2c client at all.
    #[test]
    #[serial]
    fn only_an_addressed_dimm_sensor_is_renamed() {
        cc_fs::test_runtime(async {
            let adapter = "SMBus PIIX4 adapter port 0 at 0b00";
            let ctx = setup().await;
            setup_i2c_client(&ctx, "7", "0051", adapter).await;
            assert_eq!(dimm_display_name("lm75", &ctx.hwmon_path), None);

            let ctx = setup().await;
            link_i2c_device(&ctx, "i2c-7", "i2c-SPD5118:00", adapter).await;
            assert_eq!(dimm_display_name("spd5118", &ctx.hwmon_path), None);

            let ctx = setup().await;
            setup_i2c_client(&ctx, "7", "0080", adapter).await;
            assert_eq!(dimm_display_name("spd5118", &ctx.hwmon_path), None);

            let ctx = setup().await;
            assert_eq!(dimm_display_name("spd5118", &ctx.hwmon_path), None);
        });
    }

    // Goal: the rename is applied per device and leaves every other device's name alone.
    // Method: one DIMM and one unrelated driver through `name_dimm_devices`.
    #[test]
    #[serial]
    fn naming_dimm_devices_leaves_other_devices_alone() {
        cc_fs::test_runtime(async {
            let dimm = setup().await;
            setup_i2c_client(&dimm, "7", "0053", "SMBus PIIX4 adapter port 0 at 0b00").await;
            let other = setup().await;
            let mut drivers = [
                HwmonDriverInfo {
                    name: "spd5118".to_string(),
                    path: dimm.hwmon_path.clone(),
                    ..Default::default()
                },
                HwmonDriverInfo {
                    name: "nct6798".to_string(),
                    path: other.hwmon_path.clone(),
                    ..Default::default()
                },
            ];

            name_dimm_devices(&mut drivers);

            assert_eq!(drivers[0].name, "DIMM 0x53");
            assert_eq!(drivers[1].name, "nct6798");
        });
    }

    // Goal: a DDR5 SPD sensor keeps one identity when the kernel hands its bus a different
    // number, which is the whole defect. Method: build the same client twice, once on i2c-15
    // and once on i2c-16, and assert the identity is the same while the legacy chain differs.
    #[test]
    #[serial]
    fn i2c_client_id_survives_a_bus_renumber() {
        cc_fs::test_runtime(async {
            let name = "SMBus PIIX4 adapter port 0 at 0b00";
            let ctx_low = setup().await;
            setup_i2c_client(&ctx_low, "15", "0050", name).await;
            let low =
                get_device_unique_id(&ctx_low.hwmon_path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();
            let low_legacy = get_legacy_device_unique_id(
                &ctx_low.hwmon_path,
                "spd5118",
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            let ctx_high = setup().await;
            setup_i2c_client(&ctx_high, "16", "0050", name).await;
            let high =
                get_device_unique_id(&ctx_high.hwmon_path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();
            let high_legacy = get_legacy_device_unique_id(
                &ctx_high.hwmon_path,
                "spd5118",
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            assert!(low.ends_with(&format!("/{name}/0050")), "got {low}");
            assert_eq!(
                strip_test_dir(&low, &ctx_low.test_dir),
                strip_test_dir(&high, &ctx_high.test_dir),
                "the identity must not follow the bus number"
            );
            assert_ne!(
                strip_test_dir(&low_legacy, &ctx_low.test_dir),
                strip_test_dir(&high_legacy, &ctx_high.test_dir),
                "the legacy chain must still differ, so the migration fires"
            );
        });
    }

    // Goal: two ports of one controller can each carry a client at the same address, so the
    // adapter name must be in the identity. Method: build both and assert they differ.
    #[test]
    #[serial]
    fn i2c_clients_on_two_ports_do_not_collide() {
        cc_fs::test_runtime(async {
            let ctx_a = setup().await;
            setup_i2c_client(&ctx_a, "15", "0050", "SMBus PIIX4 adapter port 0 at 0b00").await;
            let port_zero =
                get_device_unique_id(&ctx_a.hwmon_path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();

            let ctx_b = setup().await;
            setup_i2c_client(&ctx_b, "15", "0050", "SMBus PIIX4 adapter port 2 at 0b00").await;
            let port_two =
                get_device_unique_id(&ctx_b.hwmon_path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_ne!(
                strip_test_dir(&port_zero, &ctx_a.test_dir),
                strip_test_dir(&port_two, &ctx_b.test_dir),
                "the adapter port must be part of the identity"
            );
        });
    }

    // Goal: every device that is not an i2c client must keep the identity it has today, so no
    // unaffected user is re-keyed. Method: a plain platform device resolves by its path.
    #[test]
    #[serial]
    fn a_non_i2c_device_keeps_its_path_identity() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();

            let i2c = get_i2c_client_id(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();
            let current =
                get_device_unique_id(&ctx.hwmon_path, "nct6799", &IdentityReader::inline())
                    .await
                    .unwrap();
            let legacy =
                get_legacy_device_unique_id(&ctx.hwmon_path, "nct6799", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(i2c, None, "a plain device is not an i2c client");
            assert_eq!(current, legacy, "an unaffected device must not move");
        });
    }

    // Goal: a firmware-enumerated client is named for its ACPI node, not its bus, yet its path
    // still carries the adapter's number. Method: the same node under i2c-0 and under i2c-3.
    #[test]
    #[serial]
    fn firmware_named_i2c_client_survives_a_bus_renumber() {
        cc_fs::test_runtime(async {
            let name = "Synopsys DesignWare I2C adapter";
            let ctx_low = setup().await;
            link_i2c_device(&ctx_low, "i2c-0", "i2c-ITE8853:00", name).await;
            let low = get_device_unique_id(&ctx_low.hwmon_path, "lm75", &IdentityReader::inline())
                .await
                .unwrap();

            let ctx_high = setup().await;
            link_i2c_device(&ctx_high, "i2c-3", "i2c-ITE8853:00", name).await;
            let high =
                get_device_unique_id(&ctx_high.hwmon_path, "lm75", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert!(
                low.ends_with(&format!("/{name}/i2c-ITE8853:00")),
                "got {low}"
            );
            assert_eq!(
                strip_test_dir(&low, &ctx_low.test_dir),
                strip_test_dir(&high, &ctx_high.test_dir),
                "the identity must not follow the bus number"
            );
        });
    }

    // Goal: a client behind a mux keeps its path identity. The mux adapter's parent path and
    // its name both carry the outer bus number, so the adapter identity would be no steadier.
    // Method: nest the client's adapter under another adapter and compare both identities.
    #[test]
    #[serial]
    fn muxed_i2c_client_keeps_its_path_identity() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            link_i2c_device(&ctx, "i2c-3/i2c-7", "7-0048", "i2c-3-mux (chan_id 0)").await;

            let i2c = get_i2c_client_id(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();
            let current = get_device_unique_id(&ctx.hwmon_path, "lm75", &IdentityReader::inline())
                .await
                .unwrap();
            let legacy =
                get_legacy_device_unique_id(&ctx.hwmon_path, "lm75", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(i2c, None, "a nested adapter has no stable identity");
            assert_eq!(current, legacy, "a muxed client must not move");
        });
    }

    // Goal: an adapter with no readable name gives nothing to tell two ports apart, so its
    // client keeps the path identity. Method: a blank `name` file.
    #[test]
    #[serial]
    fn i2c_client_without_an_adapter_name_keeps_its_path_identity() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            setup_i2c_client(&ctx, "15", "0050", "").await;

            let i2c = get_i2c_client_id(&ctx.hwmon_path, &IdentityReader::inline())
                .await
                .unwrap();
            let current =
                get_device_unique_id(&ctx.hwmon_path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();
            let legacy =
                get_legacy_device_unique_id(&ctx.hwmon_path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();

            assert_eq!(i2c, None);
            assert_eq!(current, legacy);
        });
    }

    // Goal: pin the identity to the UID that daemons already running this rung hold, so a
    // change of format cannot orphan their settings unnoticed. Method: DIMM 0x51 on the AMD
    // SMBus, whose UID was read from two real machines.
    #[test]
    #[serial]
    fn i2c_client_id_matches_the_uid_running_daemons_hold() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            setup_i2c_client(&ctx, "11", "0051", "SMBus PIIX4 adapter port 0 at 0b00").await;
            let id = get_device_unique_id(&ctx.hwmon_path, "spd5118", &IdentityReader::inline())
                .await
                .unwrap();

            let on_real_sysfs = format!("/sys{}", strip_test_dir(&id, &ctx.test_dir));
            assert_eq!(
                on_real_sysfs,
                "/sys/devices/pci0000:00/0000:00:14.0/SMBus PIIX4 adapter port 0 at 0b00/0051"
            );
            assert_eq!(
                Device::create_uid_from("spd5118", DeviceType::Hwmon, 0, Some(&on_real_sysfs)),
                "1a1f27e4c9a6f31abd2493cf107df416caa9c9605d453cc9e83e4d32cf7572b1"
            );
        });
    }

    /// Builds a network card with a PHY under it, as the kernel lays out `r8169`, and points the
    /// hwmon device link at the PHY. The PHY's subsystem link names `subsystem`. The MII bus and
    /// the card carry the subsystem links they have on real hardware.
    async fn setup_pci_child(ctx: &HwmonDeviceContext, subsystem: &str) {
        let pci_device = Path::new(&ctx.test_dir).join("devices/pci0000:00/0000:0a:00.0");
        let mii_bus = pci_device.join("mdio_bus/r8169-0-a00");
        let phy = mii_bus.join("r8169-0-a00:00");
        cc_fs::create_dir_all(&phy).await.unwrap();
        for (device, ancestor_subsystem) in [(&mii_bus, "class/mdio_bus"), (&pci_device, "bus/pci")]
        {
            let subsystem_dir = Path::new(&ctx.test_dir).join(ancestor_subsystem);
            cc_fs::create_dir_all(&subsystem_dir).await.unwrap();
            std::os::unix::fs::symlink(&subsystem_dir, device.join("subsystem")).unwrap();
        }
        let pci_uevent = b"DRIVER=r8169\nPCI_ID=10EC:8126\nPCI_SUBSYS_ID=1462:7E51\n".to_vec();
        cc_fs::write(pci_device.join("uevent"), pci_uevent)
            .await
            .unwrap();
        cc_fs::write(phy.join("uevent"), b"DEVTYPE=PHY\n".to_vec())
            .await
            .unwrap();
        let subsystem_dir = Path::new(&ctx.test_dir).join("bus").join(subsystem);
        cc_fs::create_dir_all(&subsystem_dir).await.unwrap();
        std::os::unix::fs::symlink(&subsystem_dir, phy.join("subsystem")).unwrap();
        std::os::unix::fs::symlink(&phy, ctx.hwmon_path.join("device")).unwrap();
    }

    /// The canonical device path, resolved as detection resolves it.
    fn canonical_device(ctx: &HwmonDeviceContext) -> PathBuf {
        PathBuf::from(get_static_device_path_str(&ctx.hwmon_path).unwrap())
    }

    // Goal: a network card's PHY takes its ids from the card, three levels above it and past a
    // directory that is no device. Method: the real layout and ids of an RTL8126.
    #[test]
    #[serial]
    fn a_phy_takes_the_pci_ids_of_its_network_card() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            setup_pci_child(&ctx, "mdio_bus").await;

            let ids = find_parent_pci_ids(&canonical_device(&ctx), &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(ids, Some((0x10ec, 0x8126, 0x1462, 0x7e51)));
        });
    }

    // Goal: an NVMe drive takes the ids of its PCI device, which is the drive itself.
    // Method: the same layout under the nvme subsystem.
    #[test]
    #[serial]
    fn an_nvme_drive_takes_the_pci_ids_of_its_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            setup_pci_child(&ctx, "nvme").await;

            let ids = find_parent_pci_ids(&canonical_device(&ctx), &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(ids, Some((0x10ec, 0x8126, 0x1462, 0x7e51)));
        });
    }

    // Goal: negative space. A device that is merely attached to a PCI controller must not take
    // the controller's ids. Method: the same layout under the i2c subsystem, as a DIMM behind
    // the SMBus controller is, and then with no subsystem link at all.
    #[test]
    #[serial]
    fn an_attached_device_takes_no_pci_ids_from_its_controller() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            setup_pci_child(&ctx, "i2c").await;
            let ids = find_parent_pci_ids(&canonical_device(&ctx), &IdentityReader::inline())
                .await
                .unwrap();
            assert_eq!(ids, None);

            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            let ids = find_parent_pci_ids(&canonical_device(&ctx), &IdentityReader::inline())
                .await
                .unwrap();
            assert_eq!(ids, None);
        });
    }

    // Goal: the radio of a USB wireless adapter does not take the ids of the PCI USB
    // controller its adapter is plugged into, though that controller is within reach of the
    // climb. Method: a radio directly under a USB device on a root-hub port, as drivers that
    // register the radio on the USB device lay it out.
    #[test]
    #[serial]
    fn a_usb_radio_takes_no_pci_ids_from_its_usb_controller() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let controller = Path::new(&ctx.test_dir).join("devices/pci0000:00/0000:00:14.0");
            let usb_device = controller.join("usb1/1-5");
            let radio = usb_device.join("ieee80211/phy0");
            cc_fs::create_dir_all(&radio).await.unwrap();
            let pci_uevent = b"DRIVER=xhci_hcd\nPCI_ID=8086:7A60\nPCI_SUBSYS_ID=1462:7E51\n";
            cc_fs::write(controller.join("uevent"), pci_uevent.to_vec())
                .await
                .unwrap();
            cc_fs::write(usb_device.join("uevent"), b"DEVTYPE=usb_device\n".to_vec())
                .await
                .unwrap();
            for (device, subsystem) in [(&usb_device, "bus/usb"), (&radio, "class/ieee80211")] {
                let subsystem_dir = Path::new(&ctx.test_dir).join(subsystem);
                cc_fs::create_dir_all(&subsystem_dir).await.unwrap();
                std::os::unix::fs::symlink(&subsystem_dir, device.join("subsystem")).unwrap();
            }
            std::os::unix::fs::symlink(&radio, ctx.hwmon_path.join("device")).unwrap();

            let ids = find_parent_pci_ids(&canonical_device(&ctx), &IdentityReader::inline())
                .await
                .unwrap();

            assert_eq!(ids, None);
        });
    }

    /// Builds a HID device two levels under a `usb_device` directory, as the kernel lays out a
    /// USB HID device, and points the hwmon device link at it. Returns the `usb_device` directory.
    async fn setup_hid_device(ctx: &HwmonDeviceContext, hid_id: &str, hid_name: &str) -> PathBuf {
        let usb_device = Path::new(&ctx.test_dir).join("devices/usb6/6-7");
        let hid_device = usb_device.join("6-7:1.1/0003:0C70:F011.0008");
        cc_fs::create_dir_all(&hid_device).await.unwrap();
        let uevent = format!("DRIVER=hid-generic\nHID_ID={hid_id}\nHID_NAME={hid_name}\n");
        cc_fs::write(hid_device.join("uevent"), uevent.into_bytes())
            .await
            .unwrap();
        std::os::unix::fs::symlink(&hid_device, ctx.hwmon_path.join("device")).unwrap();
        usb_device
    }

    async fn hid_names_of(ctx: &HwmonDeviceContext) -> Option<HidNames> {
        let device = canonical_device(ctx);
        get_hid_names(&ctx.hwmon_path, Some(&device), &IdentityReader::inline())
            .await
            .unwrap()
    }

    // Goal: a USB HID device is named by its product alone, without the manufacturer the HID
    // name leads with, and the manufacturer is kept apart. Method: the Octo's real strings, in
    // the files two levels up.
    #[test]
    #[serial]
    fn usb_hid_names_come_from_the_usb_device() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let hid_name = "Aqua Computer GmbH & Co. KG OCTO";
            let usb_device = setup_hid_device(&ctx, "0003:00000C70:0000F011", hid_name).await;
            cc_fs::write(usb_device.join("product"), b"OCTO\n".to_vec())
                .await
                .unwrap();
            let manufacturer = b"Aqua Computer GmbH & Co. KG\n".to_vec();
            cc_fs::write(usb_device.join("manufacturer"), manufacturer)
                .await
                .unwrap();

            let names = hid_names_of(&ctx).await.unwrap();

            assert_eq!(names.product.as_deref(), Some("OCTO"));
            assert_eq!(
                names.manufacturer.as_deref(),
                Some("Aqua Computer GmbH & Co. KG")
            );
        });
    }

    // Goal: a USB device without a usable product string still gets a name. Method: a missing
    // and then a blank `product` file, each of which must fall back to the HID name.
    #[test]
    #[serial]
    fn usb_hid_product_falls_back_to_the_hid_name() {
        cc_fs::test_runtime(async {
            let hid_name = "CORSAIR HX1000i Power Supply";
            let ctx = setup().await;
            setup_hid_device(&ctx, "0003:00001B1C:00001C1E", hid_name).await;
            let names = hid_names_of(&ctx).await.unwrap();
            assert_eq!(names.product.as_deref(), Some(hid_name));
            assert_eq!(names.manufacturer, None);

            let ctx = setup().await;
            let usb_device = setup_hid_device(&ctx, "0003:00001B1C:00001C1E", hid_name).await;
            cc_fs::write(usb_device.join("product"), b" \n".to_vec())
                .await
                .unwrap();
            let names = hid_names_of(&ctx).await.unwrap();
            assert_eq!(names.product.as_deref(), Some(hid_name));
        });
    }

    // Goal: negative space. Only a USB device's ancestor is read, and only a HID device has
    // names. Method: a Bluetooth HID id above USB string files that must be ignored, then a
    // device whose uevent has no HID name at all.
    #[test]
    #[serial]
    fn hid_names_read_no_usb_string_off_other_buses() {
        cc_fs::test_runtime(async {
            let ctx = setup().await;
            let hid_name = "MX Vertical Advanced Ergonomic Mouse";
            let not_usb = setup_hid_device(&ctx, "0005:0000046D:0000B020", hid_name).await;
            for file in ["product", "manufacturer"] {
                cc_fs::write(not_usb.join(file), b"unrelated\n".to_vec())
                    .await
                    .unwrap();
            }
            let names = hid_names_of(&ctx).await.unwrap();
            assert_eq!(names.product.as_deref(), Some(hid_name));
            assert_eq!(names.manufacturer, None);

            let ctx = setup().await;
            let device_dir = ctx.hwmon_path.join("device");
            cc_fs::create_dir_all(&device_dir).await.unwrap();
            cc_fs::write(device_dir.join("uevent"), b"DRIVER=nct6687\n".to_vec())
                .await
                .unwrap();
            assert_eq!(hid_names_of(&ctx).await, None);
        });
    }

    // Goal: a drive's firmware revision is read from whichever attribute its bus uses, and a
    // device with neither has none. Method: an NVMe attribute, a SCSI one, then a PCI device's
    // `revision`, which is no firmware revision.
    #[test]
    #[serial]
    fn firmware_version_is_read_from_the_drive() {
        cc_fs::test_runtime(async {
            for (attribute, content, expected) in [
                ("firmware_rev", "620311WD\n", Some("620311WD")),
                ("rev", "4PC1\n", Some("4PC1")),
                ("revision", "0x01\n", None),
            ] {
                let ctx = setup().await;
                let device_dir = ctx.hwmon_path.join("device");
                cc_fs::create_dir_all(&device_dir).await.unwrap();
                cc_fs::write(device_dir.join(attribute), content.as_bytes().to_vec())
                    .await
                    .unwrap();
                let version =
                    get_device_firmware_version(&ctx.hwmon_path, &IdentityReader::inline())
                        .await
                        .unwrap();
                assert_eq!(version.as_deref(), expected);
            }
        });
    }

    fn strip_test_dir(id: &str, test_dir: &str) -> String {
        id.replace(test_dir, "")
    }
}
