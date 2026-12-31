// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Colours as the web UI writes them: hex, `rgb(...)`, or a theme's `r g b a` values.

use std::ops::Not;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    /// The web UI's colour for a sensor it has no reading of.
    pub const UNKNOWN_SENSOR: Self = Self::hex(0x56_8af2);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// From `0xRRGGBB`.
    pub const fn hex(rgb: u32) -> Self {
        let [_, r, g, b] = rgb.to_be_bytes();
        Self::rgb(r, g, b)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(hex) = text.strip_prefix('#') {
            return Self::parse_hex(hex);
        }
        let inner = text.strip_suffix(')').and_then(|text| {
            text.strip_prefix("rgba(")
                .or_else(|| text.strip_prefix("rgb("))
        });
        let mut parts = inner
            .unwrap_or(text)
            .split([' ', ',', '/'])
            .filter(|part| part.is_empty().not());
        let mut channel = || parts.next()?.parse::<u8>().ok();
        let (r, g, b) = (channel()?, channel()?, channel()?);
        let a = match parts.next() {
            Some(alpha) => unit_to_byte(alpha.parse().ok()?),
            None => 255,
        };
        parts.next().is_none().then_some(Self { r, g, b, a })
    }

    pub fn parse_hex(hex: &str) -> Option<Self> {
        if hex.chars().all(|c| c.is_ascii_hexdigit()).not() {
            return None;
        }
        let value = u32::from_str_radix(hex, 16).ok()?;
        match hex.len() {
            // #rgb repeats each digit: #1af is #11aaff.
            3 => {
                let digit = |shift: u32| u8::try_from((value >> shift) & 0xf).unwrap_or(0) * 0x11;
                Some(Self::rgb(digit(8), digit(4), digit(0)))
            }
            6 => Some(Self::hex(value)),
            _ => None,
        }
    }

    /// `0xAARRGGBB`, what Qt's `QColor::fromRgba` takes.
    pub fn argb(self) -> u32 {
        u32::from_be_bytes([self.a, self.r, self.g, self.b])
    }

    /// WCAG 2 relative luminance, 0 black to 1 white.
    pub fn luminance(self) -> f64 {
        let linear = |channel: u8| {
            let s = f64::from(channel) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    pub fn contrast(self, other: Self) -> f64 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn unit_to_byte(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_form_the_web_ui_writes() {
        for (text, expected) in [
            ("#4d8cff", Some(0xff4d_8cff)),
            ("#1af", Some(0xff11_aaff)),
            ("rgb(77, 140, 255)", Some(0xff4d_8cff)),
            ("rgba(77, 140, 255, 0.5)", Some(0x804d_8cff)),
            ("138 149 170 0.25", Some(0x408a_95aa)),
            ("27 30 35", Some(0xff1b_1e23)),
            ("", None),
            ("#12345", None),
            ("#+12345", None),
            ("300 0 0", None),
            ("red", None),
            ("1 2 3 1 5", None),
        ] {
            assert_eq!(Color::parse(text).map(Color::argb), expected, "{text}");
        }
    }

    #[test]
    fn contrast_follows_wcag() {
        let (black, white) = (Color::hex(0), Color::hex(0xff_ffff));
        assert!((white.contrast(black) - 21.0).abs() < 1e-9);
        assert!((black.contrast(black) - 1.0).abs() < 1e-9);
    }
}
