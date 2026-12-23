# Deprecations

Registry of temporary backward-compatibility code, in two tables.

## Downgrade shims

Code kept only so a recent stable release can still run after a downgrade. Shim sites the compiler
cannot flag on removal are marked with a `// DOWNGRADE-COMPAT(added X.Y.0, remove X.Y+2.0): why.`
comment pointing here.

Policy: a change that stops writing a field which an older daemon hard-requires from persisted state
(config.toml, modes.json) keeps writing that field as a no-op for 2 minor releases. See
`coolercontrold/RUST_STYLE.md` (Downgrade Compatibility) for the convention and `RELEASING.md` for
the removal checklist.

| What                                                                                                                                                                                                   | Where                      | Added | Remove |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------- | ----- | ------ |
| Custom sensor `offset` as a whole number: 5.0.x requires one; written where 5.0.x computes the same value. Not shimmed: 5.0.x refuses a config holding a `Sum` mix or a `channel_source` sensor source | `daemon/src/config.rs`     | 5.1.0 | 5.3.0  |
| Alert `channel_source` single-source field: 5.1.x requires it in alerts.json; written as `channel_sources[0]`. Extends the 5.0.0 shim one release, since 5.2.0 is the first release that only reads it | `daemon/src/alerts.rs`     | 5.2.0 | 5.3.0  |
| Access-token argon2 `hash` field: 5.1.x requires a string but reads it only for a token without a `digest`; written as `""` when absent                                                                | `daemon/src/auth/token.rs` | 5.2.0 | 5.3.0  |

## Deprecated inputs

Older flags, environment variables, config keys, API endpoints and response fields a newer form
supersedes, still supported until their Remove version. Each site the compiler cannot flag on
removal is marked with a `// DEPRECATED(added X.Y.0, remove A.B.0): why.` comment pointing here. A
user-facing notice names the Remove version wherever the daemon can give one.

| What                                                                                                                                                                                              | Where                                                                               | Added | Remove |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- | ----- | ------ |
| `--backup` / `-b` flag: superseded by the `backup` subcommand; warns when used                                                                                                                    | `daemon/src/main.rs`                                                                | 5.0.0 | 5.4.0  |
| `COOLERCONTROL_LOG` env var: superseded by `CC_LOG`, honored only when `CC_LOG` is unset; warns when used                                                                                         | `daemon/src/main.rs`, `daemon/src/logger.rs`, `daemon/src/env_vars.rs`              | 2.2.2 | 5.4.0  |
| `PUT /thinkpad-fan-control` endpoint and `thinkpad_fan_control` device field: superseded by `PUT /devices/{device_uid}/fan-control-toggle` and `fan_control_toggle`; the endpoint warns when used | `daemon/src/api/router.rs`, `daemon/src/api/devices.rs`, `daemon/src/device/mod.rs` | 5.3.0 | 5.5.0  |
