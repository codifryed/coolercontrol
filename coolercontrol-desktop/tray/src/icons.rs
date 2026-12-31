// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use coolercontrol_client::APP_ID;
use ksni::Icon;
use log::debug;
use std::collections::HashSet;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::{env, fs};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

pub struct Image {
    pub width: i32,
    pub height: i32,
    pub rgba: Vec<u8>,
}

pub fn decode_png(bytes: &[u8]) -> Option<Image> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
            .collect(),
        // Not after asking for an alpha channel.
        _ => return None,
    };
    Some(Image {
        width: i32::try_from(info.width).ok()?,
        height: i32::try_from(info.height).ok()?,
        rgba,
    })
}

/// For panels that do not find our icon by name, as when running without being installed.
pub fn embedded_tray_icon(alert: bool) -> Vec<Icon> {
    let png: &[u8] = if alert {
        include_bytes!("../icons/alert-symbolic.png")
    } else {
        include_bytes!("../icons/symbolic.png")
    };
    let Some(image) = decode_png(png) else {
        return Vec::new();
    };
    let mut data = image.rgba;
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.rotate_right(1); // RGBA to the ARGB that panels expect
    }
    vec![Icon {
        width: image.width,
        height: image.height,
        data,
    }]
}

/// A dot in a sensor's colour, as the Monitoring page shows. Empty without a usable colour.
pub fn color_dot(color: &str) -> Vec<u8> {
    const SIZE: u32 = 32;
    const CENTER: f32 = 16.0;
    const RADIUS: f32 = 10.0;
    let Some([red, green, blue]) = parse_hex_color(color) else {
        return Vec::new();
    };
    let mut rgba = Vec::new();
    for y in 0..SIZE {
        for x in 0..SIZE {
            // Distance from the pixel's middle to the circle's edge, which over one pixel's width
            // is also how much of the pixel is covered.
            #[allow(clippy::cast_precision_loss)]
            let distance = (x as f32 + 0.5 - CENTER).hypot(y as f32 + 0.5 - CENTER);
            let coverage = (RADIUS - distance + 0.5).clamp(0.0, 1.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            rgba.extend([red, green, blue, (coverage * 255.0) as u8]);
        }
    }
    encode_png(SIZE, &rgba).unwrap_or_default()
}

fn encode_png(size: u32, rgba: &[u8]) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(out)
}

fn parse_hex_color(color: &str) -> Option<[u8; 3]> {
    let digits = color.strip_prefix('#')?;
    if digits.len() != 6 {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(digits.get(at..at + 2)?, 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

/// Names of the icons that exist here, empty where none does. Panels draw a broken image for a
/// name they cannot find, and icon themes disagree on what exists: Breeze has the plain names,
/// Adwaita only the symbolic ones.
#[derive(Debug, Clone)]
pub struct IconNames {
    pub app: String,
    pub tray: String,
    pub tray_alert: String,
    pub show: String,
    pub hide: String,
    pub sensors: String,
    pub modes: String,
    pub daemons: String,
    pub quit: String,
}

impl IconNames {
    /// Before the desktop's theme is known. Our own names are safe: the tray icon carries its
    /// picture as well.
    pub fn unknown_theme() -> Self {
        Self {
            app: String::new(),
            tray: format!("{APP_ID}-symbolic"),
            tray_alert: format!("{APP_ID}-alert-symbolic"),
            show: String::new(),
            hide: String::new(),
            sensors: String::new(),
            modes: String::new(),
            daemons: String::new(),
            quit: String::new(),
        }
    }

    pub fn find(theme: &IconTheme) -> Self {
        let fallback = Self::unknown_theme();
        let first = |names: &[&str]| theme.first_existing(names).unwrap_or_default().to_owned();
        let own = |default: String, others: &[String]| {
            let names: Vec<&str> = std::iter::once(&default)
                .chain(others)
                .map(String::as_str)
                .collect();
            theme
                .first_existing(&names)
                .map(ToOwned::to_owned)
                .unwrap_or(default)
        };
        Self {
            app: first(&[APP_ID]),
            tray: own(fallback.tray, &[APP_ID.to_owned()]),
            // Themes drawn for older versions have the second name.
            tray_alert: own(
                fallback.tray_alert,
                &[
                    format!("{APP_ID}-symbolic-alert"),
                    format!("{APP_ID}-alert"),
                ],
            ),
            show: first(&["view-restore", "view-restore-symbolic"]),
            hide: first(&["window-minimize", "window-minimize-symbolic"]),
            sensors: first(&[
                "utilities-system-monitor",
                "speedometer-symbolic",
                "temperature-normal-symbolic",
                "power-profile-performance-symbolic",
            ]),
            modes: first(&[
                "format-list-unordered",
                "view-list-symbolic",
                "view-list-bullet-symbolic",
            ]),
            daemons: first(&["network-server", "network-server-symbolic"]),
            quit: first(&["application-exit", "application-exit-symbolic"]),
        }
    }
}

/// The folders the desktop's icon theme is made of, its parent themes included.
pub struct IconTheme {
    folders: Vec<PathBuf>,
}

impl IconTheme {
    pub fn of_desktop(bus: &Connection) -> Self {
        let theme = desktop_theme_name(bus);
        debug!("Icon theme of the desktop: {theme:?}");
        Self::load(theme.as_deref(), &icon_roots())
    }

    fn load(theme: Option<&str>, roots: &[PathBuf]) -> Self {
        let mut folders = Vec::new();
        let mut seen = HashSet::new();
        // hicolor last, as the parent of every theme.
        let mut waiting: Vec<String> = theme
            .into_iter()
            .chain(["hicolor"])
            .map(ToOwned::to_owned)
            .rev()
            .collect();
        while let Some(name) = waiting.pop() {
            if name.contains('/') || seen.insert(name.clone()).not() {
                continue;
            }
            for root in roots {
                let theme_root = root.join(&name);
                let Ok(index) = fs::read_to_string(theme_root.join("index.theme")) else {
                    continue;
                };
                for key in ["Directories", "ScaledDirectories"] {
                    // A theme's index may list only the folders under its own root, but hicolor's
                    // are spread over all of them.
                    for folder in list_value(&index, key) {
                        folders.extend(roots.iter().map(|root| root.join(&name).join(folder)));
                    }
                }
                waiting.extend(list_value(&index, "Inherits").rev().map(ToOwned::to_owned));
                break;
            }
        }
        folders.retain(|folder| folder.is_dir());
        Self { folders }
    }

    fn first_existing<'a>(&self, names: &[&'a str]) -> Option<&'a str> {
        names.iter().copied().find(|name| self.has(name))
    }

    fn has(&self, name: &str) -> bool {
        self.folders.iter().any(|folder| {
            ["svg", "png"]
                .iter()
                .any(|extension| folder.join(format!("{name}.{extension}")).exists())
        })
    }
}

