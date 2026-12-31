// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Readings as text.

use coolercontrol_client::settings::Settings;
use coolercontrol_client::ui_settings::DataType;

/// A narrow no-break space. Unlike a comma or a dot it is never read as a decimal mark.
const DIGIT_GROUP_SEPARATOR: char = '\u{202f}';
/// Four digits stay together, so an ordinary fan speed is never grouped.
const GROUPED_DIGITS_MIN: usize = 5;

/// The units and axis titles, in the web UI's language.
#[derive(Debug, Clone)]
pub struct Texts {
    pub percent: String,
    pub celsius: String,
    pub rpm: String,
    pub mhz: String,
    pub ghz: String,
    pub watts: String,
    pub rpm_axis: String,
    pub krpm_axis: String,
    pub watts_axis: String,
}

/// One of this window's own texts.
pub fn mini_text(settings: &Settings, key: &str, fallback: &str) -> String {
    settings.text(&format!("mini.{key}"), fallback)
}

impl Texts {
    pub fn new(settings: &Settings) -> Self {
        let text = |key: &str, fallback: &str| mini_text(settings, key, fallback);
        Self {
            percent: text("percentUnit", "%"),
            celsius: text("tempUnit", "°C"),
            rpm: text("rpmUnit", "rpm"),
            mhz: text("mhzUnit", "MHz"),
            ghz: text("ghzUnit", "GHz"),
            watts: text("wattUnit", "W"),
            rpm_axis: text("rpmAxis", "rpm / MHz"),
            krpm_axis: text("krpmAxis", "krpm / GHz"),
            watts_axis: text("wattsAxis", "watts"),
        }
    }

    pub fn percent_axis(&self) -> String {
        format!("{}  /  {}", self.percent, self.celsius)
    }

    /// `rpm_unit` is what an rpm value really is, when it is something else.
    pub fn reading(
        &self,
        kind: DataType,
        value: f64,
        precision: f64,
        rpm_unit: Option<&str>,
    ) -> String {
        format!(
            "{} {}",
            number(kind, value, precision),
            self.unit(kind, precision, rpm_unit)
        )
    }

    pub fn unit<'a>(
        &'a self,
        kind: DataType,
        precision: f64,
        rpm_unit: Option<&'a str>,
    ) -> &'a str {
        match kind {
            DataType::Temp => &self.celsius,
            DataType::Rpm => rpm_unit.unwrap_or(&self.rpm),
            DataType::Freq if precision > 1.0 => &self.ghz,
            DataType::Freq => &self.mhz,
            DataType::Watts => &self.watts,
            DataType::Duty | DataType::Load | DataType::Unknown => &self.percent,
        }
    }
}

impl Default for Texts {
    fn default() -> Self {
        Self::new(&Settings::default())
    }
}

/// Only frequencies follow the precision setting. Fan speeds are always in full.
pub fn number(kind: DataType, value: f64, precision: f64) -> String {
    group_digits(&match kind {
        DataType::Temp | DataType::Watts => format!("{value:.1}"),
        DataType::Freq if precision > 1.0 => format!("{:.2}", value / precision),
        _ => format!("{value:.0}"),
    })
}

/// 438300 reads 438 300.
pub fn group_digits(number: &str) -> String {
    let (integer, fraction) = match number.split_once('.') {
        Some((integer, _)) => number.split_at(integer.len()),
        None => (number, ""),
    };
    let digits = integer.trim_start_matches('-');
    if digits.len() < GROUPED_DIGITS_MIN {
        return number.to_owned();
    }
    let mut grouped = integer[..integer.len() - digits.len()].to_owned();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(DIGIT_GROUP_SEPARATOR);
        }
        grouped.push(digit);
    }
    grouped + fraction
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_numbers_are_grouped() {
        for (number, expected) in [
            ("1200", "1200"),
            ("438300", "438\u{202f}300"),
            ("-12345.67", "-12\u{202f}345.67"),
            ("1234567", "1\u{202f}234\u{202f}567"),
            ("0.5", "0.5"),
        ] {
            assert_eq!(group_digits(number), expected);
        }
    }

    #[test]
    fn readings_have_their_units() {
        let texts = Texts::default();
        for (kind, value, precision, rpm_unit, expected) in [
            (DataType::Temp, 45.25, 1.0, None, "45.2 °C"),
            (DataType::Rpm, 1200.0, 1000.0, None, "1200 rpm"),
            (DataType::Rpm, 90.0, 1.0, Some("l/h"), "90 l/h"),
            (DataType::Freq, 5125.0, 1.0, None, "5125 MHz"),
            (DataType::Freq, 5125.0, 1000.0, None, "5.12 GHz"),
            (DataType::Watts, 61.04, 1.0, None, "61.0 W"),
            (DataType::Load, 7.4, 1.0, None, "7 %"),
        ] {
            let text = texts.reading(kind, value, precision, rpm_unit);
            assert_eq!(text, expected);
        }
    }
}
