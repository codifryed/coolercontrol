// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The web UI's themes.

use crate::color::Color;
use coolercontrol_client::ui_settings::UiSettings;
use serde::Deserialize;
use std::collections::BTreeMap;

const SYSTEM: &str = "system";
const CUSTOM: &str = "custom theme";
const DARK: &str = "dark";
/// The web UI's names for the colours below, in their order.
const TOKENS: [&str; 6] = [
    "accent",
    "bgOne",
    "bgTwo",
    "borderOne",
    "textColor",
    "textColorSecondary",
];

/// Copies of `tailwind.config.js` and `themes.ts` in the web UI. A test compares them.
const THEMES: [(&str, [u32; 6]); 24] = [
    (
        "dark",
        [
            0x4d_8cff, 0x1b_1e23, 0x2c_313c, 0x48_4d5a, 0xdc_e1ec, 0x8a_95aa,
        ],
    ),
    (
        "light",
        [
            0x4d_8cff, 0xf5_f6f9, 0xdf_e0e0, 0x3c_454d, 0x49_5057, 0x6c_757d,
        ],
    ),
    (
        "high-contrast-dark",
        [
            0x00_ff00, 0x00_0000, 0x00_0000, 0xff_ffff, 0xff_ffff, 0xff_ffff,
        ],
    ),
    (
        "high-contrast-light",
        [
            0x00_00ff, 0xff_ffff, 0xff_ffff, 0x00_0000, 0x00_0000, 0x00_0000,
        ],
    ),
    (
        "true-black",
        [
            0x4d_8cff, 0x00_0000, 0x12_1212, 0x2e_2e2e, 0xe6_e6e6, 0x9a_9a9a,
        ],
    ),
    (
        "dracula",
        [
            0xbd_93f9, 0x28_2a36, 0x34_3746, 0x44_475a, 0xf8_f8f2, 0x8b_9bd4,
        ],
    ),
    (
        "gruvbox-dark",
        [
            0x83_a598, 0x28_2828, 0x3c_3836, 0x50_4945, 0xeb_dbb2, 0xa8_9984,
        ],
    ),
    (
        "gruvbox-light",
        [
            0x07_6678, 0xfb_f1c7, 0xeb_dbb2, 0xd5_c4a1, 0x3c_3836, 0x7c_6f64,
        ],
    ),
    (
        "one-dark",
        [
            0x61_afef, 0x28_2c34, 0x31_363f, 0x3e_4451, 0xab_b2bf, 0x8b_92a0,
        ],
    ),
    (
        "one-light",
        [
            0x40_78f2, 0xfa_fafa, 0xea_eaeb, 0xd3_d3d4, 0x38_3a42, 0x69_6c77,
        ],
    ),
    (
        "catppuccin-mocha",
        [
            0xcb_a6f7, 0x1e_1e2e, 0x31_3244, 0x45_475a, 0xcd_d6f4, 0xa6_adc8,
        ],
    ),
    (
        "catppuccin-latte",
        [
            0x88_39ef, 0xef_f1f5, 0xe6_e9ef, 0xcc_d0da, 0x4c_4f69, 0x6c_6f85,
        ],
    ),
    (
        "tokyo-night",
        [
            0x7a_a2f7, 0x1a_1b26, 0x24_283b, 0x3b_4261, 0xc0_caf5, 0x9a_a5ce,
        ],
    ),
    (
        "tokyo-night-day",
        [
            0x1e_63c8, 0xe1_e2e7, 0xd4_d6e0, 0xa8_aecb, 0x34_3b58, 0x5a_638c,
        ],
    ),
    (
        "monokai",
        [
            0x66_d9ef, 0x27_2822, 0x32_332c, 0x49_483e, 0xf8_f8f2, 0xa5_9f85,
        ],
    ),
    (
        "nord",
        [
            0x88_c0d0, 0x2e_3440, 0x3b_4252, 0x4c_566a, 0xec_eff4, 0xae_bacf,
        ],
    ),
    (
        "solarized-dark",
        [
            0x26_8bd2, 0x00_2b36, 0x07_3642, 0x58_6e75, 0x93_a1a1, 0x7b_8f8f,
        ],
    ),
    (
        "solarized-light",
        [
            0x1c_6a9e, 0xfd_f6e3, 0xee_e8d5, 0xc9_c2ab, 0x58_6e75, 0x65_7b83,
        ],
    ),
    (
        "hackerman",
        [
            0x82_fb9c, 0x0b_0c16, 0x14_1626, 0x3e_4058, 0xdd_f7ff, 0x82_9dd4,
        ],
    ),
    (
        "solitude",
        [
            0x79_8186, 0x08_0a0b, 0x10_1315, 0x34_3d41, 0xca_cccc, 0x9a_9a9a,
        ],
    ),
    (
        "project-felt-light",
        [
            0x00_66cc, 0xff_ffff, 0xf2_f2f2, 0xe0_e0e0, 0x15_1515, 0x4d_4d4d,
        ],
    ),
    (
        "project-felt-light-high-contrast",
        [
            0x00_3366, 0xff_ffff, 0xf2_f2f2, 0x4d_4d4d, 0x15_1515, 0x38_3838,
        ],
    ),
    (
        "project-felt-dark",
        [
            0xb9_dafc, 0x29_2929, 0x15_1515, 0x4d_4d4d, 0xff_ffff, 0xc7_c7c7,
        ],
    ),
    (
        "project-felt-dark-high-contrast",
        [
            0xb9_dafc, 0x00_0000, 0x15_1515, 0xc7_c7c7, 0xff_ffff, 0xc7_c7c7,
        ],
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub accent: Color,
    pub background: Color,
    /// Raised areas: the toolbar and table heads.
    pub surface: Color,
    pub border: Color,
    pub text: Color,
    pub text_secondary: Color,
}

/// The desktop's own colours, as `system_palette.cpp` reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SystemPalette {
    variant: Option<String>,
    accent: Option<String>,
    tokens: Option<BTreeMap<String, String>>,
}

