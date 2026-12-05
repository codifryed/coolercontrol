// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::env;
use std::ops::Not;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use crate::alerts::AlertController;
use crate::config::Config;
use crate::device::{Device, DeviceType, DeviceUID};
use crate::engine::main::Engine;
use crate::modes::ModeController;
use crate::repositories::cpu::cpu_repo::CpuRepo;
use crate::repositories::gpu::gpu_repo::GpuRepo;
use crate::repositories::hwmon::hwmon_repo::HwmonRepo;
use crate::repositories::liquidctl::liquidctl_repo::LiquidctlRepo;
use crate::repositories::repository::{
    DeviceList, DeviceLock, InitError, Repositories, RepositoriesBuilder,
};
use crate::repositories::service_plugin::plugin_controller::PluginController;
use crate::repositories::service_plugin::service_plugin_repo::ServicePluginRepo;
use anyhow::{anyhow, Error, Result};
use clap::{CommandFactory, Parser};
#[cfg(target_arch = "x86_64")]
use log::debug;
use log::{error, info, warn};
use nix::unistd::Uid;
use repositories::custom_sensors_repo::CustomSensorsRepo;
use repositories::repository::Repository;
use tokio_util::sync::CancellationToken;

mod affinity;
mod agent_guide;
mod alerts;
// Gated: allocation counts depend on the toolchain and optimizer.
#[cfg(all(test, feature = "gated-tests"))]
mod alloc_count;
mod api;
mod auth;
mod backup;
mod calibration;
mod cc_fs;
mod config;
mod config_health;
mod config_validate;
mod device;
mod diagnostics;
mod engine;
mod env_vars;
mod events;
mod grpc_api;
mod hashutil;
mod listeners;
mod log_writer;
mod logger;
mod main_loop;
mod malloc_threshold;
mod man_page;
mod modes;
mod open_files;
mod overrides;
mod paths;
#[cfg(all(test, feature = "gated-tests"))]
mod property;
// Only the gated property tests use this dev-dependency. Named here, so cargo does not call it
// unused in builds without `gated-tests`.
#[cfg(all(test, not(feature = "gated-tests")))]
use proptest as _;
mod repositories;
mod rt;
mod sensors_conf;
mod setting;
mod sidecar;
mod watchdog;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

///
/// Environment Variable: log level
///
/// # Example
/// ```
/// COOLERCONTROL_LOG=DEBUG coolercontrold
/// ```
const ENV_LOG: &str = "COOLERCONTROL_LOG";

/// Environment Variable: log level (short form)
/// Takes a valid upper-case log level
///
/// # Example
/// ```
/// CC_LOG=DEBUG coolercontrold
/// ```
const ENV_CC_LOG: &str = "CC_LOG";

/// Environment Variable: API Port to listen on
/// Takes a valid port string
///
/// # Example
/// ```
/// CC_PORT=11987 coolercontrold
/// ```
const ENV_PORT: &str = "CC_PORT";

/// Environment Variable: API IPv4 to listen on
/// Takes a valid IPv4 String
///
/// # Example
/// ```
/// CC_HOST_IP4=127.0.0.1 coolercontrold
/// ```
const ENV_HOST_IP4: &str = "CC_HOST_IP4";

/// Environment Variable: API IPv6 to listen on
/// Takes a valid IPv6 String
///
/// # Example
/// ```
/// CC_HOST_IP6=::1 coolercontrold
/// ```
const ENV_HOST_IP6: &str = "CC_HOST_IP6";

/// Environment Variable: Disable TLS/SSL for the REST API.
/// Takes one of: [`1`, `0`, `ON`, `on`, `OFF`, `off`]
///
/// # Example
/// ```
/// CC_TLS=OFF coolercontrold
/// ```
const ENV_TLS: &str = "CC_TLS";

/// Environment Variable: Override the path to the TLS certificate file.
/// Takes a file path string.
///
/// # Example
/// ```
/// CC_CERT_PATH=/etc/coolercontrol/custom.crt coolercontrold
/// ```
const ENV_CERT_PATH: &str = "CC_CERT_PATH";

/// Environment Variable: Override the path to the TLS private key file.
/// Takes a file path string.
///
/// # Example
/// ```
/// CC_KEY_PATH=/etc/coolercontrol/custom.key coolercontrold
/// ```
const ENV_KEY_PATH: &str = "CC_KEY_PATH";

/// Environment Variable: To disable dbus integration (sleep listener)
/// Takes one of: [`1`, `0`, `ON`, `on`, `OFF`, `off`]
///
/// # Example
/// ```
/// CC_DBUS=ON coolercontrold
/// ```
const ENV_DBUS: &str = "CC_DBUS";

/// Environment Variable: To disable device change listener (netlink uevent monitoring)
/// Takes one of: [`1`, `0`, `ON`, `on`, `OFF`, `off`]
///
/// # Example
/// ```
/// CC_DEVICE_EVENTS=OFF coolercontrold
/// ```
const ENV_DEVICE_EVENTS: &str = "CC_DEVICE_EVENTS";

/// Environment Variable: To disable Super-I/O sensor auto-detection
/// Takes one of: [`1`, `0`, `ON`, `on`, `OFF`, `off`]
///
/// # Example
/// ```
/// CC_SENSORS_DETECT=OFF coolercontrold
/// ```
#[cfg(target_arch = "x86_64")]
const ENV_SENSORS_DETECT: &str = "CC_SENSORS_DETECT";

/// Environment Variable: To disable service manager integration
/// Takes one of: [`1`, `0`, `ON`, `on`, `OFF`, `off`]
///
/// # Example
/// ```
/// CC_SERVICE_MANAGER=ON coolercontrold
/// ```
const ENV_SERVICE_MANAGER: &str = "CC_SERVICE_MANAGER";

/// Environment Variable: To disable NVML integration
/// Takes one of: [`1`, `0`, `ON`, `on`, `OFF`, `off`]
///
/// # Example
/// ```
/// CC_NVML=ON coolercontrold
/// ```
const ENV_NVML: &str = "CC_NVML";

