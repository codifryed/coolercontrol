// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The daemon's man page, printed by the hidden `coolercontrold man`.
//!
//! Built from the same clap definition as `--help`, so the two cannot disagree. The page is
//! checked in at `packaging/man/coolercontrold.8`, where distro packages pick it up, and
//! `make man` regenerates it.

use std::io::{self, Write};
use std::ops::Not;

use clap::{Arg, Command};
use clap_mangen::Man;
use roff::{bold, italic, roman, Inline, Roff};

const MAN_SECTION: &str = "8";
const DOCS_URL: &str = "https://docs.coolercontrol.org";

pub fn print(cmd: Command) {
    let _ = write_page(cmd, &mut io::stdout().lock());
}

/// One page for the whole CLI. `clap_mangen` on its own writes a page per subcommand and has
/// the main page refer to them, and packages install a single file.
fn write_page(cmd: Command, out: &mut impl Write) -> io::Result<()> {
    // The `help` subcommand only repeats `--help`.
    let mut cmd = cmd.disable_help_subcommand(true);
    cmd.build();
    let commands = commands_section(&cmd);
    let man = Man::new(cmd).section(MAN_SECTION);
    man.render_title(out)?;
    man.render_name_section(out)?;
    man.render_synopsis_section(out)?;
    man.render_options_section(out)?;
    commands.to_writer(out)?;
    see_also_section().to_writer(out)?;
    man.render_version_section(out)?;
    man.render_authors_section(out)
}

/// Every visible subcommand, each with its own arguments nested under it.
fn commands_section(cmd: &Command) -> Roff {
    let mut roff = Roff::new();
    roff.control("SH", ["COMMANDS"]);
    for sub in cmd.get_subcommands().filter(|sub| sub.is_hide_set().not()) {
        roff.control("TP", []);
        roff.text([bold(sub.get_name().to_owned())]);
        roff.text([roman(about_of(sub))]);
        let args: Vec<&Arg> = sub.get_arguments().filter(|arg| is_listed(arg)).collect();
        if args.is_empty() {
            continue;
        }
        roff.control("RS", []);
        for arg in args {
            roff.control("TP", []);
            roff.text(arg_tag(arg));
            roff.text([roman(arg_help(arg))]);
        }
        roff.control("RE", []);
    }
    roff
}

fn see_also_section() -> Roff {
    let mut roff = Roff::new();
    roff.control("SH", ["SEE ALSO"]);
    roff.text([bold("coolercontrol"), roman(format!("(1), {DOCS_URL}"))]);
    roff
}

fn about_of(cmd: &Command) -> String {
    cmd.get_about().map(ToString::to_string).unwrap_or_default()
}

/// `--help` is the same on every subcommand, so it is left to the main OPTIONS section.
fn is_listed(arg: &Arg) -> bool {
    arg.is_hide_set().not() && arg.get_id() != "help"
}

/// The argument as typed: `-y, --yes`, `--output PATH` or `[SOURCE]`.
fn arg_tag(arg: &Arg) -> Vec<Inline> {
    let value = arg.get_value_names().map_or_else(
        || arg.get_id().as_str().to_uppercase(),
        |names| {
            names
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        },
    );
    let Some(long) = arg.get_long() else {
        let tag = if arg.is_required_set() {
            value
        } else {
            format!("[{value}]")
        };
        return vec![italic(tag)];
    };
    let mut tag = Vec::with_capacity(4);
    if let Some(short) = arg.get_short() {
        tag.extend([bold(format!("-{short}")), roman(", ")]);
    }
    tag.push(bold(format!("--{long}")));
    if arg.get_action().takes_values() {
        tag.extend([roman(" "), italic(value)]);
    }
    tag
}

fn arg_help(arg: &Arg) -> String {
    let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
    let defaults: Vec<_> = arg
        .get_default_values()
        .iter()
        .map(|value| value.to_string_lossy())
        .collect();
    // A flag's default is always "false", which says nothing.
    if defaults.is_empty() || arg.get_action().takes_values().not() {
        return help;
    }
    format!("{help} [default: {}]", defaults.join(" "))
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn page() -> String {
        let mut out = Vec::new();
        write_page(crate::Args::command(), &mut out).expect("a Vec takes every write");
        String::from_utf8(out).expect("the page is UTF-8")
    }

    /// Goal: the single page is the whole CLI reference, so it has to carry every command a
    /// user can run and none of the internal ones.
    /// Method: look for each subcommand's name as a bold entry in the rendered page.
    #[test]
    fn page_lists_visible_commands_only() {
        let page = page();
        let cmd = crate::Args::command();
        let mut visible = 0;
        for sub in cmd.get_subcommands() {
            let entry = format!("\\fB{}\\fR\n", sub.get_name().replace('-', "\\-"));
            assert_eq!(
                page.contains(&entry),
                sub.is_hide_set().not(),
                "{}",
                sub.get_name()
            );
            visible += usize::from(sub.is_hide_set().not());
        }
        assert!(visible >= 8, "only {visible} visible commands");
    }

    /// Goal: a subcommand's own flags are in the page, since no per-command page exists.
    /// Method: check a flag with a value, a flag with a default, and a positional.
    #[test]
    fn page_carries_subcommand_arguments() {
        let page = page();
        assert!(page.contains("\\fB\\-\\-output\\fR \\fIPATH\\fR"), "{page}");
        assert!(page.contains("[default: "), "{page}");
        assert!(page.contains("\\fI[SOURCE]\\fR"), "{page}");
    }

    /// Repo-root page, relative to this crate. The freshness test skips where it is absent.
    #[cfg(feature = "gated-tests")]
    const PAGE_PATH: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/man/coolercontrold.8"
    );

    /// Goal: catch a stale checked-in man page. It is a release artifact that packages install,
    /// and it sat unchanged from 3.0.2 to 5.1 before this test existed.
    /// Method: render the page and compare it to the file.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn checked_in_man_page_is_current() {
        let Ok(checked_in) = std::fs::read_to_string(PAGE_PATH) else {
            return; // Not a full checkout.
        };
        assert!(
            checked_in == page(),
            "packaging/man/coolercontrold.8 is out of date. Regenerate it with `make man`."
        );
    }
}