impl Theme {
    pub fn new(ui: &UiSettings, system: &SystemPalette, high_contrast: bool) -> Self {
        match ui.theme_mode.as_str() {
            SYSTEM => Self::of_system(system, high_contrast),
            CUSTOM => {
                let default = Self::named(DARK);
                Self::from_tokens(|token| Color::parse(ui.custom_theme.get(token)?), &default)
            }
            name => Self::named(name),
        }
    }

    fn of_system(system: &SystemPalette, high_contrast: bool) -> Self {
        let name = match (system.variant.as_deref() == Some("light"), high_contrast) {
            (false, false) => DARK,
            (true, false) => "light",
            (false, true) => "high-contrast-dark",
            (true, true) => "high-contrast-light",
        };
        let stock = Self::named(name);
        if let Some(tokens) = &system.tokens {
            return Self::from_tokens(|token| Color::parse(tokens.get(token)?), &stock);
        }
        let accent = system.accent.as_deref().and_then(Color::parse);
        Self {
            accent: accent.unwrap_or(stock.accent),
            ..stock
        }
    }

    /// A theme from a newer web UI falls back to the dark one, as it does there.
    fn named(name: &str) -> Self {
        let find = |name| THEMES.iter().find(|(id, _)| *id == name);
        let (_, colors) = find(name).or_else(|| find(DARK)).unwrap_or(&THEMES[0]);
        let [accent, background, surface, border, text, text_secondary] = colors.map(Color::hex);
        Self {
            accent,
            background,
            surface,
            border,
            text,
            text_secondary,
        }
    }

    fn from_tokens(token: impl Fn(&str) -> Option<Color>, default: &Self) -> Self {
        let [accent, background, surface, border, text, text_secondary] = TOKENS.map(token);
        Self {
            accent: accent.unwrap_or(default.accent),
            background: background.unwrap_or(default.background),
            surface: surface.unwrap_or(default.surface),
            border: border.unwrap_or(default.border),
            text: text.unwrap_or(default.text),
            text_secondary: text_secondary.unwrap_or(default.text_secondary),
        }
    }

    pub fn is_dark(&self) -> bool {
        self.background.luminance() <= 0.4
    }