/// Environment Variable: No longer has an effect. It chose the compio runtime's reactor backend;
/// the tokio runtime always uses epoll. Still named so a unit file that sets it gets a note.
///
/// # Example
/// ```
/// CC_RUNTIME_DRIVER=epoll coolercontrold
/// ```
const ENV_RUNTIME_DRIVER: &str = "CC_RUNTIME_DRIVER";

/// Environment Variable: Override the configuration directory path
/// Takes a directory path string. Defaults to `/etc/coolercontrol`.
///
/// # Example
/// ```
/// CC_CONFIG_DIR=/opt/coolercontrol coolercontrold
/// ```
pub const ENV_CONFIG_DIR: &str = "CC_CONFIG_DIR";

/// Environment Variable: Override the plugins directory path
/// Takes a directory path string. Defaults to `/var/lib/coolercontrol/plugins`.
///
/// # Example
/// ```
/// CC_PLUGINS_DIR=/opt/coolercontrol/plugins coolercontrold
/// ```
pub const ENV_PLUGINS_DIR: &str = "CC_PLUGINS_DIR";

/// Environment Variable: Override the data directory path
/// Takes a directory path string. Defaults to `/var/lib/coolercontrol`.
///
/// # Example
/// ```
/// CC_DATA_DIR=/etc/coolercontrol coolercontrold
/// ```
pub const ENV_DATA_DIR: &str = "CC_DATA_DIR";

/// Environment Variable: Override the directory the active service manager writes
/// plugin unit/script files to. Takes an absolute directory path string. Defaults to
/// the service manager's own directory: `/etc/systemd/system` or `/etc/init.d`.
///
/// Distros that manage `/etc` declaratively mount it read only (NixOS), so the default
/// cannot be written. Point this at a writable directory the manager also reads.
///
/// # Example
/// ```
/// CC_SERVICE_DIR=/run/systemd/system coolercontrold
/// ```
pub const ENV_SERVICE_DIR: &str = "CC_SERVICE_DIR";

type Repos = Rc<Repositories>;
type AllDevices = Rc<HashMap<DeviceUID, DeviceLock>>;

/// Returns true when the given env var explicitly disables a feature
/// (set to "0" or "off"). Returns false when unset or set to any other value.
#[cfg(target_arch = "x86_64")]
fn is_env_disabled(env_var: &str) -> bool {
    let Ok(value) = env::var(env_var) else {
        return false;
    };
    if let Ok(num) = value.parse::<u8>() {
        return num == 0;
    }
    value.trim().eq_ignore_ascii_case("off")
}

/// A program to control your cooling devices
#[allow(clippy::struct_excessive_bools)]
#[derive(Parser, Debug)]
#[command(author, about, version, long_about = None)]
struct Args {
    /// Enable debug output
    #[arg(long)]
    debug: bool,

    /// Print detected system information
    #[arg(long, short)]
    system_info: bool,

    /// Deprecated: use the `backup` subcommand. Runs a backup with defaults.
    #[arg(long, short, hide = true)]
    backup: bool,

    /// Reset the UI password to the default
    #[arg(long)]
    reset_password: bool,

    /// Force use of CLI tools instead of NVML for Nvidia GPU monitoring and control
    #[arg(long)]
    nvidia_cli: bool,

    /// Delete and recreate the plugin user on startup
    #[arg(long)]
    reset_plugin_user: bool,

    #[command(subcommand)]
    command: Option<SubCommands>,
}

impl Args {
    /// Whether to log the System Info banner. A real daemon start wants it, as do
    /// the commands whose purpose is to report system state (`--system-info`,
    /// `detect`). The config maintenance one-shots (backup/restore/list/check,
    /// password reset) only add noise, so they skip it.
    fn wants_system_info_banner(&self) -> bool {
        if self.system_info {
            return true;
        }
        match &self.command {
            Some(SubCommands::Detect { .. }) => true,
            Some(_) => false,
            None => (self.backup || self.reset_password).not(),
        }
    }
}

