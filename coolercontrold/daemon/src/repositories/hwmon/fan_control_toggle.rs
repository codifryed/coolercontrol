// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `fan_control` module option of the drivers that refuse every fan write while it is off,
//! the hand-back to the firmware included.

use crate::cc_fs;
use crate::device::{DeviceInfo, FanControlToggle};
use crate::repositories::hwmon::apple::{self, macsmc_hwmon, AppleDriver};
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::devices;
use crate::repositories::hwmon::hwmon_repo::{HwmonChannelType, HwmonDriverInfo};
use crate::repositories::utils::{with_cause, ShellCommand, ShellCommandResult};
use anyhow::{anyhow, Result};
use futures_util::future::LocalBoxFuture;
use log::debug;
use std::fmt::Write;
use std::io;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MODPROBE_CONF_DIR: &str = "/etc/modprobe.d";
const THINKPAD_PARAM_PATH: &str = "/sys/module/thinkpad_acpi/parameters/fan_control";
const OPTION_NAME: &str = "fan_control";
/// Room for a slow unload: a reload killed between its two steps leaves no driver at all.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanControlToggleDriver {
    ThinkPad,
    MacSmc,
}

impl FanControlToggleDriver {
    pub fn of(hwmon_name: &str) -> Option<Self> {
        match hwmon_name {
            devices::DEVICE_NAME_THINK_PAD => Some(Self::ThinkPad),
            devices::DEVICE_NAME_MAC_SMC => Some(Self::MacSmc),
            _ => None,
        }
    }

    pub fn module_name(self) -> &'static str {
        match self {
            Self::ThinkPad => "thinkpad_acpi",
            Self::MacSmc => "macsmc_hwmon",
        }
    }

    /// `None` for an option that cannot be read. A Mac driver may not have it, while a `ThinkPad`
    /// whose module failed to load is offered the toggle as the way out.
    pub fn set_info(self, info: &mut DeviceInfo, is_on: Option<bool>) {
        let is_on = match self {
            Self::ThinkPad => Some(is_on.unwrap_or(false)),
            Self::MacSmc => is_on,
        };
        info.fan_control_toggle = is_on.map(|is_on| self.toggle(is_on));
        if self == Self::ThinkPad {
            info.thinkpad_fan_control = is_on;
        }
    }

    pub fn toggle(self, is_on: bool) -> FanControlToggle {
        FanControlToggle {
            module: self.module_name().to_string(),
            is_on,
            // Which fans of a Mac can be controlled is decided when the daemon starts.
            needs_daemon_restart: self == Self::MacSmc,
        }
    }
}

type ReloadModule = Box<dyn Fn(&'static str) -> LocalBoxFuture<'static, Result<()>>>;

/// Where the option is saved and applied. Fields, so tests can fake them.
pub struct FanControlOption {
    pub conf_dir: PathBuf,
    pub thinkpad_param: PathBuf,
    pub reload_module: ReloadModule,
}

impl FanControlOption {
    pub fn system() -> Self {
        Self {
            conf_dir: PathBuf::from(MODPROBE_CONF_DIR),
            thinkpad_param: PathBuf::from(THINKPAD_PARAM_PATH),
            reload_module: Box::new(|module| Box::pin(reload_module(module))),
        }
    }

    /// As the running module holds it, or `None` when that cannot be read. Never tried on a fan,
    /// since a write would overwrite the mode another tool set.
    pub async fn read(
        &self,
        driver: FanControlToggleDriver,
        hwmon_driver: &HwmonDriverInfo,
    ) -> Option<bool> {
        read_param(&self.param(driver, hwmon_driver), &hwmon_driver.io).await
    }

    pub fn param(&self, driver: FanControlToggleDriver, hwmon_driver: &HwmonDriverInfo) -> PathBuf {
        match driver {
            FanControlToggleDriver::ThinkPad => self.thinkpad_param.clone(),
            FanControlToggleDriver::MacSmc => macsmc_hwmon::fan_control_param(&hwmon_driver.path),
        }
    }

    /// For every later load of the module.
    pub async fn save(&self, driver: FanControlToggleDriver, enable: bool) -> Result<()> {
        let module = driver.module_name();
        let path = self.conf_dir.join(format!("{module}.conf"));
        let conf = match cc_fs::read_txt(&path).await {
            Ok(conf) => conf,
            Err(err) if is_not_found(&err) => String::new(),
            Err(err) => {
                let message = format!("Unable to read {}", path.display());
                return Err(with_cause(err, &message));
            }
        };
        cc_fs::create_dir_all(&self.conf_dir).await?;
        cc_fs::write_string_atomic(&path, conf_with_option(&conf, module, enable))
            .await
            .map_err(|err| with_cause(err, &format!("Unable to write {}", path.display())))
    }

    /// Brings the running module to the saved option. A `ThinkPad` only takes it on a load. The
    /// Mac driver takes it at once, but up to Linux 7.4 it also decides on load whether the
    /// target files can be written.
    pub async fn apply(
        &self,
        driver: FanControlToggleDriver,
        hwmon_driver: &HwmonDriverInfo,
        enable: bool,
    ) -> Result<()> {
        let is_applied = self.read(driver, hwmon_driver).await == Some(enable);
        let needs_reload = match driver {
            FanControlToggleDriver::ThinkPad => is_applied.not(),
            FanControlToggleDriver::MacSmc => {
                if is_applied.not() {
                    let param = self.param(driver, hwmon_driver);
                    apple::write_number(&param, u32::from(enable), &hwmon_driver.io).await?;
                }
                enable && has_locked_fan(hwmon_driver)
            }
        };
        if needs_reload {
            (self.reload_module)(driver.module_name()).await?;
        }
        Ok(())
    }
}

pub async fn read_param(param: &Path, io: &DeviceIo) -> Option<bool> {
    match io.read_text(param).await.ok()?.trim() {
        "Y" => Some(true),
        "N" => Some(false),
        _ => None,
    }
}

fn has_locked_fan(hwmon_driver: &HwmonDriverInfo) -> bool {
    hwmon_driver
        .channels
        .iter()
        .filter(|channel| channel.hwmon_type == HwmonChannelType::Fan)
        .any(|fan| {
            AppleDriver::Silicon
                .read_only_control_files(&hwmon_driver.path, fan.number)
                .is_empty()
                .not()
        })
}

async fn reload_module(module: &str) -> Result<()> {
    let command = format!("modprobe -r {module} && modprobe {module}");
    match ShellCommand::new(&command, RELOAD_TIMEOUT).run().await {
        ShellCommandResult::Success { stdout, stderr } => {
            debug!("Reloaded {module}: {stdout} {stderr}");
            Ok(())
        }
        ShellCommandResult::Error(stderr) => {
            let reason = if stderr.is_empty() {
                "modprobe gave no reason"
            } else {
                &stderr
            };
            Err(anyhow!("Unable to reload the {module} module: {reason}"))
        }
    }
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|io_err| io_err.kind() == io::ErrorKind::NotFound)
}

