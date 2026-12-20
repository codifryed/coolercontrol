# Changelog

<!-- trunk-ignore-all(markdownlint/MD024): Multiple heading with same content -->

<!--
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Release notes are automatically generated from this file and git tags.
-->

## [5.2.1] - 2026-12-20

### Added

- An alternative systemd-sysext package for atomic distros such as SteamOS, Bazzite and Fedora
  Atomic, with the desktop app as an optional second image (#646)
- A Stabilization window setting for Standard Functions: fans change speed only after fans stabilize
  for the number of seconds you set, with separate times for speeding up and slowing down

### Changed

- Stress test API endpoints answer with an empty body instead of a JSON `null`
- liquidctl devices now enter failsafe after about 8 seconds without a response, the same as hwmon
  devices (#608)
- A fan found in manual mode at startup is handed back to firmware control when released, using a
  table of known auto modes for common board and laptop drivers
- Calibration tries 100% duty right away when a fan reads 0 RPM to verify if the fan in indeed
  connected or not, which speeds up calibration for disconnected fans and better handles some edge
  cases (#656)
- Device Health reports a chip whose driver loaded but found no device, often one the firmware left
  inactive, as `driver_found_no_device` instead of an unsupported chip. (#662)
- The beta `coolercontrold agent-guide` is shorter and covers more setups

### Fixed

- A regretion where chart text in the desktop app didn't scale properly with the desktop's text size
  (#660)
- liquidctl devices reconnect on resume instead of restarting liqctld, which could lose a device,
  and a hung liqctld is now detected and restarted. (#608)
- Live Alert updates could be lost when more than two Alerts fired at once, and a client that falls
  behind now gets every missed Alert notification once
- A previous bug in auto-create generations referenced the same Profile multiple times, which is now
  handled safely instead of causing other side effects
- A rare case where a hwmon fan write could land after the daemon handed the fan back at shutdown
- Plugin services under OpenRC, as in container images and Gentoo, now receive the stop signal
  instead of being killed after a timeout

## [5.2.0] - 2026-12-13

### Added

- Automatic config file backups at startup and after changes, with a Backups page in Daemon Settings
  to view and restore them
- Invalid settings are startup now initiazte a safe mode: no settings are applied or changed, and
  the UI explains how to fix it or restore a backup (#650)
- Exposes poll and write timings for every device, shown in Device Health and on each Device's page
- Improved device names and details for hwmon devices, such as vendor, model, capacity and BIOS
  information, including DIMM models
- The RAM stress test shows the hottest DIMM temperature and can run for up to an hour, and stress
  tests keep peak temperatures (#638)
- DDR5 DIMM devices names also get show the i2c address, so it's clearer which temp belongs to which
  slot (#638)
- A beta `coolercontrold agent-guide` command that helps agents create cooling Profiles and Modes
  for your setup
- Generated man pages for the daemon and the desktop app binaries
- Containers can now load host kernel drivers when given access, see docs. (#643)
- A very helpful development container, `ccont`, replaces shell.nix (!634, @caferen)
- The desktop app's text size follows your desktop's Qt and GDK scaling settings

### Changed

- The Settings page has been refactored with a description under each setting, and several
  restart-required changes apply with one restart
- Hand edits made to config files are no longer overwritten while the daemon runs
- Configs with the pre-3.0.0 `disable_channels` key are converted to the current format
- `--backup` and `COOLERCONTROL_LOG` now warn that they will be removed in 5.4.0
- Secure boot super I/O driver detection will now load signed modules, and only warns when a chip's
  driver is missing
- Time in Range bands scale with the sensor's data and use its whole recorded history
- The side panel keeps its scroll position in each section, instead of retaining a global position
- CPU built-in stress test improvements that should produces more heat on certain setups
- The daemon wakes less often and makes fewer system calls each poll
- Daemon startup no longer waits on `udevadm settle`, as drivers should be fully loaded by then
- API errors return specific status codes instead of a generic 500, with consistent limits across
  endpoints
- NVIDIA hotspot temperature handling improvements
- Plugin services that report no devices are dropped, with an error in the log
- Packages recommend `hwdata` for device names, and container images include it
- Improved several translations

### Removed

- The deprecated per-stream `/sse/*` API routes; use `/sse`, which serves every event kind
- The deprecated `channel_source` alert field, the `resolved` alert log field and the LCD `colors`
  field from the API; use `channel_sources` and `kind`

### Fixed

- Some config files could be left empty or invalid after an interrupted shutdown, stopping the
  daemon from starting (#650)
- An invalid hand-written config could potentially crash the daemon, it now starts in safe mode
- An unreadable password file blocks new logins with a dialog explaining how to reset it, while
  cooling continues
- DIMM temperature sensors (spd5118) are re-enabled when the driver fails to after resume
- Setting a fan to Unmanaged right after a manual speed could let a calibration kick-in still run
- Calibration can now be cancelled during its kick phase and handles write failures
- Disabling the load channel for one GPU could disable it for all GPUs
- Auto-profile generation could fail when temps on several devices shared a name
- Command delay inconsistency for liquidctl and hwmon devices, and liquidctl sensor matching
- The system name shown in the UI could change between starts
- Apple SMC fans are capped at their real maximum RPM
- self-signed certificates no longer list 0.0.0.0
- NVIDIA power readings keep their decimals, and the API port can be set to any port
- Plugin user creation works on more distros
- Many rare daemon edge cases, including stress tests on tiny drives and unreadable alert logs
- UI: lighting color changes enable Apply, RPM alert sources respect custom labels, and Tag names
  must be unique

### Security

- Browser API writes from another origin, including another port on the same host, are refused
  unless listed in `origins`
- Hardened systemd units for the daemon and plugin services
- Unreadable or invalid secret files are handled safely, and plugin response sizes are capped
- Updated vulnerable dependencies

## [5.1.2] - 2026-11-14

### Added

- Opt-in per-thread CPU frequency channels (#618)
- AMD GPU overdrive setup shows its plan and progress, and can be disabled again
- A plugin Rescan button, with a flag for plugins that need a daemon restart
- Password reset commands for Docker and Podman in the forgotten password dialog
- Docker images enable D-Bus when the host's system bus is mounted
- OpenAPI operation IDs for generated API clients

### Changed

- On RDNA3/4 AMD GPUs, a Profile that never reaches 0% duty turns Zero RPM off
- Leaving the Performance power profile waits 10 seconds before switching Modes (@caferen)
- The daemon's device handling was refactored with lower CPU use and no io_uring (#606)
- NVIDIA detection is skipped without an NVIDIA GPU, and always in musl builds (#495)
- liquidctl devices that never answer at startup are dropped instead of left blank
- The Logs page shows local times
- Updated Simplified Chinese translation (!639, @zzj203947)

### Removed

- The plugin Reload button and endpoint, replaced by Rescan

### Fixed

- RDNA3/4 AMD GPU fans on newer firmware could stay stopped after Zero RPM was disabled
- Fan settings from other programs, such as LACT, are no longer overwritten on unmanaged fans (#628)
- AMD GPU overdrive setup supports more boot image tools and is refused in containers
- The desktop app works with Qt WebEngine 6.140 and keeps fullscreen in sync (#633)
- Time Average and EMA custom sensors no longer start from zero after a start or resume (#632)
- The daemon no longer restarts on resume or stalls at shutdown on an unresponsive plugin (#629)
- liquidctl devices keep direct access after liqctld restarts
- Commands with large output no longer hang until their timeout
- Saving plugin config works with `fs.protected_regular=2`, as on Ubuntu
- Saving device settings from an older client no longer resets other settings
- Fixed Profile speeds above 100% are rejected
- A broken LCD Carousel image no longer stops the Carousel
- Docker images can load libdrm for AMD GPUs
- musl builds send cache headers for UI files
- The OpenAPI spec matches what the daemon sends
- Updated vulnerable dependencies (#626, #627, #630, #631)

## [5.1.1] - 2026-10-19

### Changed

- More tests that depend on their build environment, such as the host, sandbox or toolchain, are
  gated behind the `gated-tests` feature in every daemon crate
- Adjusted the Fedora spec build codegen units and debuginfo, cutting its Copr build time
  significantly
- Releases are rehearsed with every test and package build before their tag is pushed, so packagers
  that build on a new tag get a release that has already built

### Fixed

- A daemon build test failed on aarch64 with glibc 2.43 and newer
- The Fedora cargo_install macro installed a second build of the daemon that ignored `Cargo.lock`.
  It now installs the binary from its build step

## [5.1.0] - 2026-10-17

### Added

- Custom sensors for any channel metric: temperature, duty, RPM, frequency and power channels can
  now be a custom sensor's source, File sensors are read in their metric's unit, and a sensor's
  driver limits carry through to it (#423, !594)
- A Sum mix function for custom sensors, and a scale on the Offset custom sensor
- Channel units from labels: a trailing unit in brackets, such as `Flow [dL/h]`, is shown as the
  channel's unit in panels, charts, tables, alerts, the Cooling pages and the tray, and a channel
  with such a unit that cannot be controlled is listed as a sensor (#617, !588)
- liquidctl flow channels are labelled `Flow [dL/h]`
- Individual chart statistics: a stats panel with window and lifetime values, time in range, jitter,
  and fan direction changes, stops and stalls, plus driver limit lines for temperature maximum,
  critical, emergency and minimum and for fan minimum and maximum (#613, !586)
- A channel's driver limits, including rated and power limits, are read fresh each time they are
  shown, and Leakshield pressure limits are supported
- Dashboard time charts have a stats legend with a since-start switch, a draggable height, and
  sensors that link to their own charts (!603)
- The alert editor unlocks RPM thresholds above 10,000 up to 9,999,999, groups long numbers, and
  shows each source's reference values with the time spent outside the thresholds, in a reworked
  layout (#612, !587)
- Digit grouping for long numbers in number inputs, dashboards and the side panels, and a higher
  manual RPM axis maximum
- A debug logging setting, applied at the next daemon restart, with a Debug chip in the header and a
  copyable `journalctl` export command on the Logs page
- Apple Silicon support: a CPU device with the model, load and per-cluster clocks, and fan control
  through `macsmc_hwmon` when the module allows it, with fans handed back to the firmware on
  shutdown (#622, !598, @Daaboulex)
- Intel Mac fans stay controllable on Linux 7.3, which changed the `applesmc` interface (#622)
- The UI can be embedded in a trusted page, such as Cockpit, through the new `frame_ancestors`
  setting. The embedding page is told when the UI starts and finishes loading, and can hand its
  palette to the System theme (#611, !571, !583, !585, !592, @joshuaboud)
- Project Felt themes in light, dark and high-contrast variants (!582, @joshuaboud)
- In the browser, the System theme follows light, dark and contrast changes as they happen
  (@joshuaboud)
- Plugins added while the daemon runs are found without a restart, and starting, restarting or
  enabling an integration plugin re-reads its manifest, with a reload button on the plugin page
- Plugin UIs can open external links after the user confirms them, through `openLink` in the plugin
  library (!590)
- Remote device-service plugins can be reached over TLS with a `token` file, with the remote's
  certificate pinned on first use in a `tls_pin` file, and `tls_strict` to require a pin placed in
  advance. The daemon's own certificate fingerprint is logged at startup
- `CC_SERVICE_DIR` sets where plugin service files are written, for distros that mount `/etc` read
  only, such as NixOS (!569)
- `trusted_proxies` lets login throttling tell apart clients behind a reverse proxy, using
  `X-Forwarded-For`
- The Modes page warns when the Mode mapped to the current power profile is not active
- A Monitoring button in the channel page and custom sensor editor headers
- Device icons in selectors are tinted with the device's color

### Changed

- gRPC is served on the REST port, 11987, and needs the same authentication as REST. The separate
  gRPC port, 11988, is gone, so remote gRPC clients must be pointed at the REST port
- The IPv6 listener is IPv6 only. Setting `ipv6_address = "::"` with an empty `ipv4_address` no
  longer serves IPv4 clients through mapped addresses; set `ipv4_address` for that
- Login throttling is counted per client network instead of globally, with separate budgets for
  passwords and tokens, and a breaker for remote password failures that clients with a recent
  successful login bypass
- API connections are capped per client and in total, unauthenticated remote connections share a
  pool, and slow or idle connections time out.
- The UI's static files are compressed with gzip at build time, and API responses use gzip only
- Lower and steadier daemon memory use: status history is kept in a fixed ring per device and
  written in place each tick, health checks read only the daemon's own process, release builds no
  longer keep the OpenAPI document, and CPU `/proc` files are read without allocating
- The default password check is cached, and needs no password hash when no password is set
- Logs that print a duty say whether it is the true duty or the device duty, and name devices and
  channels by their labels
- Re-applying a channel's current setting no longer deactivates the active Mode
- New custom sensors get a hashed id, so a deleted sensor's id is never reused
- Deleting a custom sensor is refused while an alert, an LCD or a parent custom sensor that would be
  left without a source reads it, and the refusal names what blocks it. A Mode's LCD setting that
  shows the sensor is removed with it
- Renamed channels show their current detected name as a hint, including names migrated from
  `config-ui.json`
- The full chart link on a channel page moved below the chart
- The daemon never starts power-profiles-daemon or tuned-ppd itself, and follows their restarts

### Fixed

- With `ipv4_address = "0.0.0.0"` and `ipv6_address = "::"`, only the IPv4 listener came up, and the
  bind error was hidden. Listener failures are now logged when they happen (#623)
- An IPv4-mapped `ipv6_address` could not be bound
- Some API responses were sent uncompressed even with compression enabled
- DDR5 and other i2c sensors lost their settings between boots because their UID followed the i2c
  bus number. They are now identified by their adapter and address, and existing settings, Modes,
  calibrations and UI settings are migrated. Downgrading leaves them orphaned (#625, !599,
  @Daaboulex)
- Corsair Commander ST reads timed out, because its reports were sent at 96 bytes to a 64-byte
  device (#621, !597)
- Fan readings of 65535 or more, which some drivers report while a fan spins up, were shown as a
  speed again
- The tas2764 amplifier temperature on Apple Silicon was treated as failed until its first sample
  (@Daaboulex)
- The power profile Mode was not activated at daemon startup
- The power profile list went stale after power-profiles-daemon restarted, and a blank active
  profile was taken as a change (!595)
- A plugin that had crash looped could not be started again until systemd's start limit expired, and
  a plugin folder added after startup was not made writable for the plugin
- Starting a plugin reported success when it exited at once, enabling it hid a failed start, and the
  UI did not say why a plugin action failed or refresh plugin status
- A service a plugin manifest no longer lists is removed, and a plugin whose user changed is handed
  its folder
- A calibrated fan's kick write that failed left the channel stuck, and a skipped write closed a run
  of failures early
- NVIDIA GPUs dropped their values when an NVML read went unanswered, and now fail safe once reads
  keep going unanswered
- Custom sensor history backfill now follows the same missing-source rule as a live tick
- The name of a new custom sensor or alert was saved before it existed, and a new custom sensor did
  not open after saving
- Pinned rows, Cooling rows and fan cards missed failsafe and not responding warnings, and
  unreachable channels use a disconnected icon
- Charts kept the previous theme's colors after a theme switch
- Page charts and tray sensors did not follow a channel rename
- A dashboard with a chart type the version cannot draw now shows a time chart
- Number inputs showed the value before clamping, and RPM axis ticks went missing on large scales
- Plugin health retries are spaced one second apart, so a plugin gets its full start time
- `apt update` printed an unsupported architecture notice on hosts with i386 or armhf enabled

### Removed

- The separate gRPC port, 11988
- The unused API call for reordering custom sensors
- Brotli response compression
- The global password lockout, replaced by per-client throttling

### Security

- The gRPC API now requires authentication
- Plugin UI responses are sandboxed, the plugin manifest link is validated, and the desktop app
  hands only web links to the browser
- Plugin files are never secured through a link, a hard-linked plugin credential is removed, and a
  plugin can no longer replace its own manifest
- Vulnerable Rust crates and npm dependencies were updated

## [5.0.1] - 2026-09-16

### Added

- Resiliency: Each device's IO runs on its own thread, so a device that stops answering can no
  longer affect other devices. It is marked unreachable and falls back to its failsafe while every
  other device keeps running, and it returns on its own once it answers again (#609)
- Unreachable is its own device health state in the UI, `/devices/health` and SSE, shown ahead of
  the failsafe it causes
- NVML calls run on a thread per GPU with a time limit, and an NVIDIA GPU that stops answering is
  reported as unreachable
- liquidctl devices that fail to come back after resume from sleep are reconnected, and if that
  fails, recovered by restarting coolercontrol-liqctld with a backoff
- `CC_RUNTIME_DRIVER=epoll` forces the epoll backend instead of io_uring (#606)
- Custom sensors can be added from the Custom Sensors header in the Monitoring and Devices panels
- Plugin manifests accept `args` as an array and `envs` as a table, for values containing whitespace

### Changed

- Custom sensors opened from Monitoring stay on their chart, with a button to edit the sensor, and
  the Cooling button on a fan's chart moved to the name row
- The shutdown reset is capped per device, so a wedged device cannot hold up the others
- A failing duty write is logged when it starts failing and when it recovers, instead of every tick
- The initialized devices log lines list each device with its UID, so two identical devices no
  longer appear as one
- compio was updated to 0.19, and the minimum supported Rust version is now 1.95

### Fixed

- System monitors could show one core at over 90% iowait, or over 90% IO pressure (PSI) for the
  service, while the daemon was idle. This was a kernel reporting quirk, not real IO or load: since
  kernel 6.5, a thread sleeping while it waits on io_uring is counted as iowait even though the core
  is idle, and PSI derives IO pressure from that same flag. The daemon opts out of that accounting
  on kernel 6.15 and newer. On older kernels the reading is harmless and can be ignored, or
  `CC_RUNTIME_DRIVER=epoll` avoids it at the cost of more wakeups (#606)
- Interrupted hwmon reads are re-issued instead of failing, and are no longer mistaken for a driver
  refusing a pwm read (#609)
- Some multi-socket systems, such as a dual-CPU Mac Pro 5,1, got no CPU devices. CPU temps are now
  matched by coretemp zone and k10temp node, and a CPU that cannot be matched no longer fails CPU
  initialization
- CPU load is reported per socket again on multi-socket systems
- CPU load, power, temp and frequency channels are no longer left out of a poll when a reading fails
  or CPUs go offline
- Changing a Function's response delay did not take effect on a profile shared by several channels
  until the daemon restarted
- Plugin manifest `args` values were mangled, losing characters such as the last one. Fields are now
  validated and quoted for systemd and OpenRC, and a skipped manifest logs why
- An inline `proxy = { ... }` table in a plugin manifest was ignored, and an unusable address, port
  or `privileged` value now fails with a message naming the manifest
- A plugin working directory containing spaces broke its systemd unit, and the daemon now warns when
  OpenRC would split an argument containing whitespace
- Corsair HID PSUs could read the reply to an earlier command after resume, failing their reads
- liqctld no longer serves a frozen cached status for a device that has stopped answering, so the
  failsafe can engage
- PyUSB liquidctl devices logged a hidraw path warning at every startup
- Charts could draw one channel's values under another channel's label, scale and color when the set
  of lines changed
- Unreliable RPM readings could give a calibration a duty floor near 100%, so every duty was written
  at almost full speed. Flat, inverted and high-floor curves are now flagged as implausible, with a
  warning, and fall back to a stepped map
- Calibration, profile, alert and shutdown logs name devices and channels by their resolved names,
  including detected and lm-sensors labels and devices that are no longer present

### Security

- NPM dependencies updated to clear advisories

## [5.0.0] - 2026-09-06

### Added

- Rebuilt application UI shell: Home, Cooling, Monitoring, Devices, Plugins and Settings sections,
  with a persistent icon rail, per-section side panels, and landing pages for each area
- Mobile layout with bottom navigation, a header overflow menu for the Access, Power and Plugins
  menus, a dashboard switcher, and responsive editors throughout
- Consolidated channel page in the Cooling section: embedded profile editor, mini curve previews,
  grouped manual duty control with a sized gauge, and per-channel setup menus
- Expandable control-flow tree on channel pages, drawn with CSS instead of a chart library, with
  links from each chain pill to its editor and persisted open state
- Auto-Create Profiles wizard that generates cooling entities for CPU coolers, GPU fans, AIO pumps
  and radiators, case fans and laptops, driven by editable tuning data compiled into the daemon
- Calibration wizard with a batch API, per-fan warnings surfaced in the picker and completion log,
  resume support, and abort on an active alert
- Calibration understands firmware fan curves: firmware-controlled fans are flagged in the picker,
  their curves are mapped through calibration, and sweeps skip the clamped duty band
- Calibration state and firmware-curve status are shown on cooling channel cards, with the curve
  dialog acting as the calibration hub
- A calibrated fan's settings can be converted to true duty from its channel page, backed by a new
  daemon duty-map endpoint, asking for confirmation before forking a shared profile and showing fork
  and sharing state on every channel
- Progress bars in the calibration wizard
- Device health tracking: a daemon-side registry of failsafed channels and missing or stale temp
  sources, surfaced as menu badges, a health panel, entity-page warnings, and a Home status dot,
  split into permanently unsupported and currently degraded sections
- Hardware Support card on Home, separate from device health: what the startup detection found, why
  a given fan channel cannot be controlled, and a paste-ready hardware report that can be previewed
  in-app and copied as a code block for bug reports
- Saved daemon connections in the desktop app: a managed list in the connection wizard, a tray
  submenu to switch daemons, and per-connection access tokens and pinned sensors
- TLS certificate pinning and validation in the desktop app, with a prompt to trust an unknown
  daemon certificate and a manager for the ones already trusted
- Pinned sensor readings in the tray menu, colored to match the UI and clickable to open their page,
  grouped into a submenu when many are pinned
- The desktop app asks once, the first time closing its window would send it to the tray instead of
  quitting
- The desktop app's connection wizard shows the last connection error, so a stopped service, a wrong
  port and a refused certificate are told apart
- The desktop app's tray, connection wizard and dialogs are now translated, using strings pushed
  from the UI
- A single multiplexed `GET /sse` endpoint carrying every event kind on one connection, with an
  `events` filter to narrow the subscription; the UI and the desktop app each use one stream now
- User-defined device and channel names are now daemon-owned in a hand-editable `overrides.toml`,
  editable from any entity page, with detected-name hints and a one-time migration from
  `config-ui.json`
- lm-sensors `sensors.conf` support: applies its labels and honors `ignore` for hwmon channels
  (#334)
- Installed color themes: True Black, Dracula, Gruvbox, One, Catppuccin, Tokyo Night, Monokai, Nord,
  Solarized, Hackerman and Solitude, in light and dark variants where the palette has both, chosen
  from a preview dropdown with color swatches
- The System theme follows the desktop's own colors in the desktop app, as far as the desktop
  exposes them: the full palette on KDE, otherwise the accent color and light or dark preference
  from the XDG desktop portal, and the built-in light and dark themes when neither is available. The
  settings preview shows whichever of those will land
- Custom themes gained success, warning, error and info colors, carried by a new `cct2:` theme code
- Multi-source alerts with per-source state, timed silencing with notify-on-expiry, and a per-alert
  log table on each alert page
- Alert indicator in the top bar, silenced and disabled glyphs in the menus, and tray badge state
  pushed to the Qt app over IPC
- Tags on channel rows as interactive chips, with a tag filter bar and a tag manager
- Modes management with apply wizards, where-used listings, and a previous-mode indicator
- "Used by" links and type icons across profiles, functions, channels and sensors
- Folders in the Cooling panel's Profiles & Functions library: add, rename and delete folders, and
  drag profiles and functions in and out of them. The same grouping is carried into every profile
  and function picker, so a picker reads like the panel
- Rows in the Modes table link to the page of the channel they set, picking the cooling, lighting or
  LCD editor by what the channel controls
- Backup CLI: archive, restore, list, rotated backup and config-check subcommands
- Bulk device and sensor enable/disable editor
- Target versus actual duty in the Mix profile editor
- Actual fan duty drawn alongside the curve on Graph profile charts, live duty lines on the profile
  overlay chart, and a points-table corner remembered per profile
- A reconnecting screen when the daemon connection drops, with the wait scaled to the poll rate and
  a desktop-app notification once the daemon has been unreachable for ten seconds
- Channels remember the profile they last ran, and offer it back after a spell at a fixed speed
- Temperature and power readings shown during stress tests
- Per-channel failsafes for service plugin devices
- Section hotkeys, a configurable startup page, and a menu collapse button in the header
- Interface font setting, with IBM Plex bundled and a numeric face used for live values
- Live chart on the custom sensor page
- Reworked product tour, replayed once for everyone
- Daemon settings grouped into subsections, with a range unlock for guarded values and a startup
  delay that now reaches 120 seconds
- Hotspot temperature for NVIDIA Blackwell (RTX 50xx) cards, read from an NVAPI register
- Firmware-reclaimed fan control is detected and re-asserted, so a fan taken back by the board
  firmware returns to CoolerControl
- The web UI can be installed as an app from the browser, carrying a web app manifest and icons; an
  installed window gets the in-app back button that the desktop app already has
- Debian and Ubuntu packages are published to `apt.coolercontrol.org`, including Ubuntu arm64 builds
- The daemon reports readiness and liveness to systemd, so a wedged main loop is restarted by the
  systemd watchdog
- Global search over pages, entities, settings and actions, with recent results
- System power profiles can be mapped to Modes, so switching the desktop's power profile switches
  the cooling Mode
- Cooling and Devices pages help explain missing and uncontrollable fans, with help lines that link
  to the hardware report
- Help icons across the UI now come from one shared component, and renameable titles are marked with
  an edit icon
- A failed fan write on a ThinkPad hints at enabling ThinkPad fan control, and the enabled state is
  reflected without a daemon restart
- Plugin UIs receive the whole theme palette, so plugin pages match the active theme
- liqctld reports LCD frames that outgrow their bucket, and gif upload is hidden on firmware that
  refuses it

### Changed

- The daemon now runs on the compio runtime with io_uring by default, with a small tokio sidecar for
  dependencies that require it; `--no-default-features` still builds the tokio-only path
- PrimeVue was replaced by an in-house component kit built on reka-ui, covering dialogs, toasts,
  tooltips, dropdowns, selects, tables, inputs and confirms
- Toasts are capped, hover-pausable and copyable; dialogs, dropdowns and popovers share consistent
  offsets, shadows and stacking
- Fan channels now resolve to one canonical page regardless of where they are opened from
- Log output is bounded and de-duplicated: capped log buffers, an episode gate for repeated device
  errors, and coalesced SSE bursts
- Device UIDs are guarded against duplicates, so two identical devices no longer collapse into one
- Names are resolved once in the daemon and used consistently in logs, alerts and failsafe messages
- Settings moved from tabs to an anchored card grid
- Info and Tools was dissolved into the Home section
- Alert thresholds accept fan speeds up to 30000 RPM
- Warning and success colors darken on light themes to stay legible, and status colors are now
  checked for contrast in the test suite
- The desktop app authenticates with its own bearer token per connection instead of a shared
  session, and discards the web renderer while it sits in the tray
- The per-stream `/sse/{logs,status,modes,alerts,notifications}` routes are deprecated in favour of
  `GET /sse`, and are scheduled for removal in 5.2.0
- AMD GPU fan curves are no longer reset before every apply, and unusable curves are rejected rather
  than written
- Idle liqctld connections are reaped, and NVML is released when all GPUs are disabled or none are
  detected
- NVAPI thermal lookups and PCI bus lookups are cached
- LCD frames are packed in C and sent in a single transfer, the per-apply re-initialize was dropped,
  and single-temp images are rendered off the async runtime, so an LCD update costs far less
- Sysfs descriptors are held across ticks, sysfs values are read without heap allocation, and Time
  Average and EMA custom sensors keep a cached sample window, lowering per-tick overhead
- liqctld reports each LCD's model, device path and framebuffer packing, and logs why a frame skips
  the rotation
- Live chart animation is throttled and paused off-screen
- The Makefiles were split and documented behind `make help`
- protoc is no longer a build dependency; protox generates the gRPC code
- The minimum supported Rust version is 1.88
- License headers were converted to SPDX short-form, an AUTHORS file was added, and REUSE compliance
  is checked in CI
- The OpenAPI specification is generated offline, pretty-printed, and refreshed on every version
  bump
- Many upstream dependencies updated across Cargo and npm, and derive_more, axum-typed-multipart and
  zstd compression were dropped
- Application icons were redrawn from generated sources: a symbolic tray icon sized to sit with its
  peers, notification icons matching the app stroke, and an alert badge that stays error-red on
  symbolic hosts
- The logo and fonts are bundled so they are content-hashed, and unhashed assets are revalidated
  rather than pinned, so a browser picks up a new UI build
- The Kraken 2023 firmware 2 LCD frame is sent once per update instead of twice, and LCD images are
  capped at liquidctl's gif size limit
- Modals dim with opacity instead of a backdrop blur, which flickered on some GPU and QtWebEngine
  combinations
- Plugin services are restarted rather than replaced on a configuration change, and a service is
  installed when its plugin is enabled
- Plugins running under OpenRC require OpenRC 0.45 or newer
- Access tokens are validated against a SHA-256 digest instead of argon2, so an authenticated
  request no longer pays a password hash on every call; the argon2 hash is still written for
  backward compatibility.

### Fixed

- liqctld could be orphaned during a liquidctl error storm, and now exits promptly on shutdown
- Blank device UIDs on some systems (#594)
- RDNA3/4 AMD GPUs went undetected when the kernel overdrive mask was off (#589)
- Calibration now enters manual control mode before measuring (#583)
- Older AMD GPUs without hwmon load sensors report load from DRM fdinfo (#562)
- GPU stress tests now run off the async runtime and are judged by power draw, fixing newer cards
- Settings are skipped for channels a device no longer offers, instead of erroring
- Generated curve floors are clamped to the channel minimum so a low floor cannot stall a fan
- Kraken LCD writes could take a stale HID report as their answer, which surfaced as missing
  messages and bucket-switch errors while an image was uploading
- Single-temp LCD images were rendered to one shared file, so two LCD channels could tear each
  other's image or display the wrong sensor
- Deleting a child custom sensor stripped its parent's other sources
- Calibration trusts a fan's RPM over a sub-floor stall reading, derives the sustain floor across
  misaligned sweeps, and corrects the inverse duty map's boundaries
- Duplicate device UIDs no longer drop devices from AMD and liquidctl repositories
- Name overrides survive a save error instead of losing the cascade
- REST and gRPC server startup are decoupled, so one failing does not block the other
- Chart axis titles no longer overlap the neighbouring axis, and the temp line is clamped to range
- Charts and their observers are torn down when a page unmounts, which was the main source of memory
  growth in the desktop app over long sessions
- AMD zero-RPM support is detected by reading the firmware setting rather than guessing, a failed
  curve apply is aborted instead of half-written, and an EIO now says what caused it
- The desktop app no longer loops on reconnect notifications, applies certificate validation without
  a restart, and raises its window when tray-mode authentication fails
- The desktop app keeps only one daemon health probe in flight and restarts its connection loop when
  the event stream answers 401, instead of sitting on a dead session
- Korean locale detection, translations synced across all supported locales, and translations that
  had drifted from the English source refreshed
- Disabled IP family is logged at info instead of warning
- FIFO pairing could wedge the test suite, and sysfs read tests handle ENODATA
- SATA drive UIDs are derived from stable hardware identity, WWID first and then serial, with
  existing settings copied forward, so a drive keeps its settings across reboots and reconnects
  (#599)
- Drive power state is also read through SAT passthrough, so a sleeping drive is not woken to be
  measured
- A transient read failure on a File custom sensor no longer drops the sensor
- Each LCD channel renders to its own image file, shutdown settings whose image is gone are dropped,
  and the stock image is used when a configured shutdown image cannot be read
- Alerts re-evaluate when a source is removed, an edit that clears an alert notifies, an announced
  Error survives an edit, messages name the sensor that left the watch list and use resolved channel
  labels, the alert count follows silence expiry, and Error alerts are listed on Home
- Off-scheme colors and tag severities are drawn from the themed tokens
- The search field keeps a focus ring only for keyboard users and drops it after taking a result
- The Qt tray alert icon keeps its `-symbolic` suffix and falls back to the pre-rename name
- The application SVG opens within gdk-pixbuf's 256-byte sniff window, so more icon loaders render
  it
- A Standard Function with a maximum step size advanced only one step every 30 seconds once the
  temperature went flat, because the step limiter stopped running and the safety latch was left to
  move the fan. The limiter now carries the ramp through to its target, including the last step to
  0% or 100% when "Always apply 0% / 100%" is enabled, and the Threshold Hopping tooltip says that
  the maximum step size is always respected (#602)
- Malformed HTTP Basic credentials are rejected instead of panicking the request
- Repeated daemon warnings are reported once per outage rather than every tick.

### Removed

- The EMA Function type. Existing configurations are permanently converted to Identity on load; use
  an EMA Custom Sensor for temperature smoothing
- JSON theme file import and export. Theme codes are now the way to share a custom theme
- The legacy shell and Control views, and the per-device Settings tab
- PrimeVue, element-plus, vue-flow and radix-vue dependencies
- The `notify` subcommand, and the unused `colors` field from the LCD settings enum
- The gRPC server reflection service, and its build dependency

### Security

- Device and channel name overrides reject injection-capable characters
- Sensor and channel labels are escaped in the chart tooltip, which is built as markup
- The desktop app pins and validates the daemon's TLS certificate and confines its web engine to the
  daemon it is connected to
- The desktop app's settings file is owner-only, and superseded access tokens are deleted
- npm dependency install scripts are denied during the UI build
- Backup archives are created owner-only, bounded on extraction, and restore only files listed in
  the manifest; restored credentials are written owner-only
- Dependencies updated to clear audit advisories
- Plugin services run with new privileges denied, and plugin folder ownership is hardened
- Failed authentication attempts are throttled per client address

## [4.3.1] - 2026-05-23

### Added

- True Duty Mapping calibration for RPM-reporting fans and pumps (#499, !492)
- Automatic kick-in boost detection during calibration, with user-configurable boost duration and
  walk-down behavior (!492)
- Disconnected fan and diagnostic reporting during calibration (!492)
- Calibration popover available from a channel's Advanced Settings and from the Controls overview
  page, with a duty-rpm relationship graph (!492)
- Reset button for Table View statistics (!493)
- Quick-menu links for creating a new Dashboard and a new Mode (!495)

### Changed

- Table View statistics are now calculated in the daemon and span the full daemon runtime instead of
  the 1-hour status history (!493)
- Table View layout reduced wasted space, joined rows for channels with multiple sensors, improved
  smaller-screen readability, and now respects device colors (!493)

### Fixed

- Custom lighting modes are now usable by device plugins (#582, !494)
- Long-running drivetemp ioctl tasks now handle drives that take 9+ seconds to spin up (#579, !491)
- Enabling manual fan control now forces a write even when already at the target duty, fixing
  hardware like the ASUS NCT6799D where the BIOS otherwise reverted to a curve or default speed
  (!490)
- Collector sensors that report a 0 value at startup are now handled correctly in daemon stats
  (!493)
- JS error on legacy browsers (Qt Chromium on Ubuntu 22.04/Bookworm) caused by an upstream polyfill
  behavior change (#577, !489)
- Stress test watchdog occasionally reporting jobs as overrunning, with improved process shutdown
  logic (!495)
- Dashboard time axis being pushed off the page when changing filters in a smaller window (!495)

## [4.3.0] - 2026-05-10

### Added

- Time Average custom sensor for smoothing temperature inputs over a configurable window (#456,
  !485)
- EMA custom sensor that will gradually replace the EMA Function type (!485)
- "Bypass Min at Extremes" Function setting for fan curves (!484)
- Theme code support for exporting and importing custom UI themes via short codes (!488)
- Choose startup page setting, defaulting to Info and Tools (!481)
- Channel in-use as temp source check before disabling, with detailed error message (!483)
- Curve point limit hints shown in the Profile View and fan control wizards (!481)
- Failsafe fallback values are now used for missing Custom Sensors sources
- Streaming extractors and per-channel staleness ticking for hwmon devices, so only stale channels
  fall back to failsafe values (!479)
- Round-robin sensor reading, per-read permits that interleave reads with writes, and coalesced fan
  writes for hwmon devices to improve slow device handling (!480)
- Duty cache and command deduplication to reduce redundant work on slow hwmon and liquidctl devices
  (!480)
- Concurrent application of startup and wakeup device settings (!480)
- Hwmon initialization timeout so a broken device cannot hang daemon startup (!480)
- Pending operation cancellation on shutdown (!480)
- Hwmon raw read debug logs and runtime error logging for power and temp sensors
- Unmanaged and Read-only subtext for appropriate fan channels in the main device menu

### Changed

- Default Profile renamed to "Unmanaged" and surfaced as a separate setting rather than a Profile,
  with reduced visual priority in the menu and applicable fan settings (!481)
- Tour steps rewritten and reordered, with two tour options: quick and thorough (!481)
- General settings renamed to User Interface settings (!481)
- Auto-created "My Profile" and "My Function" are no longer added on first start (!481)
- Session expiry extended, and the UI now refreshes automatically when the session cookie expires
  (!482)
- Login lockout and reset-password flows hardened against edge cases (!482)
- `plugins_dir` is now derived from `data_dir`, so overriding `data_dir` is sufficient for most
  setups
- Tooltip styling refined (alignment, single-pixel table separators, softer borders)
- Improved hwmon shutdown resilience, sleep handling that no longer blocks the daemon loop, and
  better handling of blocking ioctl calls for drivetemp (!479)
- Improved Forgot Password link (!482)
- Added mini getting started steps to the Tour and Info & Tools page
- Aligned and centralized timeouts throughout the daemon
- Decoupled hwmon read permit timeouts from poll rate, allowing slow devices more time to respond
  before timing out
- Many upstream dependencies updated

### Fixed

- Thinkpad dGPU temp sensor error when the GPU is powered off (!486)
- Failsafe values are now correctly applied for failed hwmon reads, and missing fan duty/rpm returns
  cached or failed values instead of none (!479)
- Overlay and Mix profiles now output a duty right away when first applied to an additional fan
  channel
- Disabled devices are excluded from new-device detection (best effort) (!480)
- In-flight hwmon writes now pick up the newest waiting value instead of an older one (!480)
- Forgot Password link is shown when changing the password (!482)
- Aqua initialization log only shown once instead of repeatedly
- Read-only fan tooltip, popover style, and stacking emitters
- Missing alert settings in the wizards and various small style alignment issues

## [4.2.1] - 2026-04-21

### Changed

- Stress-ng capability checks at startup removed, users choose which stress tests to run (#572,
  !477)
- Watchdogs added to ensure stress-ng processes are cleanly killed in edge cases

### Fixed

- Potential hang when D-Bus does not respond (!478)
- Several issues on some systems with stress-ng
- UI cache is no longer cleared on version mismatch, which could cause an issue.

## [4.2.0] - 2026-04-20

### Added

- Automatic detection of added or removed devices at runtime, with desktop notifications via SSE and
  browser push support (!455)
- Built-in CPU, GPU, RAM, and drive stress tests for easy profile and fan curve validation, using
  stress-ng when available (!453)
- Full-page views for plugins, a dedicated Plugins overview page, plugin enable/disable, and
  alphabetical ordering (!458)
- Sensors Detect and device change detection toggles in settings (!457)
- Plugin data proxy for safely retrieving custom data from plugin services (!473)
- Allow Fixed profiles as members of Mix profiles (!471)
- Advanced Device Setting for per-device Command Delay to handle device timing issues (!465)
- Control Flow interactivity improvements: clamp to content, panning limits, separate columns for
  parents and children, more space for large charts, and switching profile sources directly from
  profile and fan nodes (!463)
- Support for the liquidctl ga2lcd device driver (#571, !464)
- NVIDIA GPU hotspot temperature reporting (!456)
- Advanced Device Setting to enable AMD GPU Overdrive at the kernel level with improved amdgpu
  logging (!474)
- Thinkpad auto-mode switch on system suspend as a workaround for hardware issues (#550, !459)
- Improved Alert Logs: better handling of hard shutdowns and restarts, larger retention, search
  input, and paginator at the top (!452)
- Log filter query parameter on the standard LCD settings API (!466)
- Detected channels and temperatures now included in device info log output (!468)
- "What's New" link in the UI pointing to the changelog (!461)
- Animated logo driven by the UI eye candy setting
- Versioned cargo vendor release asset (!448)
- Guidance for viewing plugin service logs across supported init systems (!472)

### Changed

- Plugin data and session data moved to a dedicated data directory, separate from config (!451)
- Alert log directory moved to the data directory (!452)
- OpenRC systems now use service-daemon for plugin service management (!472)
- Hwmon and liquidctl devices now use shared failsafe metric values (!455)
- Thinkpad device settings moved into the Advanced Device Settings popover
- Switched the daemon's TLS backend to ring for broader platform compatibility
- Reduced some liquidctl startup warnings to info level for CoolerControl logging
- liqctld processes now runs unbuffered for improved log output

### Fixed

- Issue when a service plugin device channel failed at startup left data missing (!467)
- Skip device port scanning when Secure Boot is enabled, logging info instead of a warning (!454)
- Failsafes are now also applied to hwmon fan-only devices (!465)
- NixOS hwdata pkg-config path resolved at build time (!449)

### Security

- Updated various dependencies with security advisories

## [4.1.0] - 2026-03-21

### Added

- Tags for fans, displayed in the main menu and used for applying profiles/filters (#295, !436)
- Prometheus metrics endpoint (#366, !431)
- Access Token write access toggle (!434)
- Support for liquidctl ControlHub driver (#559, !433)
- Qt App and daemon version comparison dialog, helping with system package updates (!434)
- Auto-responsive Controls view (!437)
- Control Flow button and icon in the navigation (!437)
- Fast drawer for changing Control Flow node settings (!437)
- Mode name display in main menu on LCD and lighting channels (!443)
- Handling for more pwm auto no-read cases (dell_smm) (#557, !440)
- New password dialog flow with improved UX (!438)

### Changed

- Control Flow charts now shown for manual and default settings (!441)
- Channel Control Flow pans on scroll instead of zooming, consistent with other pages (!437)
- Improved default profile info message (!441)
- Improved Command usage in the Qt desktop app (!434)
- Consolidated config file paths with environment variable override support (!438)
- Replaced some dependencies with a custom implementation (!438)
- Improved triple EMA smoothing algorithm for fan control stability (!438)
- Improved temperature and duty-based function processing to reduce oscillation (!444)
- Tweaked release profile: use thin LTO for faster builds with minimal performance difference (!438)
- Build codegen-units set to an optimized in-between value (!438)
- Adjusted udevadm settle timeout and logging (!437)
- Improved shell command logging, de-escalating non-critical errors (!437)
- Make forgot password tooltip more obvious (!434)
- Token dialog styling improvements (!434)
- Small bump in allowed password attempts in short period (!434)
- Various dependency updates (!438)

### Fixed

- Stall issue with function small fan steps and downward_only settings (!444)
- Duty comparison used with temps in standard function processing to prevent edge cases bypassing
  downward hysteresis settings (!444)
- Eye candy animation dashboard bug when zoomed in, where underlying data kept updating (!444)
- Console warnings about not found component (!444)
- Stack size sometimes off by one, which could introduce a delay in fan application (!444)
- Entire point entry in points table is now clickable for easier selection (!443)
- New devices now appear at the top of the menu (!443)
- Issue when Mix profiles are assigned to channels and members of other mix profiles (#565, !439)
- Plugin shutdown error on system shutdown when systemd has already stopped it (!437)
- Click propagation issue with sub-popovers (!436)
- Missing status readings for the Aquacomputer D5 (#560, !432)

### Security

- Local patch applied for time crate stack exhaustion vulnerability (RUSTSEC-2026-0009) (!442)

## [4.0.1] - 2026-03-08

### Fixed

- Issue with bundled UI assets put in wrong directory

## [4.0.0] - 2026-03-08

### Security

- TLS/SSL enabled by default for all new installs using auto-generated self-signed certificates
  (!403)
- Access Token Authorization support for API clients and integrations/plugins
- Authentication is now required for almost all endpoints
- Persistent sessions with 30-day expiry
- Login attempt blocking after repeated failures
- Password strength meter and requirement to provide existing password when changing it
- Default password is no longer accepted; users are prompted to change it on first use
- Web security headers added to all API responses
- Restricted file permissions for TLS key and plugin config files
- HTML escaping in the log viewer to prevent injection
- Alert command inputs are now sanitized
- CORS origin and related settings are now configurable
- OpenAPI spec is only exposed in debug builds
- Fixed command injection vulnerability CVE-2026-5208 (reported by lassi-3)
- Fixed exposed hardware info vulnerability CVE-2026-5300 (reported by lassi-3)
- Fixed XSS injection vulnerability CVE-2026-5301 (reported by lassi-3)
- Fixed CORS vulnerability CVE-2026-5302 (reported by lassi-3)

### Added

- New `cc-detect` tool, improved sensors-detect for Super-IO hardware detection and diagnostics,
  integrated into the project as a workspace crate (!424)
- New Controls page with clickable, interactive Control Flow charts showing the full pipeline from
  sensors through functions and profiles to device channels (!418)
- LCD and Lighting channel nodes added to the Controls overview and Control Flow charts (!418)
- Controls and minimap navigation for Control Flow charts (!418)
- Animated time charts (toggleable via eye candy setting) (!422)
- LCD shutdown image support: configure a custom image to display on LCD screens when the daemon
  shuts down, with API endpoints and persistence (!417)
- Sum Mix Function: combine multiple profile outputs by summing their values (#535, !421)
- Mix Profiles now support a single-level parent-child relationship for more flexible composition
  (#535, !421)
- Points table overlay on the profile editor for precise numeric entry of curve points, including in
  the wizard and on Overlay Profiles (#294, !412)
- Plugin restart button in the plugin UI (!409)
- OpenRC user-level services and permission handling (!425)
- OpenRC support in Docker images (!423)
- gRPC reflection support
- Lian Li Uni Hub device fan control mode application (!405)
- More liquidctl Aquacomputer sensors supported with improved handling and validation (#539, !419)
- GPD_FAN device support (#547, #549, !420)
- Increased hit area for clicking and adding points on profile lines
- Lock icon in the UI indicating when the default password is still in use
- Extended maximum sensor and channel name length limits
- CLI option to force usage of NVIDIA CLI tools when NVML is not available
- Environment variable overrides for TLS certificate and key paths
- Extra Chromium flags can be passed to the Qt desktop app (!415)

### Changed

- Devices are now listed first in the navigation menu by default (!426)
- API servers run on a dedicated thread (!411)
- Hot hwmon sysfs paths are cached to reduce repeated string formatting overhead (!411)
- Desktop app connection retry count increased; retries added for transient daemon unavailability at
  startup
- UI reloads immediately after the system resumes from suspension (!406)
- Plugin version and URL are now shown in the plugin settings UI (!397)
- Session expiry extended to 30 days
- Various safety and minor performance improvements throughout the daemon (!426)
- Log levels adjusted for various API errors and session store messages
- Various dependency updates (npm and Cargo)

### Fixed

- 24-hour time format now respected throughout the UI (!416)
- KDE persistent notifications fixed
- GPD_FAN device pwm mode handling corrected when device is in auto mode (#547, #549, !420)
- Live duty and RPM values now shown correctly for manually controlled fans without causing viewport
  shift (!426)
- UI no longer fails to reload after the system wakes from sleep (!408)
- Negative zero no longer displayed in metric values in some cases
- Copy to clipboard now works correctly in the Qt desktop app (#551, !413)
- Plugin iframes from the same origin are now properly allowed (#551, !413)
- Session validation correctly fails when the default password is in use (#551, !413)
- Password change now triggers the UI window to appear when required (#551, !413)
- Persistent cookies now correctly synchronized for the Qt network manager (#551, !413)
- Custom sensor node names now use the user-defined name in Control Flow views (!418)
- `Enter` key now saves for name-only entity dialogs
- Lian Li Uni Sync channel names corrected (!405)

## [3.1.1] - 2026-01-10

### Changed

- excluded it87 driver when detecting firmware profile support (not working)
- expose gRPC port by default in docker images
- plugin UI improvements
- changed default socket location for device service plugins
- various dependency adjustments to help with packaging efforts

### Fixed

- long standing issue with a held-back dependency
- unprivileged plugin service user should be a system user

## [3.1.0] - 2026-01-03

### Added

- support for applesmc and macsmc-hwmon drivers
- Advanced Device Settings per device
- direct-access device setting for all liquidctl devices that also have a hwmon driver
- convience device setting for swapping driver types
- support for dynamic CPU Cores (#529)
- plugin system (beta) for device and integration services
- ability to connect multiple daemons together (read-only)
- groundwork layed for plugins to extended functionality and integration with other services
- additional Alert options: notifications, audio, shutdown
- system tray icon displays badge when alert or error is present
- information tooltip when using a Default Profile to explain it's effects on various device drivers
- new Function settings: asymmetric and fixed step sizes, plus threshold hopping toggle
- channel and entity names can now be directly edited directly on their respective pages by clicking
  on them
- device and entity menu drop-down border colors
- mobil menu and drawer for smaller screens

### Changed

- improved support for liquidctl Corsair PSU drivers (#530)
- improved resilience, logging, and retry behavior for liquidctl devices at boot. (#531)
- improved handling of Kraken bucket errors (#532)
- alert states are always reevaluated on startup (#489)
- improved UI asset caching
- UI asset compression by default
- improved handling of slow connections to the UI
- app info page and log view improvements, including auto-scroll to bottom and an expand view
  button.
- improved various description and tooltips text throughout the app

### Fixed

- Aura LED device issues at startup (#531)
- move-to-top issue with pinned menu items
- issue where using the move-top-top buttons didn't save the menu state
- various Gnome related issues around notifications and the system tray
- default device colors not changing with theme change

## [3.0.2] - 2025-11-03

### Added

- firmware profile support for various HWMon drivers (!366)
- simulated zero-rpm mode for Nvidia GPUs that don't support 0% manual fan speed (#523)

### Changed

- minor liqctld improvements (!363)
- improved downstream packaging support (!364, !365, !369)
- improved UI reconnection logic (!368, #520)

### Fixed

- legacy Asetec/Kraken device support (#515)
- liqctld shutdown issue (!367)

## [3.0.1] - 2025-10-04

### Changed

- improved multiple-UI reconnection handling

### Fixed

- liqctld service failure affecting some liquidctl devices
- RPM warning about unversioned obsoletes

## [3.0.0] - 2025-10-03

### Removed

- The `coolercontrol-liqctld` package and service has been removed. The service has now been
  embedded in the `coolercontrold` daemon as a child process (!340)

### Added

- Overlay Profiles: Advanced offset controls on top of base Profiles (!347)
- Custom Sensor Offset and parent-child chaining (!346)
- Custom Profile temperature ranges (!344)
- Ability to import and export color schemes
- API changes to help 3rd party integrations
- Keyboard shortcuts for common navigation (!349)
- New device/main menu: drag and drop device and sensor sorting, pinned sensors, host name,
  additional submenu options, color control for device and entity titles, and improved usability and
  performance (!339)
- Firmware-controlled profile support for some AMDGPUs and liquidctl devices. (hwmon device support
  coming soon) (!354)
- Foundation for more advanced device and channel specific controls
- Min and Max CPU core frequency metrics
- Mix Profile difference mix function (!348)
- Ability to change liquidctl log level with environment variable

### Changed

- New Color Picker UI component
- Various logging improvements
- the `liqctld` service logs are now unified with the daemon's normal log output
- Nearly all dependencies upgraded, including several major version changes
- Website and documentation improvements
- Improved metric standards in the UI (!345)
- UI Performance and reloading improvements

### Fixed

- Issue with 24h time format
- Issue with minimum fan duty threshold (!338)
- Various minor bugs and UI issues

## [2.2.2] - 2025-07-18

### Added

- Support for devices that only have non-controllable fans (#465)
- aarch64/arm64 & musl build support (!327, #475)
- Support for raspberry cpus (!329)
- DockerHub builds (!331)
- Alert warmup duration (#466)
- Show all sensors with chart toggle (#480)
- Show running instance when starting desktop app (#453)

### Changed

- Updated dependencies (!336)

### Fixed

- liquidctl Coolit driver support (#467)
- Hover menu not displaying correctly (#468)
- ThinkPad full-speed mode not disengaging (#470)
- Daemon status translation key (!328)
- Duplicate welcome text (#477)
- Minor Alerts related issues (!333)

## [2.2.1] - 2025-06-13

### Added

- Improved security and quality checks for the GitLab CI Pipeline (!312)

### Changed

- Improved test coverage for main control engine (!315)
- Updated copyright year (!316)

### Fixed

- Disabled support for AsusRyujin liquidctl driver (#457)
- Removed no longer used title (!318)

### Security

- Vulnerability issue with dependency (!314)

## [2.2.0] - 2025-05-31

### Added

- Support for older Intel CPUs (#437)
- Support for liquidctl MPGCooler driver (#436)
- Support for liquidctl AsusRyujin driver (#441)
- Support for liquidctl Coolit Hydro GT driver (#442)
- Zero Temperature Drive Power State (#443)
- Project Vision document (!297)
- International Language support i18n (!296 @kuilei0926)
- Fan control and entity creation wizards (!305)

### Changed

- Dependencies updated (!308)
- Reduce log level for drivetemp slow devices (!287)
- Improved code documentation and log messages
- Various minor implementation improvements
- UI Refresh no longer needed for theme changes (!296 @kuilei0926)
- Load libdrm_amdgpu dynamically (!303)

### Fixed

- Added liquidctl initialization retries and max startup delay (#438)
- Badge links in docs (!304 @pallaswept)
- Daemon crash in some rare situations (!294)
- Minor OpenAPI documentation (!301 @caferen)
- Missing metrics for single Dashboards (!306)
- Long float values in Alert logs (!307)

## [2.1.0] - 2025-04-05

### Added

- New Icons including symbolic icon (!279)
- Zero RPM feature support for RDNA3/4 AMD GPU fan control - kernel version dependant (#386)
- Improved RDNA3/4 AMD GPU support, logs and docs (!280)
- Nvidia fan RPM support - upstream work (!270)
- Support for general HWMon device Power metrics (watts) (#422)
- Full-screen support for Web UI & Desktop app (!284)
- Full-Page feature for Dashboards (!284)
- Enhanced system information logs by default (!281)
- Link to Hardware Support docs in Device Settings (!281)

### Changed

- Continued log improvements for various situations (!278)
- Fallback icon logic and badge icon placement improvements (!279)
- Improved liqctld unix socket connection pool handling (!277)
- Improvments to Startup Tour (!281)
- Dependencies updated
- Build pipeline updates

### Fixed

- Issue when setting AseTek AIOs as either modern or legacy versions (#421)
- Handling for devices that do not have a writable pwmN_enable for fan control (!278)
- Issue on some systems with socket connection issues (#424)
- Issue where changing the Profile Type didn't count towards unsaved changes (!285)
- Minimum Profiles reqiured for Mix Profiles are now properly evaluated (!278)

## [2.0.1] - 2025-03-20

### Added

- Introduction Video in repo readme

### Changed

- Improved log messages and log levels
- Improved handling of invalid settings
- Updated URLs and screenshots in app metadata
- Force disable Qt debug logs by default

### Fixed

- Add missing desktop application Qt dependencies for 22.04 Ubuntu based distros (#408) (#409)
- Replaced unsupported JS functions for Qt 6.2.4 (#408) (#409)
- Model type for liquidctl speed profiles (#411)
- URL for hwmon kernel documentation (#414)
- Home icon for new Dashboards in main Tree Menu
- Bypass pwmN_enable setting for devices that don't support it (#407)

## [2.0.0] - 2025-03-15

### Added

- A new custom UI theme (#340)
- Dashboards (#296) (#337) (#356) (#395)
- Power usage display for CPUs and GPUs that support it (#355)
- Desktop notifications for important events and issues
- Alerts to be notified if temperatures or fan speeds exceed an expected range
- Application status badge with daemon health status
- Polling rate controls (#371)
- LCD loop over gifs folder feature (#76) (#364)

### Changed

- Many changes made for this major release for every component
- Modes UX and business logic has been reworked
- Disable (formerly Blacklist) devices and sensors more easily
- New Desktop Application based on Qt, improving usability and performance (#321) (#229) (#282)
- Various Daemon improvements (#237)
- All readme's have been refreshed

### Fixed

- Many small and larger bugs fixed, too many to list.

### Dependency

- Most all dependencies updated to latest versions

## [1.4.5] - 2024-12-14

### Added

- Support for AMD APU processors (#352)
- Support for virtual HWMon drivers (#376)

### Changed

- Use versioned NVML system library

### Fixed

- Infer standard http ports from the URL (#378)
- Incorrect WMClass name in desktop entry (#238)

### Dependency

- Most dependencies updated to latest versions

## [1.4.4] - 2024-11-02

### Added

- Debian Trixie package for Cloudsmith

### Fixed

- issue with sensor updates and chart changes from upstream dependency changes

## [1.4.3] - 2024-11-01

### Added

- Emergency mode for missing devices and sensors for active Profiles (#357)
- Liquidctl integration toggle (#367)

### Removed

- Some pre-1.0 deprecated configuration settings

### Fixed

- Several minor Modes-related issues
- Config saving issue (#359)
- Gnome + Wayland Desktop app / Tauri issue (#358)
- Profile deletion issues (#365,#363)

### Dependency

- All dependencies updated

## [1.4.2] - 2024-09-27

### Changed

- Improved the liquidctl and hwmon duplicate device filter logic
- Dependencies updated

### Fixed

- liquidctl asetek device handling caused crash of liqctld service (#348)
- Workaround for upstream issue causing checksum failure in networkless build setups (#349)

## [1.4.1] - 2024-09-21

### Added

- Show information popup about running lm-sensors (!223 @caferen)
- Option for the daemon to compress API responses (#318)
- Non-controllable HWMon fans are now viewable in the UI (!216 & !229)
- New Krakens to the duplicate device filter (!218)

### Changed

- Arch install instructions to include coolercontrol-bin AUR repository (!221 @caferen)
- Improved daemon logging and hwmon handling (!216)
- Daemon efficiency improvements (!219)
- Increased UI default timeout to help with some edge cases (#346)
- Allow doc_lazy_continuation lint (!226 @caferen)
- All dependencies updated

### Fixed

- Memory leak issue with the desktop application (#345)
- Display issue with custom sensor dialog when selection > 10 temp sources (#336)
- Crash when opening second instance of desktop application (#325)

## [1.4.0] - 2024-07-27

### Added

- AMD GPU RDNA 3 fan control (#265)
- NVML usage for Nvidia GPUs (replaces CLI tools) (#288)
- Proper AMD GPU device names from DRM drivers
- PCI ID lookup for hwmon devices
- Various testing scripts for testers
- Option to disable duplicate liquidctl/hwmon device filter
- Vendored build artifacts

### Changed

- Major Tauri upgrade - includes dependencies (#286)
- Chart rpm/mhz axis scaling limits removed
- Improved testing artifacts in merge pipelines
- Cleaned up some log messages
- Force application of speed setting when applying a Profile to an additional device channel
- Extend max sensor name length and overflow (#315)

### Fixed

- Top level icon under KDE Wayland (#291)
- Issue with GPU Frequency chart colors not persisting
- Handle hwmon fan rpm invalid value
- Issue with empty liquidctl device initialization response for some devices (#299)

## [1.3.0] - 2024-06-07

### Added

- Refresh button added for the Desktop Tauri App
- Logout option added along with some minor improvements to the login flow
- Webkit2gtk lib to Desktop App AppImage
- Additionally saving of window state when closing to tray
- Examples for users to see how to script their own device changes
- System and High contrast color themes options
- Frequency sensors for CPUs and AMD GPUs
- Zoned chart tooltips and zoom ability
- Scrolling ability for all number inputs
- Time range for time charts is now customizable and scrollable

### Changed

- UI theming has been significantly refactored for improved maintainability
- Moved temperature sensor names out of the status entity
- Status properties are now serialized dynamically to reduce overhead
- Improved some internal logic
- Documentation improvements
- All major and transient dependencies updated
- Moved chart line thickness setting into overview chart with dropdown selection
- Upon starting a second instance of the desktop app, the running instance's window will show

### Removed

- Deprecated settings options since 1.0
- Deprecated APIs since 1.0
- Deprecated Compose Repository since 1.0
- Other deprecated UI and daemon code since 1.0

### Fixed

- A Mode was not sometimes shown as active when it contained a default Profile
- Wrong line assigned to sensor in the overview chart for some liquidctl devices
- Firefox bookmark and history icon bug workaround

## [1.2.2] - 2024-04-13

### Fixed

- initial window size on KDE Wayland caused window decorations to be off-screen on some setups
- scheduler panic caused by upstream issue when DST ends

## [1.2.1] - 2024-04-02

### Fixed

- issue with swapping Mix Profiles on the same device channel

## [1.2.0] - 2024-04-01

### Added

- special handling for ipv4-only and ipv6-only setups for UI and daemon (#252)
- config file configuration for the daemon address and port (#249)
- configuration of the UIs connection to the daemon in the UI (#249)
- improved handling of network latency for remote setups (#249)
- system-wide Modes feature (#226)
- NixOS install info to the readme (#134)
- file based Custom Sensors (#157)
- Ubuntu 24.04 release package
- LMDE Bookworm release package
- Mix Profiles feature (#123 from @caferen)
- openrc service files for those that want them

### Changed

- improved RPM Axis scaling for Overview
- nearly all dependencies updated
- improved settings sidebar
- cleaned up logs
- some smaller UI improvements
- improved Custom Sensor adding and editing UX
- startup delay option for the Desktop App

### Fixed

- Fedora package dependency (#257)
- responsive UI issue with the Profile Editor in the Desktop App
- use default C locale for all shell commands (#260)
- add additional Xauth location (#259)

## [1.1.1] - 2024-02-16

### Added

- show current temps in temp source dropdown menus (#247)

### Changed

- unified enter key action and input text field focus for dialogs

### Fixed

- incorrect dependency in the debian package
- improved login handling (#251)
- rpm scaling issues
- manual duty control for non-duty reporting devices (#254)
- changing-xauth handling for NVidia devices (#250)

### Dependency Updates

- NPM:
- uplot to 1.6.30
- vue to 3.4.19
- element-plus to 2.5.5
- types/node to 20.11.19
- vitejs/plugin-vue to 5.0.4
- sass to 1.71.0
- vite to 5.1.3

## [1.1.0] - 2024-01-31

### Added

- improved documentation for Ubuntu 22.04/LTS installations (#241)
- setting to enable starting of desktop application in system tray (#230)
- sensors-type controls, rpms, and line thickness settings added for system overview graph (#231)
- system overview table option (#153)
- delta mix function for custom sensors (#246)
- improved security with authentication for device-controlling APIs

### Fixed

- UI issue with Corsair Command Pro (#240)
- outdated WM Class in desktop file (#238)
- uncaught exception in coolercontrol-liqctld for certain errors (#244)

### Dependency Updates

- Rust:
- env_logger to 0.10.2
- clap to 4.4.18
- chrono to 0.4.33
- regex to 1.10.3
- gifski to 1.14.1
- imgref to 1.10.1
- uuid to 1.7.0
- all tauri plugins to current git version
- NPM:
- axios to 1.6.7
- vue to 3.4.15
- element-lus to 2.5.3
- types/uuid to 9.0.8
- types/node to 20.11.7
- vue/test-utils to 2.4.4
- jsdom to 24.0.0
- sass to 1.70.0
- vite to 5.0.12
- vitest to 1.2.1

## [1.0.4] - 2024-01-15

### Changed

- nothing, but there was a hiccup in the committed release changes.

## [1.0.3] - 2024-01-15

### Fixed

- issue with Intel CPUs not being correctly parsed

## [1.0.2] - 2024-01-14

### Changed

- hwmon label handling is improved
- UI channel sorting is improved and follows hwmon order
- internal hwmon channel names are now proper identifiers

### Fixed

- issue where a specific liquidctl device option caused the UI menu to not display
- systemd issue where restart wasn't working as intended
- issue where certain hwmon devices returned an error when trying to control the fans

### Dependency Updates

- Rust:
- clap to 4.4.16
- anyhow to 1.0.79
- tokio to 1.35.1
- tokio-graceful-shutdown to 0.14.2
- async-trait to 0.1.77
- actix-web to 4.4.1
- actix-cors to 0.6.5
- serde to 1.0.195
- serde_json to 1.0.111
- sysinfo to 0.30.5
- psutil to 3.3.0
- nu-glob to 0.89.0
- yata to 0.6.3
- tiny-skia to 0.11.3
- image to 0.24.8
- tauri-build to 1.5.1
- tauri to 1.5.4
- all tauri plugins to c5e8cd31ec86ba7ddcd524f1377a5bf09229fb9e
- NPM:
- axios to 1.6.5
- uplot to 1.6.28
- vue to 3.4.13
- element-plus to 2.5.1
- types/node to 20.11.0
- vitejs/plugin-vue to 5.0.3
- jsdom to 23.2.0
- sass to 1.69.7
- vite to 5.0.11
- vitest to 1.2.0

## [1.0.1] - 2024-01-12

### Changed

- default profiles and functions are now more clearly non-selectable and non-editable

### Fixed

- issue with some systems not showing fans as controllable

## [1.0.0] - 2024-01-07

### Added

- re-usable profiles
- functions with advanced settings to apply to your profiles
- Custom Sensors
- devices can be easily blacklisted
- lots of new features in the new UI (too many to list)

### Changed

- The entire GUI has been rebuild from the ground up

### Fixed

- lots of smaller bugs (too many to list)
- the issues with the previous UI should be gone now, as it's been replaced

### Removed

- the Python GUI application

### Deprecated

- the previous settings still work, but are no longer supported and will be removed in the future

### Security

- inter-daemon communication is better protected

### Dependency Updates

- nearly everything has been updated

## [0.17.3] - 2023-12-15

### Added

- new UI preview: time format option for the graphs

### Fixed

- issue with the debian builds causing error on some systems
- new ui preview issues:
- delay read-ahead sometimes wasn't working as expected
- some font scaling issues
- improved profiled editor tooltip rendering
- refactored the safety latch so that fan curves are hit after a period of time, regardless of
  thresholds set
- other small issues

### Removed

- builds and packing for Fedora 37 > EOL

### Dependency Updates

- PySide to 6.6.1
- Nuitka to 1.9.5

## [0.17.2] - 2023-11-28

### Added

- ubuntu 23.10 package
- fedora 39 package
- preview of new UI available from Daemon (#220)
- improved image processor for images and gifs in the daemon
- new APIs for the new UI in the daemon
- LED sync, entity removal sync, and reset handling in the daemon
- backup configuration files CLI option for coolercontrold
- migrate to profiles CLI option for coolercontrold

### Changed

- improved installation documentation (#208, #218)
- improved hardware support documentation
- improved no-device handling for coolercontrol-liqctld
- improved and cleaned up output log messages for the coolercontrold systemd daemon
- various cleanups, refactorings and improvements for the coolercontrold daemon in preparation for
  the new UI
- updated CI images and pipelines to support the new UI
- improved configuration handling in the daemon
- more flexible LCD implementation to handle upcoming device screens with various sizes
- use our own error struct in the daemon API for proper error handling & messages
- added a minimum startup pause in the daemon to better handle devices that are time-sensitive at
  boot time
- refactoring of the daemon's profile engine, enabling a whole new suite of features and improving
  maintainability
- all statuses are now cleared upon waking from sleep for an improved UX
- temps are float64 values throughout the daemon enhancing maintainability and sensitivity
  especially for water coolers
- allowed more restarts of the systemd daemon for cases when blacklisting multiple devices in
  succession
- cleaned up new cargo build warnings
- copyrights updated

### Fixed

- handle coolercontrol-liqctld logging levels appropriately (#214)

### Dependency Updates

- Python:
- setproctitle to 1.3.3
- fastapi to 0.104.1
- uvicorn to 0.24.0
- orjson to 3.9.10
- nuitka to 1.9 (gui) and 1.8.6 (liqctld)
- pyside6 to 6.6.0
- matplotlib to 3.8.2
- numpy to 1.26.2
- Rust:
- env_logger to 0.10.1
- systemd-journal-logger to 2.1.1
- clap to 4.4.8
- tokio to 1.34.0
- tokio-graceful-shutdown to 0.14.1
- async-trait to 0.1.74
- reqwest to 0.11.22
- serde to 1.0.193
- serde_json to 1.0.108
- chrono to 0.4.31
- regex to 1.10.2
- const_format to 0.2.32
- nu-glob to 0.87.1
- sha2 to 0.10.8
- toml_edit to 0.21.0
- nix to 0.27.1
- yata to 0.6.2
- tiny-skia to 0.11.2
- gifski to 1.13.1
- uuid to 1.6.1

## [0.17.1] - 2023-09-13

### Added

- more xauthority locations for nvidia support (!102 from @pallaswept)
- support for Corsair iCUE Elite RGB H100i, H150i (#158)

### Changed

- improved systemd service handling for rpm and deb packaging (#145)
- various documentation improvements
- improved documentation for installation from source (#148)
- improved shell command and nvidia-startup resiliency (#156 with @pallaswept)

### Fixed

- issue with the corsair commander pro and internal fan profiles (#155)

### Dependency Updates

- Python:
- liquidctl to 1.13.0
- fastapi to 0.103.1
- uvicorn to 0.23.2
- orjson to 3.9.7
- nuitka to 1.8.1
- pyside6 to 6.5.2
- apscheduler to 3.10.4
- numpy to 1.25.2
- matplotlib to 3.7.3
- Rust:
- log to 0.4.20
- clap to 4.4.2
- anyhow to 1.0.75
- tokio to 1.32.0
- tokio-graceful-shutdown to 0.13.0
- async-trait to 0.1.73
- actix-web to 4.4.0
- reqwest to 0.11.20
- serde to 1.0.188
- serde_json to 1.0.106
- sysinfo to 0.29.10
- chrono to 0.4.30
- strum to 0.25.0
- regex to 1.9.5
- signal-hook to 0.3.17
- nu-glob to 0.83.0
- toml_edit to 0.19.15
- nix to 0.26.4
- uuid to 1.4.1

## [0.17.0] - 2023-07-16

### Added

- wiki pages for detailed documentation, instead of the ever-growing readme file
- packages for Ubuntu 23.04
- packages for Kali Rolling Linux (#136)
- max temperatures to composite device temperatures (part 1 of #123)

### Changed

- replaced the GUI window frame code for improved handling by all window managers (!87)
- adjusted some colors and small layout changes for the GUI
- Kraken Z LCD screen resets to default firmware screen on shutdown (!88)
- dynamic temp handling set to false/off by default (#138)
- various improvements to the documentation
- log level handling improvements for the daemon
- updated the application metadata
- updated the demo video

### Fixed

- reduced GUI segfaults when using the color picker
- poetry script name in readme (!92 from @trumank)
- issue with devices with extreme latency (#115)
- incorrect command spelling (!93 from @ChrisToxz1)
- issue with speed control graph and multiple cpu & gpu temps (#135)
- issue with multiple physical CPUs (#116 and #129)
- rust compile warnings introduced with 1.70.0

### Removed

- package support for Fedora 36 (EoL)

### Dependency Updates

- CI Pipelines:
- Rust to 1.71.0
- Poetry to 1.5.1
- Python to 3.11.4
- Python:
- pyside6 to 6.5.1.1
- matplotlib to 3.7.2
- numpy to 1.25.1
- requests to 2.31.0
- fastapi to 0.100.0
- uvicorn to 0.23.0
- orjson to 3.9.2
- nuitka to 1.7.5
- Rust:
- log to 0.4.19
- systemd-journal-logger to 1.0.0
- clap to 4.3.12
- anyhow to 1.0.71
- tokio to 1.29.1
- async-trait to 0.1.71
- reqwest to 0.11.18
- serde to 1.0.171
- serde_json to 1.0.102
- zbus to 3.14.1
- sysinfo to 0.29.4
- chrono to 0.4.26
- regex to 1.9.1
- signal-hook to 0.3.16
- const-format to 0.2.31
- nu-glob to 0.80.0
- sha2 to 0.10.7
- toml_edit to 0.19.14
- tiny-skia to 0.11.1
- uuid to 1.4.0

## [0.16.0] - 2023-04-23

### Added

- doc about ignoring a particular device
- Multiple Physical CPU support
- setting to show all CPU Core Temperatures if available (Intel)
- setting to allow ThinkPads to spin fans up to maximum possible speed (full-speed) when set to
  100%, with warning dialogs
- convenience dialog to enable ThinkPad fan control
- link in documentation to the default daemon config file for reference
- doc about potential breaking changes while using pre-stable/development release versions

### Changed

- made some improvements tot he CI pipelines
- improvements to sensor data gathering
- all CPU temperature sensors are now available, instead of automatically using a default sensor
  (affects previous settings)
- all AMD GPU temperature sensors are now available (affects previous settings)
- improved CPU temperature control in ThinkPads by showing all available kernel CPU temperature
  sensors, instead of the thinkpad_acpi smoothed CPU values
- improved logging
- LCD single temperature image tweaks
- enable building project with Python 3.11

### Fixed

- issue with LCD temp selection - displayed name
- issue when temperature name changes
- issue with Nvidia GPUs where the display id was not correct when retrieving and applying settings
- display issue with new kraken x53 hwmon driver
- issue with breaking change with PySide 6.5.0
- issue with incorrect GPU temperature when both AMD and Nvidia GPUs were present
- issue with uniquely identifying certain liquidctl devices

### Dependency Updates

- Python:
- nuitka to 1.5.6
- fastapi to 0.95.1
- uvicorn to 0.21.1
- orjson to 3.8.10
- pyside to 6.5.0
- apscheduler to 3.10.1
- matplotlib to 3.7.1
- Rust:
- clap to 4.2.2
- anyhow to 1.0.70
- tokio to 1.27.0
- async-trait to 0.1.68
- actix-web to 4.3.1
- reqwest to 0.11.16
- serde to 1.0.160
- serde_json to 1.0.96
- zbus to 3.11.1
- sysinfo to 0.28.4
- chrono to 0.4.24
- regex to 1.7.3
- nu-glob to 0.78.0
- toml_edit to 0.19.8
- uuid to 0.3.1

## [0.15.0] - 2023-03-14

### Changed

- improved performance and timing of status snapshots for all devices

### Added

- ability to disable a specific device from the daemon config file
- new custom LCD mode for the Kraken Z to display any single temperature

### Dependencies Added

- tiny-skia 0.8.3
- ril 0.9.0

## [0.14.6] - 2023-03-01

### Fixed

- NVIDIA card issue where nvidia-settings is not installed - required for fan control
- speed control graph bug when changing temp sources from dependency update

## [0.14.5] - 2023-02-27

### Changed

- disabled Matplotlib frame caching, which is on by default - no current need.

### Added

- ability to control all the fans on newer Nvidia cards - where more than one fan control is present
- OpenSuse Tumbleweed packaging

### Dependency Updates

- build images to Rust 1.67.1
- matplotlib to 3.7.0
- numpy to 1.24.2
- nuitka to 1.4.8
- fastapi to 0.92.0
- orjson to 3.8.6
- clap to 4.1.6
- anyhow to 1.0.69
- tokio to 1.25.0
- async-trait to 0.1.64
- serde_json to 1.0.93
- zbus to 3.10.0
- sysinfo to 0.28.0
- heck to 0.4.1
- signal-hook to 0.3.15
- nu-glob to 0.75.0
- toml_edit to 0.19.3
- uuid to 1.3.0

## [0.14.4] - 2023-02-14

### Changed

- connecting to each liquidctl device now happens automatically so that certain device properties
  are available at startup
- UI status updates begin at a more appropriate time
- enabled concurrent requests from the UI
- extended the UI request timeout to handle long-lasting requests

### Fixed

- issues with settings the LCD screen on Kraken Z models
- UI issue with AMD GPUs that have more than one temperature sensor
- issue where some devices like the Kraken 2 models where not properly detected
- UI issue when composite temperatures are off and there is a sync error
- a thread locking issue when applying settings that take a good amount of time

### Added

- automatic xauthority location injection for nvidia-settings
- helpful error messages when running as/not as root for the various applications
- checks for various edge cases for better stability
- automatic adjustment of update timing if there is a timing conflict between gui and daemon
- a caching layer for status updates that are blocked by long-running tasks, keeping status response
  times consistent

## [0.14.3] - 2023-02-09

### Changed

- improved the AUR installation documentation and FAQ

### Fixed

- issue with correctly communicating with Kraken Z devices

## [0.14.2] - 2023-02-07

### Changed

- removed openssl system dependency
- improved the debug logging documentation

### Fixed

- issue with coolercontrol-liqctld running as a systemd service
- main issue with using nvidia-settings from a systemd service

## [0.14.1] - 2023-02-06

### Changed

- restructured liqctld package to enable proper python installation

## [0.14.0] - 2023-02-05

### Changed

- project name changed to CoolerControl
- project split is three distinct applications
- GUI component is now a daemon client called coolercontrol
- improved liquidctl multi-device communication
- improved device identity uniqueness
- settings applied on boot instead of Desktop login
- two appimages are now needed, as one needs sudo permissions
- updated all dependencies to current working version
- improved some GUI options with more live-changes
- lots of little improvements throughout the project

### Fixed

- lots of smaller bugs found during the re-write

### Added

- systemd service for all packages
- system daemon called coolercontrold
- system daemon for liquidctl called coolercontrol-liqctld
- all configurations are saved to editable configuration files
- system packaging for deb and rpm for most distributions
- new AUR package that is not compatible with the deprecated coolero one

### Removed

- support for Flatpak - doesn't work for system level applications

### Deprecated

- the Coolero application

## [0.13.3] - 2022-12-11

### Changed

- updated PySide and shiboken to 6.4.1
- updated Numpy to 1.23.5
- updated development & other minor dependencies

### Fixed

- issue with AuraLed devices where initialization reset settings

## [0.13.2] - 2022-11-13

### Changed

- updated PySide and shiboken to 6.4.0.1
- updated matplotlib to 3.6.2
- updated nuitka to 1.2
- updated other minor dependencies
- improved log formatting

### Fixed

- missing pump controls for some Corsair Commander Core devices
- error from Speed Scheduler for device channels that have no duty
- issue in Speed Scheduler where float-based duties lead to unnecessarily applying settings for some
  devices

## [0.13.1] - 2022-10-20

### Changed

- updated liquidctl to 1.11.1
- updated other minor dependencies

### Fixed

- issue where certain devices were receiving a communication timeout - liquidctl issue

## [0.13.0] - 2022-10-16

### Added

- experimental support for Kraken Z LCD screens
- experimental support for aquacomputer devices from liquidctl
- experimental support for Corsair Commander Core XT from liquidctl
- a --debug-liquidctl option for liquidctl debugging

### Changed

- improved liquidctl debugging information
- Allow Coolero to keep running if liquidctl has an unexpected error
- parsing of new temperature sensor names for Corsair PSUs
- upgraded liquidctl to 1.11.0
- upgraded matplotlib to 3.6.1
- upgraded numpy to 1.23.4
- upgrade other minor dependencies

### Fixed

- issue with auto-wired testing VirtualBusDevice

## [0.12.9] - 2022-09-30

### Added

- ability to handle hwmon devices that only have manual mode, aka do not have a pwm_enable
  implementation

### Changed

- the internal scheduler now periodically checks the actual status, to help with instances where an
  external program/command has changed values
- improved logging for hwmon driver limitations
- update CI docker images
- upgraded minor dependencies
- upgraded matplotlib to 3.6.0
- upgraded PySide to 6.3.2
- upgraded Numpy to 1.23.3

### Fixed

- an issue with changed animation initilization with the matplotlib 3.6.0 upgrade

## [0.12.8] - 2022-08-26

### Changed

- updated dependencies

### Fixed

- issue with possible segfault after resuming from sleep

## [0.12.7] - 2022-08-13

### Changed

- updated matplotlib to 3.5.3
- updated other minor dependencies
- removed access to SUPPORTED_DEVICES in liquidctl
- made various documentation improvements

### Added

- experimental support for asus aura led motherboard controller
- CLI option to be able to skip device initialization for script users

## [0.12.6] - 2022-08-04

### Fixed

- added missing udev rules for access to newly supported devices

## [0.12.5] - 2022-08-02

### Fixed

- issue with log error and very fast desktop notifications

### Changed

- updated several dependencies

### Added

- experimental support for NZXT H1 V2 devices

## [0.12.4] - 2022-07-24

### Changed

- Hwmon Support is no longer considered experimental and read-only support is enabled by default
- updated minor dependencies
- readme updates

### Added

- liquidctl devices are reinitialized and settings are re-applied after resume from sleep/hibernate
- dialog window about enabling hwmon write access

## [0.12.3] - 2022-07-12

### Fixed

- Error when applying lighting settings
- Sizing issue for startup delay settings box

### Added

- Pump controls and duty for Corsair Hydro - Pro, Pro XT, and Platinum coolers

## [0.12.2] - 2022-07-10

### Changed

- updated minor dependencies
- updated Nuitka to 0.9.4
- updated Numpy to 1.23.1
- updated liquidctl to 1.10.0
- cleaned up info logs

### Added

- a startup delay settings option

## [0.12.1] - 2022-06-26

### Fixed

- Error when choosing no to close the application

### Changed

- updated Nuitka to 0.9
- updated Numpy to 1.23.0

### Added

- a pwm / dc toggle for hwmon fans that support it

## [0.12.0] - 2022-06-22

### Fixed

- UI error happening after long time of inactive animation
- socket error on connection close and shutdown

### Changed

- updated PySide to 6.3.1
- minor dependencies updated
- improved documentation

### Added

- enabled and updated the collapsable sidebar
- client side window decorations enabling improved wayland support and unified look across
  environments

## [0.11.1] - 2022-06-01

### Fixed

- issue that context menu would stay open when it shouldn't and could cause incorrect profiles to be
  applied

### Added

- copy and paste ability to the custom profile context menu

## [0.11.0] - 2022-05-30

### Fixed

- issue with hwmon devices being cut off on the info page

### Changed

- UI layout improvements
- system tray menu simplified
- improved cursor motion on custom profile graphs
- improved speed graph scaling of various temperature ranges
- refactored daemon implementation for future expansion
- updated minor dependencies
- updated pylint, psutil, nuitka, and numpy

### Added

- right and left movement of custom profile points
- context menu for adding, removing, editing, and resetting profile points
- show current temp and duty on hover
- displayed active area for grabbing points with the mouse
- keyboard support for moving highlighted custom profile points
- keyboard and mouse support for editing profile points and inputting point values
- systemd daemon support

## [0.10.3] - 2022-05-14

### Fixed

- issue when updating the AUR package when already running
- speed graph errors on devices with no duty and 0 rpm being reported
- background efficiency issue when starting minimized

## [0.10.2] - 2022-05-08

### Changed

- greatly reduced cpu usage when running in the system tray
- enhanced the Info page
- updated all links to use gitlab group coolero
- updated code of conduct
- upgraded pylint
- upgraded matplotlib to 1.5.2

### Added

- readme section for Adding Device Support
- CONTRIBUTING.md guidelines
- RELEASING.md guide

## [0.10.1] - 2022-05-02

### Fixed

- issue with Flatpak install on Wayland
- adjusted hwmon filter to always show laptop fans

## [0.10.0] - 2022-04-30

### Changed

- app window size and position are saved by default
- speed profiles are now applied on change - UX is now the same across all control types
- some performance and complexity improvements
- readme improvements
- settings page improvements
- pyside updated to 6.3.0
- setproctitle updated to 1.2.3
- other various dependency updates

### Added

- HWMon support (experimental) - this is a big change for coolero - see the readme
- option to disable dynamic temperature handling of cpu and gpu devices
- display notification when clearing scheduled profiles through None
- None and Default profile states are persisted like the others - they are now more of a usable
  option
- option --export-profiles to export last applied profiles in a usable format to the console -
  helpful for scripting
- composite temperatures like averages and deltas - and an associated option to enable them

### Fixed

- issue where more than one instance of the app could run at a time - using temporary lock file
- showing of random little windows during UI initialization
- edge case where device duty line was incorrect
- issue with flatpak debug log file

## [0.9.0] - 2022-04-06

### Changed

- liquidctl updated to 1.9.1
- mypy updated to 0.942
- pylint updated to 2.13.4
- nuitka updated to 0.7.7
- jeepney updated to 0.8.0
- improved cpu status algorithm efficiency
- due to liquidctl update some devices now read their status from hwmon

### Added

- copyright notice profiles for pycharm
- thinkpad - cpu temp is now read from correct hwmon device
- system overview legend now animates with transparency for improved readability
- fan control for Corsair Commander Core devices

### Fixed

- startup error where there was no gpu name for amd Radeon Graphics chips

## [0.8.5] - 2022-03-25

### Changed

- PySide updated to 6.2.4
- Nuitka updated to 0.7.6
- improved desktop notification experience for KDE

### Added

- log uncaught exceptions with the logger
- info about right click to zoom in system overview

### Fixed

- lighting issue due to recent refactoring
- legacy Kraken device recognition
- legacy Kraken lighting mode issues

## [0.8.4] - 2022-03-19

### Changed

- updated various dependencies
- improvements to the info page

### Added

- keyboard shortcut to reset custom profiles to default
- setting to use a brighter tray icon for visibility
- multiple gpu support for both the system overview and the speed control graphs

## [0.8.3] - 2022-03-07

### Changed

- improved value text positioning for all resolutions in control graphs
- adjust screenshots to standard metadata sizes

### Added

- display temperature value in control graphs
- start minimized setting
- minimize to tray setting

### Fixed

- animation artifacts are finally gone

## [0.8.2] - 2022-03-05

### Changed

- readme improvements
- updated liquidctl udev rules

### Added

- support for Corsair PSUs
- support for NZXT E-series PSUs
- support for Asetek Pro liquid coolers
- support for Hydro Platinum and Pro XT all-in-one liquid coolers
- experimental support for Corsair Commander Core and iCUE

### Fixed

- cpu temp for AMD FX processors
- lighting display issue when no lighting channels were present

## [0.8.1] - 2022-03-03

### Changed

- improved desktop notification so they're not so spamy
- improved wording in apply-udev-rules notice
- updated several dependencies
- when AMD and NVidia GPUs are present, prefer AMD

### Added

- AUR Package
- setting to disable desktop notification if desired
- support for Gigabyte RGB Fusion 2 devices

### Fixed

- issue when only fan controllers without any temp sources are connected
- show only composite temp sources when more than one temp source is available
- issue with cpu name when running a non-english local

## [0.8.0] - 2022-02-27

### Changed

- Breaking Change - new module structure, previously Saved Settings are unfortunately not supported
  and migration is not possible, meaning settings need to be re-applied after this update. This is
  needed to make installation in some situations possible. Preferred to do it now in the development
  version rather than later and foresee no need for such a change again in the future.
- improved appimage builds
- some dependency updates

### Added

- linux distro information in version output

### Fixed

- issue when applying lighting settings for the first time and previous Mode was None
- issue with manual scheduling and the respective threshold counter per setting

## [0.7.2] - 2022-02-23

### Changed

- project upgraded to python 3.10 for all builds

### Fixed

- scheduled jobs loop issue when resuming from sleep

## [0.7.1] - 2022-02-18

### Changed

- description, screenshot and demo updates
- improved background scheduling further
- minor dependency updates

### Added

- warning to update legacy firmware for Kraken2 devices
- desktop notifications for lighting changes

### Fixed

- simultaneous device communication issues
- applying settings at startup issue

## [0.7.0] - 2022-02-12

### Changed

- various readme improvements
- improved startup progress levels
- various code refactorings as things grow
- dependency updates
- small UI improvements

### Added

- lighting control for all currently supported devices
- lighting settings are saved
- handling of sync lighting channels
- system info to version and debug output

### Fixed

- pytest issues after upgrade
- same background scheduler is used for all device communication, reducing concurrency issues

## [0.6.5] - 2022-02-04

### Changed

- updated udev rules list
- upgraded major dependencies

### Added

- support for Aestek Devices (NZXT Legacy & EVGA Coolers)

### Fixed

- issue with dynamic buttons when there are more than 9 devices detected

## [0.6.4] - 2022-02-02

### Changed

- updated dependencies

### Added

- desktop notifications when applying settings to a device

## [0.6.3] - 2022-02-01

### Fixed

- store enough data to fill the new display
- version bump script for application version

## [0.6.2] - 2022-01-31

### Changed

- improved overview & control graph efficiency and responsiveness

### Added

- saving of set profiles
- apply shown profile with simple click
- zooming of system overview graph
- clearing last applied profile by applying the None profile
- setting for applying last applied profile at startup

### Fixed

- pipeline badge
- bug in control graph duty text with graph scaling
- issue with two SmartDevice2 devices

## [0.6.1] - 2022-01-29

### Changed

- use gitlab package registry for release packages
- values of 0% in graphs are now clearly visible
- improved temperature source names and internal flexibility
- use single scheduler for all device communication
- show number meanings on settings page

### Added

- liquid temps are now available as temp sources to other devices
- new temp source composition available, average of all temps.

### Fixed

- issue when NZXT SmartDevice2 fans were set to 0%
- internal and external profile speed setting is handled correctly

## [0.6.0] - 2022-01-25

### Changed

- improved AppImage building
- improved gitlab pipelines
- gitlab issue and MR templates
- removed the display of noise sensors for now

### Added

- New Logo and icons!
- basic application keyboard shortcuts
- smart device speed scheduling - much less usb traffic
- CLI option --add-udev-rule for manual application

### Fixed

- unclean shutdowns
- issue which didn't allow devices without temp probes to be speed controlled
- conflict with same temp source name with multiple devices
- issue with udev rules not being copied for AppImage and Flatpak installs

## [0.5.5] - 2022-01-21

### Changed

- update dependencies: mypy, types-psutil, nuitka, numpy, liquidctl
- set process name explicitly for easier performance profiling
- improved graph data handling and calculation efficiency

### Added

- support for the zenpower driver for cpu temps
- graph smoothing for cpu & gpu rapid fluctuations
- option to set the overview graph duration
- some small preparations for lighting control
- support for liquidctl SmartDevice2 driver
- support for liquidctl SmartDevice driver
- support for 'sync' channel for fans/pumps on devices that support it

### Fixed

- install from source package name
- catch StopIteration exceptions when looking for non-existent plot lines
- issue with getting mock statuses while testing

## [0.5.4] - 2022-01-10

### Changed

- updated app metadata for releases on flathub

## [0.5.3] - 2022-01-10

### Added

- new service for nvidia gpus that also includes the fan duty for cards that support it
- flatpak as official installation method

### Changed

- improved system tray features

## [0.5.2] - 2022-01-08

### Changed

- moved all metadata info into a single directory

### Fixed

- AppImage updating now correctly verifies image GPG signature

## [0.5.1] - 2022-01-07

### Fixed

- Issue with AppImage running on Wayland. Now runs on every distro tested so far.

## [0.5.0] - 2022-01-06

### Added

- different graph line colors for every temp and duty source
- test mocks and toggle
- device id included in legend when multiple versions of the same device are detected
- support for multiple temp sensors per device
- max temp for a device is now reflected in the UI
- speed profile markers now reflect how many are allowed per a device
- support for Corsair Commander Pro
- shaded region in speed control graph for min and max allowed duties

### Changed

- refactorings for better readability
- improved line picking and movement in speed control graphs
- improved speed control UI & UX
- logfiles for debugging are now put in /tmp
- cleaned up debug log output
- extended TempSource class for better interoperability between devices
- improved Status extraction runtime
- readme improvements
- updated dependencies
- improved AppImage update process

### Fixed

- handle shutdown exceptions
- kraken2 extraction issue
- issue with no liquidctl initialization status
- multiple devices and their channel buttons are now correctly displayed
- handling of detected unsupported devices
- incorrect error when scheduling speed
- issue with Kraken M22 because it has no cooling support
- display only reporting channels
- each channel now has its own observers for applying settings
- handle known and expected warnings from dynamic canvas resizing

## [0.4.1] - 2021-12-31

### Added

- support for multiple temperature probes per device
- duty calculation based on profile when the device doesn't provide it
- AppImage is now self-updatable and GPG signed
- Check for Updates setting for AppImages

### Changed

- updated readme with new screenshots and download banner
- updated dependencies

### Fixed

- issue when trying to set fixed speeds when using cpu or gpu as temp source

## [0.4.0] - 2021-12-26

### Added

- show/hide option
- exit confirmation with setting toggle
- different colors per device
- manual UI Scaling setting

### Changed

- updated dependencies, mypy, numpy, etc
- improved animations
- appimage improvements
- several small UI improvements
- left menu now open with logo

### Fixed

- issue with window size and position saving
- issue with system overview label
- issue with channel button toggle on column animation

## [0.3.2] - 2021-12-14

### Added

- support for Kraken X2 devices

### Changed

- updated dependencies, most notably matplotlib and PySide.
- appimage improvements

## [0.3.1] - 2021-12-09

### Added

- support for Kraken Z3 devices

### Changed

- dependency updates
- readme update

## [0.3.0] - 2021-12-04

### Added

- cpu and gpu speed profile feature
- speed profile feature for devices that don't support it natively
- light theme setting

### Changed

- added FAQ to readme
- some package building improvements
- various small improvements

### Fixed

- UI performance issue by disabling custom title bar

## [0.2.2] - 2021-11-30

### Added

- working flatpak package with temporary submodule
- working nuitka compilation
- info about package files in readme

### Changed

- improved build scripts

### Fixed

- issue with apscheduler and compilation

## [0.2.1] - 2021-11-20

### Added

- version bump script & make target
- working snap package
- working pyinstaller packaging

### Changed

- MatPlotLib updated to 3.5.0 stable release
- improved debug log output
- various small code improvements

### Fixed

- handle permissions error when getting cpu info

## [0.2.0] - 2021-11-14

### Added

- Feature toggles to be able to develop multiple features more easily
- Feature to allow users to choose which lines are displayed on the system overview graph

### Fixed

- Now handling errors in main UI startup logic - log and quit
- Issue with release pipeline and release description
- Remaining MyPy issues

### Changed

- updated readme badges

## [0.1.0] - 2021-11-13

### Added

- Working application for some main features & components - much more to come
- System overview graph for detected cpu, gpu and device information
- Setting option for saving the window size
- Info page with basic system information
- Dynamic pages for different devices
- Dynamic device buttons fan and pump channel controls
- Speed control UI - easily controllable graph for fixed and custom speed profiles
- Splash screen for initialization progress
- Initialization dialog window for adding udev rules
- Ability to automatically add liquidctl udev rules for the user upon confirmation
- Unified UI color theme
- Custom widgets and canvases
- Support for liquidctl Kraken X3 driver
- Poetry scripts for main actions
- Editorconfig for styling