/// `coolercontrold` uses a single-threaded asynchronous runtime. It uses a structured concurrency
/// model for consistent and efficient performance while concurrently handling varying device
/// latencies.
#[allow(clippy::too_many_lines)] // Entry point with linear startup orchestration.
fn main() -> Result<()> {
    malloc_threshold::pin();
    let cmd_args: Args = Args::parse();
    // Outside the runtime: GPU stress builds its own, which tokio refuses to nest.
    handle_non_root_commands(&cmd_args)?;
    let result = rt::runtime(async {
        let run_token = setup_termination_signals();
        // The Tokio sidecar hosts everything that needs a Tokio reactor (REST/gRPC servers, the dbus
        // sleep listener, the service-plugin tonic transport). Started early so it exists before
        // device-repo init. Its own token is cancelled only after `shutdown(repos)` (not on
        // `run_token`), so transports the repos round-trip during shutdown stay alive long enough.
        let sidecar_token = CancellationToken::new();
        let sidecar = sidecar::Sidecar::start(sidecar_token.clone());
        // Publish the sidecar handle process-wide so reactor-bound work (process spawning, the
        // auth/token/liqctld/service-plugin transports) can reach it without threading a handle.
        sidecar::install_global(sidecar.handle());
        // Read ahead of the full config load so the level applies from the first log line.
        let debug_logging_setting = Config::read_debug_logging_setting().await;
        let log_buf_handle =
            logger::setup_logging(&cmd_args, debug_logging_setting, run_token.clone()).await?;
        verify_is_root()?;
        open_files::raise_limit();
        handle_detect_command(&cmd_args);
        // Backup/restore/check/list run before config load so they work even on a broken config.
        handle_config_commands(&cmd_args).await?;
        remove_stale_tmp_files().await;
        // Before anything reads the config, so the restored files are what loads.
        backup::apply_pending_restore(paths::config_dir(), paths::backups_dir()).await;
        // Judged once, before any loader or device is touched.
        let config_health = Rc::new(config_validate::check_health(paths::config_dir()).await);
        config_health.log();
        // Before the daemon writes any config file, so the backup holds them as left.
        let auto_backups = Rc::new(backup::AutoBackups::new(
            paths::config_dir(),
            paths::backups_dir(),
        ));
        auto_backups.at_startup().await;
        let safe_mode = config_health.safe_mode();
        if safe_mode {
            warn!(
                "Starting in safe mode: no saved settings are applied and no settings can be \
                changed until the invalid file is repaired and the daemon restarted."
            );
        }
        // With an invalid config file the daemon runs on defaults and touches no device.
        let config_usable = config_health.problem_at(paths::config_file()).is_none();
        let config = Rc::new(
            Config::load_config_file(Rc::clone(&config_health), Rc::clone(&auto_backups)).await?,
        );
        parse_cmd_args(&cmd_args).await?;
        if config_usable {
            prepare_config_file(&config).await?;
        }
        paths::ensure_data_dir().await?;
        // admin uses `sidecar_fs`, which the auth subsystem awaits on the sidecar, so run it
        // there. The hash is unused here: loading it resets a stored file's permissions to 0600.
        sidecar::handle().run(auth::admin::load_passwd).await??;

        // The startup pause below is covered by TimeoutStartSec: systemd does
        // not start the watchdog until READY.
        let watchdog = Rc::new(watchdog::Watchdog::init());
        let detection_results = if config_usable {
            pause_before_startup(&config).await?;
            run_sensors_detection(&config).await
        } else {
            None
        };
        rt::log_ignored_driver_override();
        let hardware_support = Rc::new(
            diagnostics::support::HardwareSupportController::init(
                detection_results,
                cc_detect::DETECTION_SUPPORTED,
            )
            .await,
        );
        hardware_support.log_findings();

        let sensors_conf = Rc::new(load_sensors_conf(&config).await);
        let overrides_controller = Rc::new(
            overrides::OverridesController::init()
                .await
                .with_sensors_conf(sensors_conf)
                .with_backups(auto_backups),
        );
        // Before the device workers start, which go beside the main thread's CPU.
        affinity::pin_main_thread().await?;
        let (repos, custom_sensors_repo, plugin_controller, api_up_token, lc_repo) =
            if config_usable {
                initialize_device_repos(
                    &config,
                    &cmd_args,
                    run_token.clone(),
                    Rc::clone(&overrides_controller),
                    Rc::clone(&hardware_support),
                )
                .await?
            } else {
                no_device_repos(&config, Rc::clone(&overrides_controller)).await?
            };
        // Devices may be initialized from here on, so every exit goes through `shutdown`.
        let run_result = run_daemon(DaemonParts {
            config: Rc::clone(&config),
            config_health: Rc::clone(&config_health),
            config_usable,
            safe_mode,
            repos: Rc::clone(&repos),
            custom_sensors_repo,
            plugin_controller,
            api_up_token,
            lc_repo,
            overrides_controller: Rc::clone(&overrides_controller),
            hardware_support: Rc::clone(&hardware_support),
            log_buf_handle,
            watchdog: Rc::clone(&watchdog),
            run_token: run_token.clone(),
        })
        .await
        .inspect_err(|err| {
            error!("The daemon failed: {err}");
        });
        // all tasks from the main scope must have completed by this point.
        watchdog::notify_stopping().await;
        let shutdown_result = shutdown(repos, config).await;
        // Repos have finished their shutdown (incl. any sidecar round-trips like the service-plugin
        // gRPC shutdown), so the sidecar can now be torn down and joined (bounded, force-exit).
        sidecar_token.cancel();
        sidecar.join();
        // A failed run exits non-zero, so the service manager sees it.
        run_result.and(shutdown_result)
    });
    // Lines still queued for the journal or stderr would go with the process.
    log::logger().flush();
    result
}

/// What the startup built before the first device may be initialized, for `run_daemon`.
struct DaemonParts {
    config: Rc<Config>,
    config_health: Rc<config_health::ConfigHealth>,
    config_usable: bool,
    safe_mode: bool,
    repos: Repos,
    custom_sensors_repo: Rc<CustomSensorsRepo>,
    plugin_controller: Rc<PluginController>,
    api_up_token: CancellationToken,
    lc_repo: Option<Rc<LiquidctlRepo>>,
    overrides_controller: Rc<overrides::OverridesController>,
    hardware_support: Rc<diagnostics::support::HardwareSupportController>,
    log_buf_handle: logger::LogBufHandle,
    watchdog: Rc<watchdog::Watchdog>,
    run_token: CancellationToken,
}

