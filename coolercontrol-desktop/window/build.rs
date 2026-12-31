// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use qt_build_utils::{MocArguments, QtBuild};
use std::error::Error;
use std::path::PathBuf;
use std::{env, fs};

const QT_MODULES: [&str; 8] = [
    "Core",
    "Gui",
    "Widgets",
    "Network",
    "DBus",
    "WebChannel",
    "WebEngineCore",
    "WebEngineWidgets",
];
const SOURCES: [&str; 12] = [
    "main.cpp",
    "address_wizard.cpp",
    "connections.cpp",
    "desktop_text_scale.cpp",
    "ipc.cpp",
    "main_window.cpp",
    "origin_filter.cpp",
    "portal_settings.cpp",
    "system_palette.cpp",
    "tls_trust.cpp",
    "translations.cpp",
    "tray_link.cpp",
];
/// Headers that declare a `Q_OBJECT`. A missing one fails the link with an undefined vtable.
const MOC_HEADERS: [&str; 6] = [
    "address_wizard.h",
    "desktop_text_scale.h",
    "ipc.h",
    "main_window.h",
    "system_palette.h",
    "tray_link.h",
];
const RESOURCES: &str = "resources.qrc";
const VERSION_HEADER: &str = "constants.h";

fn main() -> Result<(), Box<dyn Error>> {
    check_version()?;

    let mut qt = QtBuild::new(QT_MODULES.map(String::from).to_vec())?;
    let moc = qt.moc();
    let rcc = qt.rcc();

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("gnu++17")
        .include(".")
        .includes(qt.include_paths())
        .files(SOURCES)
        .files(MOC_HEADERS.map(|header| moc.compile(header, MocArguments::default()).cpp))
        .files(rcc.compile(RESOURCES).file)
        // Arch builds with GCC's -flto, whose objects rust-lld cannot read without this.
        .flag_if_supported("-ffat-lto-objects")
        // The resources register themselves from a static initializer nothing refers to, which
        // the linker would drop from a plain archive.
        .link_lib_modifier("+whole-archive");
    if env::var("PROFILE")? == "release" {
        build.define("NDEBUG", None).define("QT_NO_DEBUG", None);
    }
    build.compile("coolercontrol_qt");
    // After the archive: the linker drops a library that nothing before it needs.
    qt.cargo_link_libraries(&mut build);
    forward_ldflags();

    rerun_if_changed(rcc.list(RESOURCES))
}

/// The UI compares the header's version with the daemon's, so a stale one would show every user a
/// version mismatch.
fn check_version() -> Result<(), Box<dyn Error>> {
    let version = env::var("CARGO_PKG_VERSION")?;
    let expected = format!("COOLER_CONTROL_VERSION = \"{version}\"");
    if fs::read_to_string(VERSION_HEADER)?.contains(&expected) {
        return Ok(());
    }
    Err(format!("{VERSION_HEADER} does not have the Cargo.toml version, {version}").into())
}

/// Distro package builds export `LDFLAGS`, which neither cargo nor cc reads.
fn forward_ldflags() {
    println!("cargo::rerun-if-env-changed=LDFLAGS");
    for flag in env::var("LDFLAGS").unwrap_or_default().split_whitespace() {
        println!("cargo::rustc-link-arg-bins={flag}");
    }
}

fn rerun_if_changed(resource_files: Vec<PathBuf>) -> Result<(), Box<dyn Error>> {
    for file in ["build.rs", RESOURCES].into_iter().chain(SOURCES) {
        println!("cargo::rerun-if-changed={file}");
    }
    for file in resource_files {
        println!("cargo::rerun-if-changed={}", file.display());
    }
    // Not the directory itself: cargo would scan target/ too and rebuild every time.
    for entry in fs::read_dir(".")? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "h") {
            println!("cargo::rerun-if-changed={}", path.display());
        }
    }
    Ok(())
}
