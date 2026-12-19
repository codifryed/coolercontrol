// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The setup guide for AI agents, printed by `coolercontrold agent-guide`.
//!
//! A user's agent can interview them, identify fans, and measure the result, which the wizard
//! cannot. The guide tells it how, over the REST API. It is compiled in so it always matches the
//! API of the daemon that prints it, and so an agent finds it through `--help` with no network.

use std::io::{self, Write};

const GUIDE: &str = include_str!("../resources/agent-guide.md");

/// The generator's tuning data, printed after the guide. Its comments are the reasons behind
/// every generated profile, so the agent reads them from the file the generator runs on and no
/// second copy can drift.
const TUNING: &str = include_str!("../resources/auto_profiles.toml");

const APPENDIX_OPEN: &str = "\n## Appendix: tuning file\n\n```toml\n";
const APPENDIX_CLOSE: &str = "```\n";

/// Stdout rather than the logger: this runs before logging is set up, and the reader is an
/// agent's shell.
pub fn print() {
    // A closed pipe (`agent-guide | head`) is an ordinary way for this command to end, not a
    // failure worth a panic, so a write error just stops the output.
    let _ = write_guide(&mut io::stdout().lock());
}

fn write_guide(out: &mut impl Write) -> io::Result<()> {
    for part in [GUIDE, APPENDIX_OPEN, TUNING, APPENDIX_CLOSE] {
        out.write_all(part.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

    #[test]
    fn printed_guide_ends_with_the_tuning_file() {
        let mut printed = Vec::new();
        write_guide(&mut printed).expect("a buffer takes every write");
        let printed = String::from_utf8(printed).expect("both files are UTF-8");
        assert!(printed.starts_with(GUIDE));
        assert!(printed.ends_with(&format!("{TUNING}{APPENDIX_CLOSE}")));
        assert!(
            TUNING.contains("```").not(),
            "a fence in the tuning file ends the appendix"
        );
        assert!(
            TUNING.ends_with('\n'),
            "the closing fence needs its own line"
        );
        assert!(
            GUIDE.contains("appendix"),
            "the guide must point at the appendix"
        );
    }

    /// The fewest endpoints the guide names. A parser that stopped matching would otherwise
    /// let every check below pass over nothing.
    const ENDPOINT_COUNT_MIN: usize = 25;

    fn named_endpoints(guide: &str) -> Vec<(String, &str)> {
        let mut endpoints = Vec::new();
        // Odd segments of a split on backticks are the code spans.
        for span in guide.split('`').skip(1).step_by(2) {
            let Some((method, path)) = span.split_once(' ') else {
                continue;
            };
            if METHODS.contains(&method).not() {
                continue;
            }
            if path.starts_with('/').not() {
                continue;
            }
            endpoints.push((method.to_lowercase(), path));
        }
        endpoints
    }

    #[test]
    fn named_endpoints_reads_only_method_and_path_spans() {
        let sample = "Call `GET /devices` then `/status`.\n\n```sh\ncurl x\n```\n\nPOST /modes \
                      is prose, `PUT /modes/{mode_uid}/settings` is not, nor is `speed_fixed`.";
        assert_eq!(
            named_endpoints(sample),
            [
                ("get".to_string(), "/devices"),
                ("put".to_string(), "/modes/{mode_uid}/settings"),
            ]
        );
    }

    #[test]
    fn every_named_endpoint_is_served() {
        let spec = serde_json::to_value(crate::api::openapi_spec()).expect("the spec serializes");
        let endpoints = named_endpoints(GUIDE);
        assert!(endpoints.len() >= ENDPOINT_COUNT_MIN);
        for (method, path) in endpoints {
            assert!(
                spec["paths"][path][&method].is_object(),
                "the guide names {method} {path}, which the API does not serve"
            );
        }
    }

    /// An agent holds an access token, never the UI's session.
    #[test]
    fn every_named_endpoint_takes_a_token() {
        let spec = serde_json::to_value(crate::api::openapi_spec()).expect("the spec serializes");
        for (method, path) in named_endpoints(GUIDE) {
            let Some(security) = spec["paths"][path][&method]["security"].as_array() else {
                continue; // No credentials needed.
            };
            assert!(
                security
                    .iter()
                    .any(|requirement| requirement.get("BearerAuth").is_some()),
                "the guide names {method} {path}, which a token cannot reach"
            );
        }
    }

    /// The fewest field names the guide uses. Guards the parser as `ENDPOINT_COUNT_MIN` does.
    const FIELD_COUNT_MIN: usize = 15;

    /// Code spans that are a snake_case name, or a dotted path of them. Every other span is a
    /// value, a command or a constant.
    fn named_fields(guide: &str) -> Vec<&str> {
        let mut fields = Vec::new();
        for span in guide.split('`').skip(1).step_by(2) {
            let is_path = span
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.');
            if is_path.not() || span.contains('_').not() {
                continue;
            }
            fields.extend(span.split('.').filter(|segment| segment.contains('_')));
        }
        fields
    }

    #[test]
    fn named_fields_reads_only_snake_case_spans() {
        let sample = "Read `speed_options.min_duty`, `info.channels`, `stress-ng`, `CC_TOKEN`, \
                      `{\"speed_fixed\": 50}` and `GET /devices/{device_uid}`.";
        assert_eq!(named_fields(sample), ["speed_options", "min_duty"]);
    }

    /// The guide tells the agent to take field names from the spec, so a renamed field must
    /// fail here rather than mislead the agent.
    #[test]
    fn every_named_field_is_in_the_spec() {
        let spec = serde_json::to_string(&crate::api::openapi_spec()).expect("the spec serializes");
        let fields = named_fields(GUIDE);
        assert!(fields.len() >= FIELD_COUNT_MIN);
        for field in fields {
            assert!(
                spec.contains(&format!("\"{field}\"")),
                "the guide names the field {field}, which the API spec lacks"
            );
        }
    }

    #[test]
    fn guide_names_the_spec_command_and_generate_values() {
        assert!(GUIDE.contains("coolercontrold openapi"));
        for value in [
            "CpuCooler",
            "GpuFan",
            "AioRadiator",
            "AioPump",
            "CaseIntake",
            "CaseExhaust",
            "LaptopFan",
            "Silent",
            "Balanced",
            "Performance",
            "Positive",
            "Negative",
            "Neutral",
        ] {
            assert!(GUIDE.contains(&format!("`{value}`")), "{value} is missing");
        }
    }
}