/// Builds the controllers on the device repos, starts the API and runs the main loop until
/// the daemon is told to stop. `main` shuts the repos down afterwards, whatever this returns.
#[allow(clippy::too_many_lines)] // Linear startup orchestration.
async fn run_daemon(parts: DaemonParts) -> Result<()> {
    let DaemonParts {
        config,
        config_health,
        config_usable,
        safe_mode,
        repos,
        custom_sensors_repo,
        plugin_controller,
        api_up_token,
        lc_repo,
        overrides_controller,
        hardware_support,
        log_buf_handle,
        watchdog,
        run_token,
    } = parts;
    let all_devices = create_devices_map(&repos).await;
    config.create_device_list(&all_devices);
    overrides_controller.capture_detected_names(&all_devices, &config);
    let calibration_store = Rc::new(
        calibration::CalibrationStore::init(
            Rc::clone(&overrides_controller),
            &config_health,
            config.auto_backups(),
        )
        .await?,
    );
    let fan_state_map = Rc::new(calibration::FanStateMap::new());
    let engine = Rc::new(Engine::new(
        Rc::clone(&all_devices),
        &repos,
        Rc::clone(&config),
        calibration_store,
        fan_state_map,
        Rc::clone(&overrides_controller),
    ));
    let power_profiles =
        listeners::power_profile::PowerProfiles::new(config.get_power_profile_modes());
    let mode_controller = Rc::new(
        ModeController::init(
            Rc::clone(&config),
            Rc::clone(&all_devices),
            Rc::clone(&engine),
            power_profiles.clone(),
        )
        .await?,
    );

    moro_local::async_scope!(|main_scope| -> Result<()> {
        async {
            // Spawn saved-device-setting application concurrently
            // with API/server init so a slow device cannot block
            // the UI/API from coming online. Settings flow into
            // the engine as they apply; the main loop picks them
            // up on the next tick once each is scheduled.
            let mode_controller_for_boot = Rc::clone(&mode_controller);
            // Lets the power profile listener hold its startup Mode back until
            // the saved settings have landed, so the two never race.
            let boot_settings_applied = CancellationToken::new();
            let boot_settings_applied_signal = boot_settings_applied.clone();
            main_scope.spawn(async move {
                mode_controller_for_boot.handle_settings_at_boot().await;
                boot_settings_applied_signal.cancel();
            });
            let status_handle = api::actor::StatusHandle::new(
                Rc::clone(&all_devices),
                run_token.clone(),
                main_scope,
            );
            let alert_controller = Rc::new(
                AlertController::init(
                    Rc::clone(&all_devices),
                    Rc::clone(&overrides_controller),
                    engine.diagnosis_registry(),
                    &config_health,
                    config.auto_backups(),
                )
                .await?,
            );
            let device_health_controller = Rc::new(
                device::health::DeviceHealthController::new(
                    Rc::clone(&all_devices),
                    Rc::clone(&config),
                    Rc::clone(&repos),
                    Rc::clone(&overrides_controller),
                )
                .with_hardware_support(Rc::clone(&hardware_support)),
            );
            AlertController::watch_for_shutdown(&alert_controller, run_token.clone(), main_scope);
            let notification_handle = events::notifier::NotificationHandle::new(run_token.clone());
            let system_event_handle =
                events::system_event::SystemEventHandle::new(run_token.clone());
            alert_controller.set_notification_handle(notification_handle.clone());
            engine.set_notification_handle(notification_handle.clone());
            engine.set_alert_gate(alert_controller.clone());
            // Without device repos there is nothing for a device change to refresh.
            let device_listener_enabled = config_usable
                && config
                    .get_settings()
                    .map_or(setting::DEVICE_LISTENER_ENABLED_DEFAULT, |s| {
                        s.device_listener_enabled
                    });
            let _device_listener = listeners::hotplug::DeviceListener::new(
                &config,
                Rc::clone(&all_devices),
                lc_repo,
                notification_handle.clone(),
                run_token.clone(),
                device_listener_enabled,
                main_scope,
            )
            .await
            .unwrap_or_else(|err| {
                info!("Device change listener failed to start: {err}");
                listeners::hotplug::DeviceListener::deaf()
            });
            match api::start_server(
                Rc::clone(&all_devices),
                Rc::clone(&repos),
                Rc::clone(&engine),
                Rc::clone(&config),
                custom_sensors_repo,
                Rc::clone(&mode_controller),
                Rc::clone(&alert_controller),
                Rc::clone(&device_health_controller),
                Rc::clone(&hardware_support),
                Rc::clone(&overrides_controller),
                plugin_controller,
                log_buf_handle,
                status_handle.clone(),
                notification_handle,
                system_event_handle.clone(),
                power_profiles.clone(),
                run_token.clone(),
                main_scope,
            )
            .await
            {
                Ok(()) => api_up_token.cancel(),
                Err(err) => error!("Error initializing API Server: {err}"),
            }
            // Started after the API so the ModeHandle exists; the listener activates Modes
            // through the actor rather than the !Send controller. Not in safe mode, where
            // nothing is applied.
            if safe_mode {
                info!("Safe mode: power profile Modes are not followed.");
            } else if let Some(mode_handle) = mode_controller.mode_handle() {
                let apply_on_boot = config.get_settings()?.apply_on_boot;
                listeners::power_profile::start(
                    system_event_handle,
                    mode_handle,
                    power_profiles,
                    apply_on_boot.then_some(boot_settings_applied),
                    run_token.clone(),
                );
            }

            // give concurrent services a moment to finish initializing:
            rt::sleep(Duration::from_millis(10)).await;
            info!("Initialization Complete");
            // Only now is the daemon serving, so this is what releases
            // systemd's start job.
            watchdog::notify_ready().await;
            main_loop::run(
                Rc::clone(&config),
                Rc::clone(&repos),
                engine,
                mode_controller,
                alert_controller,
                device_health_controller,
                status_handle,
                Rc::clone(&all_devices),
                Rc::clone(&watchdog),
                run_token.clone(),
            )
            .await?;
            Ok(())
        }
        .await
        // If an error is returned inside the scope, we need to initiate a shutdown of
        // all running tasks:
        .inspect_err(|_| run_token.cancel())
    })
    .await
}

/// Clears the tmp files a stop in the middle of a save left beside the stores. After the
/// one-shot commands, which may run beside a live daemon, and before this daemon's first save.
async fn remove_stale_tmp_files() {
    for dir in [paths::config_dir(), paths::data_dir()] {
        let removed_count = cc_fs::remove_stale_tmp_files(dir).await;
        if removed_count > 0 {
            info!(
                "Removed {removed_count} leftover tmp file(s) from {}",
                dir.display()
            );
        }
    }
}

fn verify_is_root() -> Result<()> {
    if Uid::effective().is_root() {
        Ok(())
    } else {
        Err(anyhow!("coolercontrold must be run with root permissions"))
    }
}

/// Sets up signal handlers for termination and interrupt signals,
/// and returns a `CancellationToken` that is triggered when any of
/// those signals are received, allowing the caller to handle the
/// signal gracefully.
///
/// # Errors
///
/// This function returns an error if there is a problem setting up
/// the signal handlers.
fn setup_termination_signals() -> CancellationToken {
    let run_token = CancellationToken::new();
    let sig_run_token = run_token.clone();
    rt::spawn(async move {
        rt::shutdown_signal().await;
        sig_run_token.cancel();
    });
    run_token
}

