// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the Rust and the C++ side of this program say to each other. Rust knows what to show, C++
//! shows it with Qt.

use crate::monitor::Monitor;

/// The macro writes the unsafe parts of the interface, checked on both sides at build time.
#[allow(unsafe_code)]
#[cxx::bridge(namespace = "mini")]
pub mod ffi {
    /// Positions run from 0 to 1, from the plot's left and top.
    #[derive(Debug, Clone, PartialEq)]
    struct Tick {
        at: f64,
        label: String,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    struct Axis {
        shown: bool,
        title: String,
        ticks: Vec<Tick>,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Curve {
        /// 0xAARRGGBB, like every colour here.
        color: u32,
        /// Dash and gap lengths in pixels. Empty is a solid line.
        dash: Vec<f64>,
        /// x and y by turns.
        points: Vec<f64>,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    struct Chart {
        curves: Vec<Curve>,
        percent: Axis,
        frequency: Axis,
        watts: Axis,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct HoverRow {
        color: u32,
        label: String,
        value: String,
    }

    /// What the pointer is at. The sizes are fractions of the plot's.
    #[derive(Debug, Clone, Default, PartialEq)]
    struct Hover {
        /// The middle of the column that belongs to the nearest reading.
        column: f64,
        column_width: f64,
        /// The part of the column in which lines count as pointed at.
        target_top: f64,
        target_height: f64,
        rows: Vec<HoverRow>,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct TableRow {
        /// Only in a device's first row.
        device: String,
        /// 0 is the theme's text colour.
        device_color: u32,
        /// Only in a channel's first row.
        label: String,
        color: u32,
        unit: String,
        current: String,
        min: String,
        max: String,
        average: String,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    struct Overview {
        dashboards: Vec<String>,
        /// -1 is none.
        dashboard: i32,
        modes: Vec<String>,
        mode: i32,
        is_table: bool,
        /// Shown in place of the dashboard, empty when there is one.
        message: String,
        /// Lines are this many pixels wide.
        line_width: f64,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Colors {
        accent: u32,
        on_accent: u32,
        background: u32,
        surface: u32,
        border: u32,
        text: u32,
        text_secondary: u32,
        dark: bool,
        /// Use the desktop's fonts instead of the web UI's.
        system_fonts: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Size {
        width: i32,
        height: i32,
    }

    extern "Rust" {
        type Monitor;

        fn overview(self: &Monitor) -> Overview;
        fn colors(self: &Monitor) -> Colors;
        fn chart(self: &Monitor, height: f64) -> Chart;
        fn time_ticks(self: &Monitor, width: f64, rem: f64) -> Vec<Tick>;
        fn hover(self: &Monitor, x: f64, y: f64, all: bool) -> Hover;
        fn table(self: &Monitor) -> Vec<TableRow>;

        /// A text in the web UI's language.
        fn text(self: &Monitor, key: &str, fallback: &str) -> String;
        fn window_size(self: &Monitor) -> Size;

        fn select_dashboard(self: &Monitor, index: i32);
        fn activate_mode(self: &Monitor, index: i32);
        fn set_system_palette(self: &Monitor, json: &str, high_contrast: bool);
        fn save_window_size(self: &Monitor, size: Size);
    }

    unsafe extern "C++" {
        include!("app.h");

        /// Shows the window until the user closes it. Returns the exit code.
        fn run(monitor: Box<Monitor>, tray_link: bool) -> i32;
        /// Tells the window that there is something new to show. Any thread may call it.
        fn wake();
    }
}
