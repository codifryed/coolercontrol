// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

pub mod apple;
mod ata_identity;
pub mod attributes;
pub mod auto_curve;
pub mod chip_name;
mod ddr5_spd;
pub mod device_io;
pub mod devices;
mod dmi;
mod drivetemp;
pub mod fan_control_toggle;
pub mod fans;
pub mod freqs;
mod hardware_info;
pub mod hwmon_repo;
pub mod identity;
mod jedec;
mod nvme_facts;
mod pci_ids;
pub mod power;
pub mod power_cap;
mod probe;
mod spd5118;
pub mod temps;
mod thinkpad;