#[derive(Debug, clap::Subcommand)]
enum SubCommands {
    /// Run hardware detection and print results
    Detect {
        /// Also load detected kernel modules
        #[arg(long)]
        load: bool,
    },
    /// Back up daemon and UI configuration to a rotated, timestamped directory
    Backup {
        /// Number of timestamped backups to keep; older ones are pruned
        #[arg(long, default_value_t = backup::DEFAULT_KEEP, value_parser = clap::value_parser!(u32).range(1..))]
        keep: u32,
        /// Also write a portable .tar.gz archive (to the current directory unless --output)
        #[arg(long)]
        archive: bool,
        /// Write the portable archive to this path (a directory or file); implies --archive
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
        /// Include credential files (.passwd and .tokens) in the backup
        #[arg(long)]
        include_secrets: bool,
    },
    /// Restore configuration from a backup, then restart the daemon to apply it
    Restore {
        /// Backup to restore: a backup directory or .tar.gz. Defaults to the most recent
        source: Option<PathBuf>,
        /// Skip the confirmation prompt
        #[arg(long, short = 'y')]
        yes: bool,
        /// Restore even if the backup fails validation
        #[arg(long)]
        force: bool,
    },
    /// List available configuration backups
    List,
    /// Validate all configuration files
    Check,
    /// Print the environment variables the daemon reads
    Env,
    /// Print the REST API specification as JSON
    // Generated from the route table, so it needs neither root nor a running daemon. See
    // `make openapi`.
    #[command(name = "openapi")]
    OpenApi,
    /// Print the guide for AI agents that set up cooling through the REST API (beta)
    AgentGuide,
    /// Print the man page. See `make man`.
    #[command(hide = true)]
    Man,
    #[command(hide = true)]
    StressCpu {
        #[arg(long)]
        threads: Option<u16>,
        #[arg(long)]
        timeout: u16,
    },
    #[command(hide = true)]
    StressGpu {
        #[arg(long)]
        timeout: u16,
        /// Stress only the GPU at this position in `stress-gpu-list`.
        /// All GPUs if omitted. Requires --gpu-id.
        #[arg(long, requires = "gpu_id")]
        gpu_index: Option<usize>,
        /// PCI ID (`vendor:device` in hex) expected at --gpu-index, which
        /// guards against the list shifting in between.
        #[arg(long, requires = "gpu_index")]
        gpu_id: Option<String>,
    },
    /// Print the stress-testable GPUs as JSON. Runs out of process so the
    /// daemon never loads a Vulkan driver into its own address space.
    #[command(hide = true)]
    StressGpuList,
    #[command(hide = true)]
    StressRam {
        #[arg(long)]
        bytes: u64,
        #[arg(long)]
        timeout: u16,
    },
    #[command(hide = true)]
    StressDrive {
        #[arg(long)]
        device: String,
        #[arg(long)]
        threads: Option<u16>,
        #[arg(long)]
        timeout: u16,
    },
}

/// The stress subcommands run synchronously on plain threads, so this needs
/// no runtime of its own and must run outside the daemon's.
fn handle_non_root_commands(args: &Args) -> Result<()> {
    // GPU stress builds a tokio runtime of its own, which tokio refuses inside another. Checked on
    // every start, so a call moved into `rt::runtime` fails at once rather than only on stress-gpu.
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "non-root commands must run before the daemon's runtime starts"
    );
    if let Some(SubCommands::OpenApi) = &args.command {
        // Pretty-printed: the file is checked in, so a merge request diff has to be
        // readable. Whitespace compresses away to a couple of KB on the wire.
        println!("{}", serde_json::to_string_pretty(&api::openapi_spec())?);
        exit_successfully();
    }
    if let Some(SubCommands::AgentGuide) = &args.command {
        agent_guide::print();
        exit_successfully();
    }
    if let Some(SubCommands::Man) = &args.command {
        man_page::print(Args::command());
        exit_successfully();
    }
    if let Some(SubCommands::Env) = &args.command {
        env_vars::print_table();
        exit_successfully();
    }
    if let Some(SubCommands::StressCpu { threads, timeout }) = &args.command {
        cc_stress::run_cpu_stress(*threads, *timeout)?;
        exit_successfully();
    }
    if let Some(SubCommands::StressGpu {
        timeout,
        gpu_index,
        gpu_id,
    }) = &args.command
    {
        // clap's `requires` pairs the two flags, so either both are present
        // or neither is.
        let selection = match (gpu_index, gpu_id) {
            (Some(index), Some(id)) => Some(cc_stress::GpuSelection {
                index: *index,
                pci_id: id.parse()?,
            }),
            _ => None,
        };
        cc_stress::run_gpu_stress(*timeout, selection)?;
        exit_successfully();
    }
    if let Some(SubCommands::StressGpuList) = &args.command {
        println!(
            "{}",
            serde_json::to_string(&api::actor::enumerate_gpu_adapters()?)?
        );
        exit_successfully();
    }
    if let Some(SubCommands::StressRam { bytes, timeout }) = &args.command {
        cc_stress::run_ram_stress(*bytes, *timeout)?;
        exit_successfully();
    }
    if let Some(SubCommands::StressDrive {
        device,
        threads,
        timeout,
    }) = &args.command
    {
        cc_stress::run_drive_stress(
            device,
            threads.unwrap_or(cc_stress::DRIVE_STRESS_DEFAULT_THREADS),
            *timeout,
        )?;
        exit_successfully();
    }
    Ok(())
}

async fn parse_cmd_args(cmd_args: &Args) -> Result<()> {
    if cmd_args.reset_password {
        info!("Resetting UI password to default");
        // admin uses `sidecar_fs`, so run it on the sidecar. `unwrap_or_else(Err)` flattens a
        // dispatch failure into the same exit path.
        match crate::sidecar::handle()
            .run(auth::admin::reset_passwd)
            .await
            .unwrap_or_else(Err)
        {
            Ok(()) => exit_successfully(),
            Err(err) => exit_with_error(&err),
        }
    }
    Ok(())
}

fn handle_detect_command(args: &Args) {
    if let Some(SubCommands::Detect { load }) = &args.command {
        let results = cc_detect::run_detection(*load, Some(paths::detect_override_file()));
        cc_detect::output_results(&results);
        exit_successfully()
    }
}

