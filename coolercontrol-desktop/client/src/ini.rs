// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reads the INI dialect `QSettings` writes. Reading only: the window is the one writer.

use std::collections::BTreeMap;
use std::iter::Peekable;
use std::ops::Not;
use std::str::Chars;

const GENERAL_SECTION: &str = "General";
const BYTE_ARRAY_PREFIX: &str = "@ByteArray(";

/// Keys as `QSettings` names them, `group/key`.
pub fn parse(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let mut prefix = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            prefix = match section {
                GENERAL_SECTION => String::new(),
                // How a group that is really called "General" is told apart.
                "%General" => format!("{GENERAL_SECTION}/"),
                _ => format!("{}/", unescape_key(section)),
            };
        } else if let Some((key, value)) = line.split_once('=') {
            values.insert(
                format!("{prefix}{}", unescape_key(key.trim())),
                plain_value(&unescape_value(value.trim())),
            );
        }
    }
    values
}

fn unescape_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push('/'),
            '%' => {
                let digits = if chars.next_if_eq(&'U').is_some() {
                    4
                } else {
                    2
                };
                let code = take_radix(&mut chars, 16, digits);
                out.extend(code.and_then(char::from_u32));
            }
            _ => out.push(c),
        }
    }
    out
}

fn unescape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut quoted = false;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = quoted.not(),
            // An unquoted semicolon starts a comment.
            ';' if quoted.not() => break,
            '\\' => out.extend(unescape_char(&mut chars)),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_char(chars: &mut Peekable<Chars>) -> Option<char> {
    if chars.peek().is_some_and(char::is_ascii_digit) {
        return take_radix(chars, 8, usize::MAX).and_then(char::from_u32);
    }
    match chars.next()? {
        'a' => Some('\u{7}'),
        'b' => Some('\u{8}'),
        'f' => Some('\u{c}'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\u{b}'),
        // Greedy on purpose: Qt escapes any hex digit that follows such a code.
        'x' => take_radix(chars, 16, usize::MAX).and_then(char::from_u32),
        other => Some(other),
    }
}

fn take_radix(chars: &mut Peekable<Chars>, radix: u32, max_digits: usize) -> Option<u32> {
    let mut code: Option<u32> = None;
    for _ in 0..max_digits {
        let Some(digit) = chars.peek().and_then(|c| c.to_digit(radix)) else {
            break;
        };
        chars.next();
        // Shift the digits so far one place to the left, then add the new one.
        code = Some(code.unwrap_or(0).wrapping_mul(radix).wrapping_add(digit));
    }
    code
}

/// Drops the type wrapper. Bytes come out one per char, which is exact for the ASCII ones read here.
fn plain_value(value: &str) -> String {
    if let Some(bytes) = value
        .strip_prefix(BYTE_ARRAY_PREFIX)
        .and_then(|v| v.strip_suffix(')'))
    {
        return bytes.to_owned();
    }
    match value.strip_prefix("@@") {
        Some(rest) => format!("@{rest}"),
        None => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written by `QSettings` itself (Qt 6.12), not by hand.
    const QT_FILE: &str = include_str!("../tests/qsettings.conf");

    #[test]
    fn reads_what_qt_wrote() {
        let values = parse(QT_FILE);
        for (key, expected) in [
            ("daemonAddress", "nas.local"),
            ("daemonSSLEnabled", "true"),
            ("zoomFactor", "1.25"),
            ("daemonAccessTokens/nas.local:11987", "cc_example"),
            ("daemonAccessTokens/[::1]:11987", "cc_example_v6"),
            ("tlsPins/nas.local:11987", "aa:bb:0c"),
            ("translations/tray.show", "&Показать"),
            (
                "translations/tray.quit",
                "&Quitter\tl’app, \"vite\"; a=b \\ fin",
            ),
            ("translations/ctl", "\u{1}bc @"),
            ("translations/at", "@home"),
            ("translations/lead", " padded "),
            ("daemonConnections/size", "2"),
            ("daemonConnections/2/name", "Büro 100%"),
            ("daemonConnections/1/name", ""),
        ] {
            assert_eq!(values.get(key).map(String::as_str), Some(expected), "{key}");
        }
    }

    #[test]
    fn a_broken_file_keeps_the_readable_lines() {
        let values = parse("[General]\nnonsense\ndaemonPort=12\\\n[half\ncut=\"off");
        assert_eq!(values.get("daemonPort").map(String::as_str), Some("12"));
        assert_eq!(values.get("cut").map(String::as_str), Some("off"));
    }
}
