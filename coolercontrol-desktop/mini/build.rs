// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use qt_build_utils::{MocArguments, QtBuild};
use std::error::Error;
use std::path::Path;
use std::{env, fs};

const QT_MODULES: [&str; 5] = ["Core", "Gui", "Widgets", "Network", "DBus"];
const BRIDGE: &str = "src/bridge.rs";
/// The window's folder, for what both programs need.
const SHARED: &str = "../window";
const SOURCES: [&str; 9] = [
    "app.cpp",
    "chart_widget.cpp",
    "look.cpp",
    "mini_window.cpp",
    "table_widget.cpp",
    "../window/desktop_text_scale.cpp",
    "../window/portal_settings.cpp",
    "../window/system_palette.cpp",
    "../window/tray_link.cpp",
];
/// Headers that declare a `Q_OBJECT`. A missing one fails the link with an undefined vtable.
const MOC_HEADERS: [&str; 6] = [
    "chart_widget.h",
    "mini_window.h",
    "table_widget.h",
    "../window/desktop_text_scale.h",
    "../window/system_palette.h",
    "../window/tray_link.h",
];
const RESOURCES: &str = "resources.qrc";

fn main() -> Result<(), Box<dyn Error>> {
    let mut qt = QtBuild::new(QT_MODULES.map(String::from).to_vec())?;
    let moc = qt.moc();
    let rcc = qt.rcc();

    let mut build = cxx_build::bridge(BRIDGE);
    build
        .std("gnu++17")
        .includes([".", SHARED])
        .includes(qt.include_paths())
        .files(SOURCES)
        .files(MOC_HEADERS.map(|header| moc.compile(header, MocArguments::default()).cpp))
        .files(rcc.compile(RESOURCES).file)
        // GCC suspects the empty vectors in the code cxx writes.
        .flag_if_supported("-Wno-maybe-uninitialized")
        // Arch builds with GCC's -flto, whose objects rust-lld cannot read without this.
        .flag_if_supported("-ffat-lto-objects")
        // The resources register themselves from a static initializer nothing refers to, which
        // the linker would drop from a plain archive.
        .link_lib_modifier("+whole-archive");
    if env::var("PROFILE")? == "release" {
        build.define("NDEBUG", None).define("QT_NO_DEBUG", None);
    }
    build.compile("coolercontrol_mini_qt");
    // After the archive: the linker drops a library that nothing before it needs.
    qt.cargo_link_libraries(&mut build);
    forward_ldflags();

    for file in ["build.rs", BRIDGE, RESOURCES].into_iter().chain(SOURCES) {
        println!("cargo::rerun-if-changed={file}");
    }
    for file in rcc.list(RESOURCES) {
        println!("cargo::rerun-if-changed={}", file.display());
    }
    rerun_if_headers_change(Path::new("."))?;
    rerun_if_headers_change(Path::new(SHARED))
}

/// Distro package builds export `LDFLAGS`, which neither cargo nor cc reads.
fn forward_ldflags() {
    println!("cargo::rerun-if-env-changed=LDFLAGS");
    for flag in env::var("LDFLAGS").unwrap_or_default().split_whitespace() {
        println!("cargo::rustc-link-arg-bins={flag}");
    }
}

fn rerun_if_headers_change(folder: &Path) -> Result<(), Box<dyn Error>> {
    // Not the directory itself: cargo would scan target/ too and rebuild every time.
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "h") {
            println!("cargo::rerun-if-changed={}", path.display());
        }
    }
    Ok(())
}