/// Handles the `backup` subcommand and the deprecated `--backup` flag. Both run
/// a backup with the resolved options and exit; neither returns on success.
async fn handle_config_commands(args: &Args) -> Result<()> {
    match &args.command {
        Some(SubCommands::Backup {
            keep,
            archive,
            output,
            include_secrets,
        }) => {
            let opts = backup::BackupOptions {
                keep: *keep,
                include_secrets: *include_secrets,
                // A named output path is an implicit request for the portable archive.
                archive: *archive || output.is_some(),
                output: output.clone(),
            };
            finish_backup(backup::run_backup(&opts).await);
        }
        Some(SubCommands::Restore { source, yes, force }) => {
            let opts = backup::RestoreOptions {
                source: source.clone(),
                yes: *yes,
                force: *force,
            };
            finish_unit(backup::run_restore(&opts).await);
        }
        Some(SubCommands::List) => finish_unit(backup::run_list().await),
        Some(SubCommands::Check) => finish_check(config_validate::run_check().await),
        _ => {}
    }
    if args.backup {
        warn!("`--backup`/`-b` is deprecated; use `coolercontrold backup`");
        finish_backup(backup::run_backup(&backup::BackupOptions::default()).await);
    }
    Ok(())
}

/// Exits after a command that returns only success/failure.
fn finish_unit(result: Result<()>) -> ! {
    match result {
        Ok(()) => exit_successfully(),
        Err(err) => exit_with_error(&err),
    }
}

/// Exits 0 when every config file is valid, 1 otherwise (already reported).
fn finish_check(all_valid: bool) -> ! {
    if all_valid {
        exit_successfully();
    }
    error!("One or more configuration files are invalid");
    log::logger().flush();
    std::process::exit(1);
}

fn finish_backup(result: Result<backup::BackupOutput>) -> ! {
    match result {
        Ok(output) => {
            info!("Backup written to {}", output.dir.display());
            if let Some(archive) = output.archive {
                info!("Backup archive written to {}", archive.display());
            }
            exit_successfully();
        }
        Err(err) => exit_with_error(&err),
    }
}

fn exit_with_error(err: &Error) -> ! {
    error!("{err}");
    log::logger().flush();
    std::process::exit(1);
}

fn exit_successfully() -> ! {
    log::logger().flush();
    std::process::exit(0)
}