/// The user may keep other options in the same file, so every other line and option stays. The
/// option goes last, where it wins over any other in the file.
fn conf_with_option(conf: &str, module: &str, enable: bool) -> String {
    debug_assert!(
        module.contains('-').not(),
        "names are compared in their `_` form"
    );
    let mut updated = String::with_capacity(conf.len() + 64);
    for line in conf.lines() {
        let Some(kept) = line_without_option(line, module) else {
            updated.push_str(line);
            updated.push('\n');
            continue;
        };
        if kept.is_empty().not() {
            let _ = writeln!(updated, "options {module} {kept}");
        }
    }
    let option_line = format!("options {module} {OPTION_NAME}={}\n", u8::from(enable));
    updated.push_str(&option_line);
    debug_assert!(updated.ends_with(&option_line));
    updated
}

/// The other options of a line that sets this one, or `None` for any other line.
fn line_without_option(line: &str, module: &str) -> Option<String> {
    let mut words = line.split_whitespace();
    if words.next()? != "options" {
        return None;
    }
    if is_modprobe_name(words.next()?, module).not() {
        return None;
    }
    let sets_option = |word: &&str| {
        let name = word.split('=').next().unwrap_or(word);
        is_modprobe_name(name, OPTION_NAME)
    };
    let (removed, kept): (Vec<&str>, Vec<&str>) = words.partition(sets_option);
    removed.is_empty().not().then(|| kept.join(" "))
}

/// `modprobe` reads `-` and `_` as one in the names of modules and options.
fn is_modprobe_name(name: &str, wanted: &str) -> bool {
    name.replace('-', "_") == wanted
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    fn only_the_option_of_this_module_changes() {
        let conf = "\
# options thinkpad_acpi fan_control=0
options thinkpad_acpi  experimental=1
options thinkpad-acpi brightness_mode=2 fan_control=0 force_load=1
options thinkpad_acpi fan_control
options other fan_control=0

blacklist nouveau";

        let updated = conf_with_option(conf, "thinkpad_acpi", true);

        assert_eq!(
            updated,
            "\
# options thinkpad_acpi fan_control=0
options thinkpad_acpi  experimental=1
options thinkpad_acpi brightness_mode=2 force_load=1
options other fan_control=0

blacklist nouveau
options thinkpad_acpi fan_control=1
"
        );
    }

    #[test]
    #[serial]
    fn a_saved_option_replaces_the_last_one() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let option = FanControlOption {
                conf_dir: tmp.path().join("modprobe.d"),
                ..FanControlOption::system()
            };
            let conf_path = option.conf_dir.join("thinkpad_acpi.conf");

            option
                .save(FanControlToggleDriver::ThinkPad, true)
                .await
                .unwrap();
            let created = std::fs::read_to_string(&conf_path).unwrap();
            std::fs::write(&conf_path, format!("{created}softdep a pre: b\n")).unwrap();
            option
                .save(FanControlToggleDriver::ThinkPad, false)
                .await
                .unwrap();
            let replaced = std::fs::read_to_string(&conf_path).unwrap();

            assert_eq!(created, "options thinkpad_acpi fan_control=1\n");
            assert_eq!(
                replaced,
                "softdep a pre: b\noptions thinkpad_acpi fan_control=0\n"
            );
        });
    }
}
