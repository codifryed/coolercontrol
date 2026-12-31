// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

mod bridge;
mod catalog;
mod chart;
mod color;
mod default_colors;
mod format;
mod history;
mod memory;
mod monitor;
mod table;
mod theme;

use bridge::ffi;
use coolercontrol_client::link::LINK_FLAG;
use coolercontrol_client::settings::{config_dir, Settings};
use coolercontrol_client::{logger, VERSION};
use log::LevelFilter;
use monitor::Monitor;
use std::env;
use std::process::ExitCode;

const HELP: &str = "\
Small window with the CoolerControl dashboards. The tray, coolercontrol, starts it.

Options:
  -d, --debug       Enable debug output
      --full-debug  Enable full debug output
  -v, --version     Print version
  -h, --help        Print help";

fn main() -> ExitCode {
    let mut level = LevelFilter::Info;
    let mut tray_link = false;
    for argument in env::args().skip(1) {
        match argument.as_str() {
            LINK_FLAG => tray_link = true,
            "-d" | "--debug" => level = LevelFilter::Debug,
            "--full-debug" => level = LevelFilter::Trace,
            "-v" | "-V" | "--version" => {
                println!("CoolerControl {VERSION}");
                return ExitCode::SUCCESS;
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            unknown => {
                eprintln!("Unknown option: {unknown}\n\n{HELP}");
                return ExitCode::from(2);
            }
        }
    }
    logger::init(level);
    let monitor = Monitor::start(Settings::load(), &config_dir(), ffi::wake);
    match ffi::run(Box::new(monitor), tray_link) {
        0 => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