/// Run Super-I/O hardware detection and load kernel modules if enabled.
/// Returns the results so they can be retained for the lifetime of the daemon.
/// `None` means no probe was made, which is not the same as a probe that found
/// nothing and must not produce findings.
#[cfg(target_arch = "x86_64")]
async fn run_sensors_detection(config: &Rc<Config>) -> Option<cc_detect::DetectionResults> {
    if is_env_disabled(ENV_SENSORS_DETECT) {
        info!("Super-I/O hardware detection disabled by environment variable");
        return None;
    }
    match config.get_settings() {
        Ok(settings) if settings.sensors_auto_detect => {
            debug!("Running Super-I/O hardware detection");
            // Port probing and modprobe both block, so they run on the blocking pool, as the
            // detect API's do. Nothing else can probe yet: the API is not up.
            let detection = rt::spawn_blocking(|| {
                cc_detect::run_detection(true, Some(paths::detect_override_file()))
            });
            let results = match detection.await {
                Ok(results) => results,
                Err(err) => {
                    warn!("Super-I/O hardware detection failed: {err}");
                    return None;
                }
            };
            for chip in &results.detected_chips {
                info!(
                    "{} (driver: {}, status: {})",
                    chip.name, chip.driver, chip.module_status
                );
            }
            if results.detected_chips.is_empty() && !results.environment.is_container {
                info!("No Super-I/O chips detected");
            }
            Some(results)
        }
        Ok(_) => {
            info!("Super-I/O hardware detection disabled by configuration");
            None
        }
        Err(err) => {
            warn!("Could not read settings for sensors detection: {err}");
            None
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::unused_async)] // The x86_64 signature, so the caller awaits either.
async fn run_sensors_detection(_config: &Rc<Config>) -> Option<cc_detect::DetectionResults> {
    // Super-I/O detection is x86_64-only
    None
}

/// Startup work that writes the config file, so it runs only on a valid one.
async fn prepare_config_file(config: &Rc<Config>) -> Result<()> {
    config.verify_writeability()?;
    config.log_converted_function_warnings();
    let moved_lcd_images = config.migrate_lcd_images_to_per_channel().await;
    if moved_lcd_images > 0 {
        info!("Moved {moved_lcd_images} LCD image setting(s) onto per-channel files");
        config.save_config_file().await?;
    }
    Ok(())
}

/// Some hardware needs additional time to come up and be ready to communicate.
async fn pause_before_startup(config: &Rc<Config>) -> Result<()> {
    let startup_delay = config.get_settings()?.startup_delay;
    if startup_delay > Duration::from_secs(2) {
        info!(
            "Waiting {}s before communicating with devices.",
            startup_delay.as_secs()
        );
    }
    rt::sleep(startup_delay).await;
    Ok(())
}

/// What the daemon runs on when the config file is invalid: no device repository, liqctld
/// or plugin starts, so no device is detected, initialized or written to. The API still
/// needs the custom sensors repository, which holds no sensors on the default config.
async fn no_device_repos(
    config: &Rc<Config>,
    overrides: Rc<overrides::OverridesController>,
) -> Result<(
    Repos,
    Rc<CustomSensorsRepo>,
    Rc<PluginController>,
    CancellationToken,
    Option<Rc<LiquidctlRepo>>,
)> {
    warn!("Safe mode: the configuration file is invalid, so no devices are loaded.");
    let custom_sensors_repo =
        Rc::new(init_custom_sensors_repo(config.clone(), Vec::new(), overrides).await?);
    let repos = Rc::new(RepositoriesBuilder::default().build());
    assert!(repos.iter().next().is_none());
    Ok((
        repos,
        custom_sensors_repo,
        Rc::new(PluginController::new_disabled()),
        CancellationToken::new(),
        None,
    ))
}

async fn initialize_device_repos(
    config: &Rc<Config>,
    cmd_args: &Args,
    run_token: CancellationToken,
    overrides: Rc<overrides::OverridesController>,
    hardware_support: Rc<diagnostics::support::HardwareSupportController>,
) -> Result<(
    Repos,
    Rc<CustomSensorsRepo>,
    Rc<PluginController>,
    CancellationToken,
    Option<Rc<LiquidctlRepo>>,
)> {
    info!("Initializing Devices...");
    let mut repos = RepositoriesBuilder::default();
    let mut lc_locations = Vec::new();
    let mut lc_repo_typed: Option<Rc<LiquidctlRepo>> = None;
    // liquidctl should be first
    match init_liquidctl_repo(
        config.clone(),
        run_token,
        Rc::clone(&overrides),
        Rc::clone(&hardware_support),
    )
    .await
    {
        Ok((repo, mut lc_locs)) => {
            lc_locations.append(&mut lc_locs);
            lc_repo_typed = Some(Rc::clone(&repo));
            repos.liquidctl = Some(repo);
        }
        Err(err) => match err.downcast_ref() {
            Some(&InitError::LiqctldDisabled) => info!("{err}"),
            Some(&InitError::PythonEnv { .. }) => warn!("{err}"),
            _ => warn!("Error initializing LIQUIDCTL Repo: {err}"),
        },
    }
    let mut plugin_controller = PluginController::new_disabled();
    let api_up_token = CancellationToken::new();
    // init these concurrently:
    moro_local::async_scope!(|init_scope| {
        init_scope.spawn(async {
            match init_cpu_repo(config.clone(), Rc::clone(&overrides)).await {
                Ok(repo) => repos.cpu = Some(Rc::new(repo)),
                Err(err) => error!("Error initializing CPU Repo: {err}"),
            }
        });
        init_scope.spawn(async {
            match init_gpu_repo(
                config.clone(),
                cmd_args.nvidia_cli,
                Rc::clone(&hardware_support),
            )
            .await
            {
                Ok(repo) => repos.gpu = Some(Rc::new(repo)),
                Err(err) => error!("Error initializing GPU Repo: {err}"),
            }
        });
        init_scope.spawn(async {
            match init_hwmon_repo(
                config.clone(),
                lc_locations,
                Rc::clone(&overrides),
                Rc::clone(&hardware_support),
            )
            .await
            {
                Ok(repo) => repos.hwmon = Some(Rc::new(repo)),
                Err(err) => error!("Error initializing HWMON Repo: {err}"),
            }
        });
        init_scope.spawn(async {
            match init_service_plugin_repo(
                config.clone(),
                api_up_token.clone(),
                cmd_args.reset_plugin_user,
                Rc::clone(&overrides),
                Rc::clone(&hardware_support),
            )
            .await
            {
                Ok(repo) => {
                    plugin_controller = PluginController::new(
                        &repo,
                        config.clone(),
                        repo.service_manager(),
                        repo.is_systemd(),
                        repo.is_open_rc(),
                    );
                    repos.external = Some(Rc::new(repo));
                }
                Err(err) => error!("Error initializing Service Plugin Repo: {err}"),
            }
        });
    })
    .await;
    // should be last as it uses all other device temps
    let devices_for_custom_sensors = collect_all_devices(&repos).await;
    let custom_sensors_repo = Rc::new(
        init_custom_sensors_repo(config.clone(), devices_for_custom_sensors, overrides).await?,
    );
    repos.custom_sensors = Some(custom_sensors_repo.clone());
    Ok((
        Rc::new(repos.build()),
        custom_sensors_repo,
        Rc::new(plugin_controller),
        api_up_token,
        lc_repo_typed,
    ))
}

/// Liquidctl devices should be first and requires a bit of special handling.
async fn init_liquidctl_repo(
    config: Rc<Config>,
    run_token: CancellationToken,
    overrides: Rc<overrides::OverridesController>,
    hardware_support: Rc<diagnostics::support::HardwareSupportController>,
) -> Result<(Rc<LiquidctlRepo>, Vec<String>)> {
    let mut lc_repo = LiquidctlRepo::new(config, run_token, overrides)
        .await?
        .with_hardware_support(hardware_support);
    lc_repo.get_devices().await?;
    lc_repo.initialize_devices().await?;
    let lc_locations = lc_repo.get_all_driver_locations();
    let lc_repo = Rc::new(lc_repo);
    // initialize_devices already read every kept device's first status.
    lc_repo.update_infos_from_first_status();
    lc_repo.update_statuses(chrono::Local::now())?;
    lc_repo.initialize_all_device_status_histories_with_current_status()?;
    Ok((lc_repo, lc_locations))
}

/// Reads the lm-sensors configuration, unless the user has turned that support off, in which case
/// the files are never touched.
async fn load_sensors_conf(config: &Rc<Config>) -> sensors_conf::SensorsConf {
    let enabled = config
        .get_settings()
        .map_or(true, |settings| settings.sensors_conf_enabled);
    if enabled.not() {
        info!("lm-sensors configuration support is disabled");
        return sensors_conf::SensorsConf::default();
    }
    sensors_conf::SensorsConf::load().await
}

async fn init_cpu_repo(
    config: Rc<Config>,
    overrides: Rc<overrides::OverridesController>,
) -> Result<CpuRepo> {
    let mut cpu_repo = CpuRepo::new(config, overrides)?;
    cpu_repo.initialize_devices().await?;
    Ok(cpu_repo)
}

async fn init_gpu_repo(
    config: Rc<Config>,
    nvidia_cli: bool,
    hardware_support: Rc<diagnostics::support::HardwareSupportController>,
) -> Result<GpuRepo> {
    let mut gpu_repo = GpuRepo::new(config, nvidia_cli).with_hardware_support(hardware_support);
    gpu_repo.initialize_devices().await?;
    Ok(gpu_repo)
}

async fn init_hwmon_repo(
    config: Rc<Config>,
    lc_locations: Vec<String>,
    overrides: Rc<overrides::OverridesController>,
    hardware_support: Rc<diagnostics::support::HardwareSupportController>,
) -> Result<HwmonRepo> {
    let mut hwmon_repo =
        HwmonRepo::new(config, lc_locations, overrides).with_hardware_support(hardware_support);
    hwmon_repo.initialize_devices().await?;
    Ok(hwmon_repo)
}

async fn init_service_plugin_repo(
    config: Rc<Config>,
    api_up_token: CancellationToken,
    reset_plugin_user: bool,
    overrides: Rc<overrides::OverridesController>,
    hardware_support: Rc<diagnostics::support::HardwareSupportController>,
) -> Result<ServicePluginRepo> {
    let mut external_repo =
        ServicePluginRepo::new(config, api_up_token, reset_plugin_user, overrides)?
            .with_hardware_support(hardware_support);
    external_repo.initialize_devices().await?;
    Ok(external_repo)
}

async fn init_custom_sensors_repo(
    config: Rc<Config>,
    devices_for_custom_sensors: DeviceList,
    overrides: Rc<overrides::OverridesController>,
) -> Result<CustomSensorsRepo> {
    let mut custom_sensors_repo =
        CustomSensorsRepo::new(config, devices_for_custom_sensors, overrides)?
            .with_isolated_file_reads();
    custom_sensors_repo.initialize_devices().await?;
    Ok(custom_sensors_repo)
}

/// Create separate list of devices to be used in the custom sensors repository
async fn collect_all_devices(repos: &RepositoriesBuilder) -> DeviceList {
    let mut devices_for_composite = Vec::new();
    for repo in repos.iter() {
        if repo.device_type() != DeviceType::CustomSensors {
            for device_lock in repo.devices().await {
                devices_for_composite.push(Rc::clone(&device_lock));
            }
        }
    }
    devices_for_composite
}

async fn create_devices_map(repos: &Repos) -> AllDevices {
    let mut all_devices = HashMap::new();
    for repo in repos.iter() {
        for device_lock in repo.devices().await {
            let uid = device_lock.borrow().uid.clone();
            if all_devices.contains_key(&uid) {
                // Each repository guarantees unique UIDs internally, and DeviceType is part of the
                // hash, so a cross-repository collision should be impossible. Log loudly rather than
                // silently overwrite (and drop a device) if it ever happens.
                log::error!(
                    "Two devices resolved to the same UID {uid} across repositories; keeping the \
                     first. This is a UID derivation bug, please report it."
                );
                continue;
            }
            all_devices.insert(uid, Rc::clone(&device_lock));
        }
    }
    Rc::new(all_devices)
}

async fn shutdown(repos: Repos, config: Rc<Config>) -> Result<()> {
    info!("Main process shutting down");
    if config.health().safe_mode() {
        info!("Safe mode: no settings are saved at shutdown.");
    } else {
        // verifies all config document locks have been released before shutdown:
        match config.save_config_file().await {
            Ok(()) => {}
            // A hand edit or restore while running, which the next start loads.
            Err(err) if config_health::is_changed_on_disk(&err) => info!(
                "The configuration file changed on disk while the daemon ran. It is kept \
                as it is, for the next start to load."
            ),
            Err(err) => warn!("Saving the configuration at shutdown failed: {err:#}"),
        }
    }
    for repo in repos.iter() {
        if let Err(err) = repo.shutdown().await {
            error!("Shutdown error: {err}");
        }
    }
    info!("Shutdown Complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> Args {
        Args {
            debug: false,
            system_info: false,
            backup: false,
            reset_password: false,
            nvidia_cli: false,
            reset_plugin_user: false,
            command: None,
        }
    }

    /// Goal: the non-root commands refuse to run inside a tokio runtime, where GPU stress cannot
    /// build its own, and they refuse on a bare start too, so a call moved into `rt::runtime` shows
    /// on every run. Method: call the handler with no command inside the test runtime.
    #[test]
    #[should_panic(expected = "non-root commands must run before the daemon's runtime starts")]
    fn non_root_commands_refuse_to_run_inside_the_runtime() {
        let args = base_args();
        rt::test_runtime(async move {
            let _ = handle_non_root_commands(&args);
        });
    }

    /// Goal: with an invalid config file the daemon holds no device repository and no
    /// device, and its plugin controller is off. Method: build the safe mode repository
    /// set on a default Config and inspect it.
    #[test]
    fn no_device_repos_holds_no_devices() {
        rt::test_runtime(async {
            let config = Rc::new(Config::init_default_config().unwrap());
            let overrides = Rc::new(overrides::OverridesController::empty());

            let (repos, _custom_sensors, _plugins, _api_up, lc_repo) =
                no_device_repos(&config, overrides).await.unwrap();

            assert!(repos.iter().next().is_none());
            assert!(lc_repo.is_none());
            assert!(create_devices_map(&repos).await.is_empty());
        });
    }

    /// Goal: outside a runtime, where `main` calls it, a bare start has nothing to run and goes on.
    /// Method: call the handler with no command on a plain test thread.
    #[test]
    fn non_root_commands_pass_through_outside_the_runtime() {
        assert!(handle_non_root_commands(&base_args()).is_ok());
    }

    /// Goal: the System Info banner logs for a real daemon start and for the
    /// system-reporting commands (`--system-info`, `detect`), but not for the
    /// config maintenance one-shots (backup/restore/list/check, password reset).
    /// Method: exercise each invocation shape against the predicate.
    #[test]
    fn banner_only_for_daemon_and_system_reporting_commands() {
        assert!(base_args().wants_system_info_banner()); // bare daemon start

        let mut sys_info = base_args();
        sys_info.system_info = true;
        assert!(sys_info.wants_system_info_banner());

        let mut detect = base_args();
        detect.command = Some(SubCommands::Detect { load: false });
        assert!(detect.wants_system_info_banner());

        let mut deprecated_backup = base_args();
        deprecated_backup.backup = true;
        assert!(deprecated_backup.wants_system_info_banner().not());

        let mut reset = base_args();
        reset.reset_password = true;
        assert!(reset.wants_system_info_banner().not());

        let mut list = base_args();
        list.command = Some(SubCommands::List);
        assert!(list.wants_system_info_banner().not());

        let mut check = base_args();
        check.command = Some(SubCommands::Check);
        assert!(check.wants_system_info_banner().not());

        let mut backup = base_args();
        backup.command = Some(SubCommands::Backup {
            keep: backup::DEFAULT_KEEP,
            archive: false,
            output: None,
            include_secrets: false,
        });
        assert!(backup.wants_system_info_banner().not());
    }
}