    /// Text on the accent colour: the theme's own colours where they can be read (WCAG AA).
    pub fn on_accent(&self) -> Color {
        let best = |a: Color, b: Color| {
            if self.accent.contrast(a) >= self.accent.contrast(b) {
                a
            } else {
                b
            }
        };
        let own = best(self.text, self.background);
        if self.accent.contrast(own) >= 4.5 {
            own
        } else {
            best(Color::rgb(255, 255, 255), Color::rgb(0, 0, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::ops::Not;
    use std::path::Path;

    fn ui(json: &str) -> UiSettings {
        serde_json::from_str(json).unwrap()
    }

    fn palette(json: &str) -> SystemPalette {
        serde_json::from_str(json).unwrap()
    }

    /// The `key: '#rrggbb'` values after `start`, in the order of `keys`.
    fn colors(source: &str, start: &str, keys: [&str; 6]) -> [u32; 6] {
        let theme = source.split_once(start).expect(start).1;
        keys.map(|key| {
            let hex = theme.split_once(&format!("{key}: '#")).expect(key).1;
            u32::from_str_radix(&hex[..6], 16).unwrap()
        })
    }

    #[test]
    fn themes_match_the_web_ui() {
        let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../coolercontrol-ui");
        let installed = fs::read_to_string(web.join("src/shell/themes.ts")).unwrap();
        let built_in = fs::read_to_string(web.join("tailwind.config.js")).unwrap();
        for (id, expected) in THEMES {
            let start = format!("id: '{id}'");
            let found = if installed.contains(&start) {
                colors(&installed, &start, TOKENS)
            } else {
                let name = id
                    .strip_prefix("high-")
                    .map_or(format!("{id}-theme"), |_| id.into());
                colors(
                    &built_in,
                    &format!("name: '{name}'"),
                    [
                        "accent",
                        "'bg-one'",
                        "'bg-two'",
                        "'border-one'",
                        "'text-color'",
                        "'text-color-secondary'",
                    ],
                )
            };
            assert_eq!(found, expected, "{id}");
        }
        let count = installed.matches("variant: 'dark',").count()
            + installed.matches("variant: 'light',").count();
        assert_eq!(count + 4, THEMES.len(), "a theme is missing here");
    }

    #[test]
    fn the_system_theme_follows_the_desktop() {
        let system = ui("{}");
        let theme = |json, contrast| Theme::new(&system, &palette(json), contrast);
        assert_eq!(theme("{}", false), Theme::named("dark"));
        assert_eq!(
            theme(r#"{"variant":"light"}"#, true),
            Theme::named("high-contrast-light")
        );
        let accented = theme(r##"{"variant":"light","accent":"#010203"}"##, false);
        assert_eq!(accented.accent, Color::rgb(1, 2, 3));
        assert_eq!(accented.background, Theme::named("light").background);
        let kde = theme(
            r##"{"variant":"dark","tokens":{"bgOne":"#040506"}}"##,
            false,
        );
        assert_eq!(kde.background, Color::rgb(4, 5, 6));
    }

    #[test]
    fn a_custom_theme_keeps_the_dark_colours_it_does_not_name() {
        let theme = Theme::new(
            &ui(r#"{"themeMode":"custom theme","customTheme":{"bgOne":"250 250 250"}}"#),
            &SystemPalette::default(),
            false,
        );
        assert_eq!(theme.background, Color::rgb(250, 250, 250));
        assert!(theme.is_dark().not());
        assert_eq!(theme.accent, Theme::named("dark").accent);
    }

    #[test]
    fn an_unknown_theme_is_dark() {
        let theme = Theme::new(
            &ui(r#"{"themeMode":"from-tomorrow"}"#),
            &SystemPalette::default(),
            false,
        );
        assert_eq!(theme, Theme::named("dark"));
    }

    #[test]
    fn text_on_the_accent_can_be_read_in_every_theme() {
        for (id, _) in THEMES {
            let theme = Theme::named(id);
            assert!(theme.accent.contrast(theme.on_accent()) >= 4.5, "{id}");
        }
    }
}