fn list_value<'a>(index: &'a str, key: &str) -> impl DoubleEndedIterator<Item = &'a str> {
    index
        .lines()
        .find_map(|line| line.strip_prefix(key)?.trim_start().strip_prefix('='))
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| item.is_empty().not())
}

fn icon_roots() -> Vec<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let data_home =
        env::var_os("XDG_DATA_HOME").map_or_else(|| home.join(".local/share"), PathBuf::from);
    let data_dirs = env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| dirs.is_empty().not())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    [home.join(".icons"), data_home.join("icons")]
        .into_iter()
        .chain(data_dirs.split(':').map(|dir| Path::new(dir).join("icons")))
        .collect()
}

fn desktop_theme_name(bus: &Connection) -> Option<String> {
    let is_kde = env::var("XDG_CURRENT_DESKTOP").is_ok_and(|name| name.contains("KDE"));
    let gtk = ("org.gnome.desktop.interface", "icon-theme");
    let kde = ("org.kde.kdeglobals.Icons", "Theme");
    let order = if is_kde { [kde, gtk] } else { [gtk, kde] };
    order.into_iter().find_map(|(namespace, key)| {
        let reply = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Settings"),
                "ReadOne",
                &(namespace, key),
            )
            .ok()?;
        let value: OwnedValue = reply.body().deserialize().ok()?;
        String::try_from(value)
            .ok()
            .filter(|name| name.is_empty().not())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_picture_decodes() {
        for alert in [false, true] {
            let icons = embedded_tray_icon(alert);
            assert_eq!(icons[0].data.len(), 64 * 64 * 4);
        }
    }

    #[test]
    fn a_dot_has_the_sensors_colour_and_clear_corners() {
        let image = decode_png(&color_dot("#ff8000")).unwrap();
        assert_eq!((image.width, image.height), (32, 32));
        let pixel = |x: usize, y: usize| &image.rgba[(y * 32 + x) * 4..][..4];
        assert_eq!(pixel(16, 16), [0xff, 0x80, 0x00, 0xff]);
        assert_eq!(pixel(0, 0)[3], 0);
        for unusable in ["", "red", "#12345", "#12345\u{e9}"] {
            assert_eq!(color_dot(unusable), Vec::<u8>::new(), "{unusable}");
        }
    }

    #[test]
    fn finds_icons_through_parent_themes() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "Child/index.theme",
            "[Icon Theme]\nInherits=Parent,Child\nDirectories=16/actions\n",
        );
        write(
            "Parent/index.theme",
            "[Icon Theme]\nDirectories = 22/actions, scalable/apps\n",
        );
        write("Parent/scalable/apps/view-restore-symbolic.svg", "");
        write("Unrelated/index.theme", "Directories=16/actions\n");
        write("Unrelated/16/actions/view-restore.png", "");
        let theme = IconTheme::load(Some("Child"), &[root.path().to_owned()]);
        let names = IconNames::find(&theme);
        assert_eq!(names.show, "view-restore-symbolic");
        assert_eq!(names.quit, "");
        assert_eq!(names.tray, format!("{APP_ID}-symbolic"));
    }
}
