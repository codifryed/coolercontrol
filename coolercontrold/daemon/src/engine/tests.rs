// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(test)]
mod engine_tests {
    use crate::api::CCError;
    use crate::cc_fs;
    use crate::config::Config;
    use crate::device::{
        ChannelAttribute, ChannelInfo, ChannelKind, ChannelName, Device, DeviceInfo, DeviceType,
        DeviceUID, Duty, SpeedOptions, Status, Temp, TempInfo, TempName, TempStatus, UID,
    };
    use crate::engine::main::Engine;
    use crate::repositories::repository::{
        DeviceList, DeviceLock, Repositories, RepositoriesBuilder, Repository, StubRepo,
    };
    use crate::setting::{
        Function, FunctionKind, FunctionUID, LcdModeKind, LcdSettings, LightingSettings, Profile,
        ProfileKind, ProfileMixFunctionType, ProfileUID, Setting, SettingKind, TempSource,
    };
    use anyhow::{anyhow, Result};
    use async_trait::async_trait;
    use serial_test::serial;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::future::Future;
    use std::ops::Not;
    use std::rc::Rc;
    use uuid::Uuid;

    struct MockRepository {
        device_type: DeviceType,
        set_speeds: Rc<RefCell<Vec<u8>>>,
        applied_profiles: Rc<RefCell<Vec<Vec<(Temp, Duty)>>>>,
        should_fail: Rc<Cell<bool>>,
        reset_should_fail: Rc<Cell<bool>>,
        /// Resets and takeovers for manual control.
        handover_count: Rc<Cell<usize>>,
        attributes: Vec<ChannelAttribute>,
    }

    #[async_trait(?Send)]
    impl Repository for MockRepository {
        async fn channel_attributes(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
        ) -> Result<Vec<ChannelAttribute>> {
            Ok(self.attributes.clone())
        }

        fn device_type(&self) -> DeviceType {
            self.device_type
        }

        async fn initialize_devices(&mut self) -> Result<()> {
            Ok(())
        }

        async fn devices(&self) -> DeviceList {
            Vec::new()
        }

        async fn preload_statuses(self: Rc<Self>) {}

        fn update_statuses(&self, _timestamp: chrono::DateTime<chrono::Local>) -> Result<()> {
            Ok(())
        }

        async fn shutdown(&self) -> Result<()> {
            Ok(())
        }

        async fn apply_setting_reset(&self, _device_uid: &UID, _channel_name: &str) -> Result<()> {
            self.handover_count.set(self.handover_count.get() + 1);
            if self.reset_should_fail.get() {
                return Err(anyhow!("Simulated failure to reset"));
            }
            Ok(())
        }

        async fn apply_setting_manual_control(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
        ) -> Result<()> {
            self.handover_count.set(self.handover_count.get() + 1);
            Ok(())
        }

        async fn apply_setting_speed_fixed(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
            speed_fixed: u8,
        ) -> Result<()> {
            if self.should_fail.get() {
                return Err(anyhow!("Simulated failure to apply speed"));
            }
            self.set_speeds.borrow_mut().push(speed_fixed);
            Ok(())
        }

        async fn apply_setting_speed_profile(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
            _temp_source: &TempSource,
            speed_profile: &[(f64, u8)],
        ) -> Result<()> {
            if self.should_fail.get() {
                return Err(anyhow!("Simulated failure to apply speed profile"));
            }
            self.applied_profiles
                .borrow_mut()
                .push(speed_profile.to_vec());
            Ok(())
        }

        async fn apply_setting_lighting(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
            _lighting: &LightingSettings,
        ) -> Result<()> {
            Err(anyhow!("Lighting is not applicable for these tests"))
        }

        async fn apply_setting_lcd(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
            _lcd: &LcdSettings,
        ) -> Result<()> {
            Err(anyhow!("LCD is not applicable for these tests"))
        }

        async fn apply_setting_pwm_mode(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
            _pwm_mode: u8,
        ) -> Result<()> {
            Ok(())
        }

        async fn reinitialize_devices(&self) {}
    }

    struct MockHarness {
        device: DeviceLock,
        engine: Engine,
        config: Rc<Config>,
        set_speeds: Rc<RefCell<Vec<u8>>>,
        applied_profiles: Rc<RefCell<Vec<Vec<(Temp, Duty)>>>>,
        should_fail: Rc<Cell<bool>>,
        reset_should_fail: Rc<Cell<bool>>,
        handover_count: Rc<Cell<usize>>,
        calibration_store: Rc<crate::calibration::CalibrationStore>,
        fan_state_map: Rc<crate::calibration::FanStateMap>,
    }

    fn setup_harness() -> MockHarness {
        let mut devices: HashMap<DeviceUID, DeviceLock> = HashMap::new();
        let mut repos = RepositoriesBuilder::default();
        let set_speeds = Rc::new(RefCell::new(Vec::new()));
        let applied_profiles = Rc::new(RefCell::new(Vec::new()));
        let should_fail = Rc::new(Cell::new(false));
        let reset_should_fail = Rc::new(Cell::new(false));
        let handover_count = Rc::new(Cell::new(0));

        let mock_repo = Rc::new(MockRepository {
            device_type: DeviceType::Hwmon,
            set_speeds: Rc::clone(&set_speeds),
            applied_profiles: Rc::clone(&applied_profiles),
            should_fail: Rc::clone(&should_fail),
            reset_should_fail: Rc::clone(&reset_should_fail),
            handover_count: Rc::clone(&handover_count),
            attributes: Vec::new(),
        });
        repos.hwmon = Some(mock_repo);

        let device = Rc::new(RefCell::new(Device::new(
            "Test Device".to_string(),
            DeviceType::Hwmon,
            0,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        )));

        let device_uid = device.borrow().uid.clone();
        devices.insert(device_uid.clone(), Rc::clone(&device));

        let all_devices = Rc::new(devices);
        let all_repos = Rc::new(repos.build());
        let config = Rc::new(Config::init_default_config().unwrap());
        config.create_device_list(&all_devices);
        // Empty store + empty state map means every channel is uncalibrated,
        // so calibration::dispatch passes the duty straight through to the
        // mock repository.
        let calibration_store = Rc::new(crate::calibration::CalibrationStore::empty());
        let fan_state_map = Rc::new(crate::calibration::FanStateMap::new());
        let engine = Engine::new(
            all_devices,
            &all_repos,
            Rc::clone(&config),
            Rc::clone(&calibration_store),
            Rc::clone(&fan_state_map),
            Rc::new(crate::overrides::OverridesController::empty()),
        );

        MockHarness {
            device,
            engine,
            config,
            set_speeds,
            applied_profiles,
            should_fail,
            reset_should_fail,
            handover_count,
            calibration_store,
            fan_state_map,
        }
    }

    fn setup_single_device() -> (
        DeviceLock,
        Engine,
        Rc<Config>,
        Rc<RefCell<Vec<u8>>>,
        Rc<Cell<bool>>,
    ) {
        let h = setup_harness();
        (h.device, h.engine, h.config, h.set_speeds, h.should_fail)
    }

    fn create_controllable_fan(device: &DeviceLock, fan_name: &str) -> ChannelName {
        let fan_channel_name = fan_name.to_string();
        device.borrow_mut().info.channels.insert(
            fan_channel_name.clone(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    fixed_enabled: true,
                    ..Default::default()
                }),
            },
        );
        fan_channel_name
    }

    fn create_temp(device: &DeviceLock, temp_name: &str) -> TempName {
        let temp_channel_name = temp_name.to_string();
        let mut status = Status::default();
        status.temps.push(TempStatus {
            name: temp_channel_name.clone(),
            temp: 20.0,
        });
        device
            .borrow_mut()
            .initialize_status_history_with(status, 1.0);
        temp_channel_name
    }

    fn create_two_temps(
        device: &DeviceLock,
        temp1_name: &str,
        temp2_name: &str,
    ) -> (TempName, TempName) {
        let temp1_channel_name = temp1_name.to_string();
        let temp2_channel_name = temp2_name.to_string();
        let mut status = Status::default();
        status.temps.push(TempStatus {
            name: temp1_channel_name.clone(),
            temp: 20.0,
        });
        status.temps.push(TempStatus {
            name: temp2_channel_name.clone(),
            temp: 20.0,
        });
        device
            .borrow_mut()
            .initialize_status_history_with(status, 1.0);
        (temp1_channel_name, temp2_channel_name)
    }

    fn create_graph_profile_with_temp_source(
        config: &Config,
        speed_profile: Vec<(Temp, Duty)>,
        temp_source: TempSource,
    ) -> ProfileUID {
        let profile_uid = Uuid::new_v4().to_string();
        let profile = Profile {
            uid: profile_uid.clone(),
            name: "Test Profile".to_string(),
            kind: ProfileKind::Graph {
                speed_profile: Some(speed_profile),
                temp_source: Some(temp_source),
                temp_min: None,
                temp_max: None,
            },
            ..Default::default()
        };
        config.set_profile(profile).unwrap();
        profile_uid
    }

    fn create_graph_profile_with_temp_source_and_function(
        config: &Config,
        speed_profile: Vec<(Temp, Duty)>,
        temp_source: TempSource,
        function_uid: &FunctionUID,
    ) -> ProfileUID {
        let profile_uid = Uuid::new_v4().to_string();
        let profile = Profile {
            uid: profile_uid.clone(),
            name: "Test Profile".to_string(),
            function_uid: function_uid.clone(),
            kind: ProfileKind::Graph {
                speed_profile: Some(speed_profile),
                temp_source: Some(temp_source),
                temp_min: None,
                temp_max: None,
            },
        };
        config.set_profile(profile).unwrap();
        profile_uid
    }

    fn create_identity_function(
        config: &Config,
        duty_minimum: u8,
        duty_maximum: u8,
    ) -> FunctionUID {
        let function_uid = Uuid::new_v4().to_string();
        let function = Function {
            uid: function_uid.clone(),
            name: "Function1".to_string(),
            step_size_min: duty_minimum,
            step_size_max: duty_maximum,
            ..Default::default()
        };
        config.set_function(function).unwrap();
        function_uid
    }

    fn create_standard_function(
        config: &Config,
        response_delay: u8,
        deviance: f64,
        only_downward: bool,
    ) -> FunctionUID {
        let function_uid = Uuid::new_v4().to_string();
        let function = Function {
            uid: function_uid.clone(),
            name: "StandardFunction".to_string(),
            step_size_min: 2,
            step_size_max: 100,
            kind: FunctionKind::Standard {
                deviance: Some(deviance),
                only_downward: Some(only_downward),
                response_delay: Some(response_delay),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        config.set_function(function).unwrap();
        function_uid
    }

    fn update_standard_function_response_delay(
        config: &Config,
        function_uid: &FunctionUID,
        response_delay: u8,
    ) {
        config
            .update_function(Function {
                uid: function_uid.clone(),
                name: "StandardFunction".to_string(),
                step_size_min: 2,
                step_size_max: 100,
                kind: FunctionKind::Standard {
                    deviance: Some(2.0),
                    only_downward: Some(false),
                    response_delay: Some(response_delay),
                    stabilization_window_up: 0,
                    stabilization_window_down: 0,
                },
                ..Default::default()
            })
            .unwrap();
    }

    fn create_standard_function_with_steps(
        config: &Config,
        response_delay: u8,
        deviance: f64,
        only_downward: bool,
        step_size_min: Duty,
        step_size_max: Duty,
    ) -> FunctionUID {
        let function_uid = Uuid::new_v4().to_string();
        let function = Function {
            uid: function_uid.clone(),
            name: "StandardFunction".to_string(),
            step_size_min,
            step_size_max,
            kind: FunctionKind::Standard {
                deviance: Some(deviance),
                only_downward: Some(only_downward),
                response_delay: Some(response_delay),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        config.set_function(function).unwrap();
        function_uid
    }

    fn create_standard_function_with_asymmetric_steps(
        config: &Config,
        response_delay: u8,
        deviance: f64,
        only_downward: bool,
        step_size_min: Duty,
        step_size_max: Duty,
        step_size_min_decreasing: Duty,
        step_size_max_decreasing: Duty,
    ) -> FunctionUID {
        let function_uid = Uuid::new_v4().to_string();
        let function = Function {
            uid: function_uid.clone(),
            name: "StandardFunction".to_string(),
            step_size_min,
            step_size_max,
            step_size_min_decreasing,
            step_size_max_decreasing,
            kind: FunctionKind::Standard {
                deviance: Some(deviance),
                only_downward: Some(only_downward),
                response_delay: Some(response_delay),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        config.set_function(function).unwrap();
        function_uid
    }

    fn create_identity_function_with_bypass(
        config: &Config,
        step_size_min: Duty,
        step_size_max: Duty,
        bypass_min_at_extremes: bool,
    ) -> FunctionUID {
        let function_uid = Uuid::new_v4().to_string();
        let function = Function {
            uid: function_uid.clone(),
            name: "BypassFunction".to_string(),
            step_size_min,
            step_size_max,
            bypass_min_at_extremes,
            ..Default::default()
        };
        config.set_function(function).unwrap();
        function_uid
    }

    fn set_temp_status(device: &DeviceLock, temp_name: &TempName, temp: Temp) {
        let mut status = Status::default();
        status.temps.push(TempStatus {
            name: temp_name.clone(),
            temp,
        });
        device.borrow_mut().set_status(status);
    }

    fn set_two_temp_status(
        device: &DeviceLock,
        temp1_name: &TempName,
        temp1: Temp,
        temp2_name: &TempName,
        temp2: Temp,
    ) {
        let mut status = Status::default();
        status.temps.push(TempStatus {
            name: temp1_name.clone(),
            temp: temp1,
        });
        status.temps.push(TempStatus {
            name: temp2_name.clone(),
            temp: temp2,
        });
        device.borrow_mut().set_status(status);
    }

    fn is_not_found(result: &Result<Vec<crate::device::ChannelAttribute>>) -> bool {
        matches!(
            result.as_ref().map_err(|err| err.downcast_ref::<CCError>()),
            Err(Some(CCError::NotFound { .. }))
        )
    }

    /// A hwmon mock reporting the limits of a fan input that reads microbar.
    fn pressure_limit_repos() -> Repositories {
        use crate::device::ChannelAttributeKind;

        let attribute = |name: &str, kind, value| ChannelAttribute {
            name: name.to_string(),
            kind,
            value,
        };
        RepositoriesBuilder {
            hwmon: Some(Rc::new(MockRepository {
                device_type: DeviceType::Hwmon,
                set_speeds: Rc::new(RefCell::new(Vec::new())),
                applied_profiles: Rc::new(RefCell::new(Vec::new())),
                should_fail: Rc::new(Cell::new(false)),
                reset_should_fail: Rc::new(Cell::new(false)),
                handover_count: Rc::new(Cell::new(0)),
                attributes: vec![
                    attribute("fan1_min", ChannelAttributeKind::FanMin, 382_800.),
                    attribute("fan1_max", ChannelAttributeKind::FanMax, 472_800.),
                    attribute("fan1_pulses", ChannelAttributeKind::FanPulses, 2.),
                ],
            })),
            ..Default::default()
        }
        .build()
    }

    fn pressure_sensor_config(hwmon_uid: &DeviceUID) -> Rc<Config> {
        use crate::setting::{
            CustomSensor, CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType, Scale,
            SensorSource,
        };

        let config = Rc::new(Config::init_default_config().unwrap());
        let fan = || SensorSource {
            device_uid: hwmon_uid.clone(),
            name: "fan1".to_string(),
            weight: 1,
        };
        let sensor = |id: &str, kind| CustomSensor {
            id: id.to_string(),
            metric: CustomSensorMetric::RPM,
            kind,
            children: Vec::new(),
            parents: Vec::new(),
        };
        let pressure = CustomSensorKind::Offset {
            scale: Scale::try_from(0.001).unwrap(),
            offset: 0.,
            sources: vec![fan()],
        };
        let mix = CustomSensorKind::Mix {
            mix_function: CustomSensorMixFunctionType::Max,
            sources: vec![fan()],
        };
        config
            .set_custom_sensor(sensor("pressure", pressure))
            .unwrap();
        config.set_custom_sensor(sensor("mix", mix)).unwrap();
        config
    }

    fn pressure_sensor_engine() -> (Engine, DeviceUID, DeviceUID) {
        let info_with = |channels: &[&str]| DeviceInfo {
            channels: channels
                .iter()
                .map(|name| ((*name).to_string(), ChannelInfo::default()))
                .collect(),
            ..Default::default()
        };
        let device = |name: &str, d_type, info| {
            Device::new(name.to_string(), d_type, 0, None, info, None, 1.0)
        };
        let leakshield = device("Leakshield", DeviceType::Hwmon, info_with(&["fan1"]));
        let custom_sensors = device(
            "Custom Sensors",
            DeviceType::CustomSensors,
            info_with(&["pressure", "mix"]),
        );
        let hwmon_uid = leakshield.uid.clone();
        let cs_uid = custom_sensors.uid.clone();
        let all_devices = Rc::new(HashMap::from([
            (hwmon_uid.clone(), Rc::new(RefCell::new(leakshield))),
            (cs_uid.clone(), Rc::new(RefCell::new(custom_sensors))),
        ]));
        let engine = Engine::new(
            all_devices,
            &Rc::new(pressure_limit_repos()),
            pressure_sensor_config(&hwmon_uid),
            Rc::new(crate::calibration::CalibrationStore::empty()),
            Rc::new(crate::calibration::FanStateMap::new()),
            Rc::new(crate::overrides::OverridesController::empty()),
        );
        (engine, cs_uid, hwmon_uid)
    }

    #[test]
    #[serial]
    fn status_history_zeroing_goes_through_each_repository() {
        // Zeroing goes through each repository's override so that a repository deriving
        // state from history age (Custom Sensors windows) resets it too.
        cc_fs::test_runtime(async {
            let hwmon = Rc::new(StubRepo::new(DeviceType::Hwmon));
            let custom_sensors = Rc::new(StubRepo::new(DeviceType::CustomSensors));
            let hwmon_zeroed = Rc::clone(&hwmon.zeroed);
            let custom_sensors_zeroed = Rc::clone(&custom_sensors.zeroed);
            let repos = RepositoriesBuilder {
                hwmon: Some(hwmon),
                custom_sensors: Some(custom_sensors),
                ..Default::default()
            }
            .build();
            let engine = Engine::new(
                Rc::new(HashMap::new()),
                &Rc::new(repos),
                Rc::new(Config::init_default_config().unwrap()),
                Rc::new(crate::calibration::CalibrationStore::empty()),
                Rc::new(crate::calibration::FanStateMap::new()),
                Rc::new(crate::overrides::OverridesController::empty()),
            );
            assert_eq!(hwmon_zeroed.get(), 0);
            assert_eq!(custom_sensors_zeroed.get(), 0);

            engine.reinitialize_all_status_histories().await.unwrap();

            assert_eq!(hwmon_zeroed.get(), 1);
            assert_eq!(custom_sensors_zeroed.get(), 1);
        });
    }

    #[test]
    #[serial]
    fn restoring_after_sleep_reaches_each_repository() {
        // The per-repository restore is what switches a DDR5 temperature sensor back on
        // after a wake.
        cc_fs::test_runtime(async {
            let hwmon = Rc::new(StubRepo::new(DeviceType::Hwmon));
            let custom_sensors = Rc::new(StubRepo::new(DeviceType::CustomSensors));
            let hwmon_restored = Rc::clone(&hwmon.restored);
            let custom_sensors_restored = Rc::clone(&custom_sensors.restored);
            let repos = RepositoriesBuilder {
                hwmon: Some(hwmon),
                custom_sensors: Some(custom_sensors),
                ..Default::default()
            }
            .build();
            let engine = Engine::new(
                Rc::new(HashMap::new()),
                &Rc::new(repos),
                Rc::new(Config::init_default_config().unwrap()),
                Rc::new(crate::calibration::CalibrationStore::empty()),
                Rc::new(crate::calibration::FanStateMap::new()),
                Rc::new(crate::overrides::OverridesController::empty()),
            );
            assert_eq!(hwmon_restored.get(), 0);
            assert_eq!(custom_sensors_restored.get(), 0);

            engine.restore_devices_after_sleep().await;

            assert_eq!(hwmon_restored.get(), 1);
            assert_eq!(custom_sensors_restored.get(), 1);
        });
    }

    #[test]
    #[serial]
    fn custom_sensor_attributes_forward_the_source_limits() {
        cc_fs::test_runtime(async {
            let (engine, cs_uid, hwmon_uid) = pressure_sensor_engine();

            let limits = engine
                .channel_attributes(&cs_uid, "pressure")
                .await
                .unwrap();
            let of_mix = engine.channel_attributes(&cs_uid, "mix").await.unwrap();
            let of_source = engine.channel_attributes(&hwmon_uid, "fan1").await.unwrap();

            assert_eq!(limits.len(), 2);
            assert_eq!(limits[0].name, "fan1_min");
            assert!((limits[0].value - 382.8).abs() < 1e-9);
            assert_eq!(limits[1].name, "fan1_max");
            assert!((limits[1].value - 472.8).abs() < 1e-9);
            assert!(of_mix.is_empty());
            assert_eq!(of_source.len(), 3);
        });
    }

    #[test]
    #[serial]
    fn channel_attributes_not_found_for_unknown_device_or_channel() {
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            h.device.borrow_mut().info.temps.insert(
                "temp1".to_string(),
                TempInfo {
                    label: "Temp 1".to_string(),
                    number: 1,
                },
            );

            let known = h.engine.channel_attributes(&device_uid, "temp1").await;
            let unknown_channel = h.engine.channel_attributes(&device_uid, "temp9").await;
            let unknown_device = h
                .engine
                .channel_attributes(&"missing".to_string(), "temp1")
                .await;

            assert!(known.unwrap().is_empty());
            assert!(is_not_found(&unknown_channel), "{unknown_channel:?}");
            assert!(is_not_found(&unknown_device), "{unknown_device:?}");
        });
    }

    const CUSTOM_SENSORS_UID: &str = "custom-sensors-uid";

    fn custom_sensor_temp(device_uid: &str, temp_name: &str) -> TempSource {
        TempSource {
            device_uid: device_uid.to_string(),
            temp_name: temp_name.to_string(),
        }
    }

    #[test]
    #[serial]
    fn custom_sensor_users_names_the_profile_reading_it() {
        // The delete guard names the Profile in its refusal.
        cc_fs::test_runtime(async {
            let h = setup_harness();

            let unused = h
                .engine
                .custom_sensor_users(CUSTOM_SENSORS_UID, "sensor1")
                .await
                .unwrap();
            create_graph_profile_with_temp_source(
                &h.config,
                vec![(30.0, 50), (70.0, 100)],
                custom_sensor_temp(CUSTOM_SENSORS_UID, "sensor1"),
            );
            let used = h
                .engine
                .custom_sensor_users(CUSTOM_SENSORS_UID, "sensor1")
                .await
                .unwrap();

            assert!(unused.is_empty());
            assert_eq!(used, vec!["Profile \"Test Profile\"".to_string()]);
        });
    }

    #[test]
    #[serial]
    fn custom_sensor_users_skips_a_same_named_temp_of_another_device() {
        // A Profile on another device's temp must not block deleting a Custom Sensor of the
        // same name. Liquidctl temps are named `sensor1` like older sensor ids.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let liquidctl_uid = h.device.borrow().uid.clone();
            create_graph_profile_with_temp_source(
                &h.config,
                vec![(30.0, 50), (70.0, 100)],
                custom_sensor_temp(&liquidctl_uid, "sensor1"),
            );

            let users = h
                .engine
                .custom_sensor_users(CUSTOM_SENSORS_UID, "sensor1")
                .await
                .unwrap();

            assert!(users.is_empty(), "{users:?}");
        });
    }

    fn lcd_showing(temp_source: TempSource) -> Setting {
        Setting {
            channel_name: "lcd".to_string(),
            kind: SettingKind::Lcd {
                lcd: LcdSettings {
                    brightness: None,
                    orientation: None,
                    mode: LcdModeKind::Temp {
                        temp_source: Some(temp_source),
                    },
                },
            },
        }
    }

    #[test]
    #[serial]
    fn custom_sensor_users_names_the_lcd_of_another_device() {
        // An LCD setting lives under the device that has the screen, never under the Custom
        // Sensors device, and must still block the delete.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let lcd_device_uid = h.device.borrow().uid.clone();

            h.config.set_device_setting(
                &lcd_device_uid,
                &lcd_showing(custom_sensor_temp(&lcd_device_uid, "sensor1")),
            );
            let own_temp = h
                .engine
                .custom_sensor_users(CUSTOM_SENSORS_UID, "sensor1")
                .await
                .unwrap();
            h.config.set_device_setting(
                &lcd_device_uid,
                &lcd_showing(custom_sensor_temp(CUSTOM_SENSORS_UID, "sensor1")),
            );
            let the_sensor = h
                .engine
                .custom_sensor_users(CUSTOM_SENSORS_UID, "sensor1")
                .await
                .unwrap();

            assert!(own_temp.is_empty(), "{own_temp:?}");
            assert_eq!(the_sensor, vec!["LCD of Test Device".to_string()]);
        });
    }

    #[test]
    #[serial]
    fn test_no_application_without_settings() {
        cc_fs::test_runtime(async {
            let (_device, engine, _config, set_speeds, _should_fail) = setup_single_device();

            let scope_result = moro_local::async_scope!(|scope| {
                for _ in 0..3 {
                    engine.process_scheduled_speeds(scope);
                }
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            assert_eq!(set_speeds.borrow().len(), 0);
        });
    }

    #[test]
    #[serial]
    fn test_simple_profile_speeds() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let profile_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 50), (50.0, 75), (70.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                let mut temp = 30.;
                for _ in 0..3 {
                    set_temp_status(&device, &temp_channel_name, temp);
                    engine.process_scheduled_speeds(scope);
                    temp += 20.;
                }
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            assert_eq!(set_speeds.borrow().clone(), vec![50, 75, 100]);
        });
    }

    #[test]
    #[serial]
    fn test_initial_application() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let profile_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 50), (50.0, 75), (70.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                set_temp_status(&device, &temp_channel_name, 50.);
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            assert_eq!(set_speeds.borrow().clone(), vec![75]);
        });
    }

    #[test]
    #[serial]
    fn test_safety_latch_fires() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let profile_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 50), (50.0, 75), (70.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                for _ in 0..32 {
                    // Safety Latch fires after 30 secs (incl. poll-rate) have passed with no duty
                    set_temp_status(&device, &temp_channel_name, 50.);
                    engine.process_scheduled_speeds(scope);
                }
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            // Only fires twice, once at start and once from safety latch
            assert_eq!(set_speeds.borrow().clone(), vec![75, 75]);
        });
    }

    #[test]
    #[serial]
    fn test_duty_thresholds() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let function_uid = create_identity_function(&config, 5, 10);

            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(30.0, 50), (50.0, 75), (100.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                let mut temp = 30.;
                // takes 5 iterations to hit 35 degrees,
                // which then breaks the minimum duty threshold of 5%.
                for _ in 0..5 {
                    set_temp_status(&device, &temp_channel_name, temp);
                    engine.process_scheduled_speeds(scope);
                    temp += 1.;
                }
                temp = 50.;
                // it takes 4 iterations using the maximum duty threshold of 10%,
                // to hit the target duty of 95%. The rest of the iterations are just to confirm
                // that the duty stays there.
                for i in 0..20 {
                    set_temp_status(&device, &temp_channel_name, temp);
                    engine.process_scheduled_speeds(scope);
                    if i < 3 {
                        temp += 15.;
                    }
                }
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            assert_eq!(set_speeds.borrow().clone(), vec![50, 55, 65, 75, 85, 95]);
        });
    }

    #[test]
    #[serial]
    fn test_safety_latch_fires_despite_duty_thresholds() {
        // The safety latch applies whatever duty is due, so the target duty is hit even if
        // it's 1% away from the currently applied duty.
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let function_uid = create_identity_function(&config, 5, 10);

            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(30.0, 50), (50.0, 75), (100.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                let mut temp = 30.;
                // A small temp change brings the duty to just under the 5% min threshold.
                // When the safety latch fires, it should be for a <5% duty change.
                for i in 0..32 {
                    set_temp_status(&device, &temp_channel_name, temp);
                    engine.process_scheduled_speeds(scope);
                    if i == 0 {
                        temp += 2.;
                    }
                }
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            // Only fires twice, once at start and once from safety latch
            assert_eq!(set_speeds.borrow().clone(), vec![50, 53]);
        });
    }

    #[test]
    #[serial]
    fn test_multiple_channel_profiles() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _) = setup_single_device();

            let fan1_channel = create_controllable_fan(&device, "fan1");
            let fan2_channel = create_controllable_fan(&device, "fan2");

            let (temp1_channel, temp2_channel) = create_two_temps(&device, "temp1", "temp2");
            let device_uid = device.borrow().uid.clone();

            let profile1_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 50), (50.0, 75), (70.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp1_channel.clone(),
                },
            );

            let profile2_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(40.0, 60), (60.0, 80), (80.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp2_channel.clone(),
                },
            );

            engine
                .set_profile(&device_uid, &fan1_channel, &profile1_uid)
                .await
                .unwrap();
            engine
                .set_profile(&device_uid, &fan2_channel, &profile2_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                set_two_temp_status(&device, &temp1_channel, 50., &temp2_channel, 60.);
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            // Due to hashmap usage, fan order is non-deterministic.
            assert!(
                set_speeds.borrow().clone() == vec![80, 75]
                    || set_speeds.borrow().clone() == vec![75, 80]
            );
        });
    }

    /// Flat curve, so the written duty does not depend on the temp.
    fn flat_graph_profile(
        config: &Config,
        device_uid: &DeviceUID,
        temp: &str,
        duty: Duty,
    ) -> ProfileUID {
        create_graph_profile_with_temp_source(
            config,
            vec![(0.0, duty), (100.0, duty)],
            TempSource {
                device_uid: device_uid.clone(),
                temp_name: temp.to_string(),
            },
        )
    }

    async fn set_flat_curve(config: &Config, profile_uid: &ProfileUID, duty: Duty) {
        let mut profile = config
            .get_profiles()
            .await
            .unwrap()
            .into_iter()
            .find(|p| &p.uid == profile_uid)
            .unwrap();
        let ProfileKind::Graph { speed_profile, .. } = &mut profile.kind else {
            panic!("expected a Graph profile");
        };
        *speed_profile = Some(vec![(0.0, duty), (100.0, duty)]);
        config.update_profile(profile).unwrap();
    }

    /// Runs one engine tick and returns the duties written in it.
    async fn tick(engine: &Engine, set_speeds: &RefCell<Vec<u8>>) -> Vec<u8> {
        set_speeds.borrow_mut().clear();
        let scope_result: Result<()> = moro_local::async_scope!(|scope| {
            engine.process_scheduled_speeds(scope);
            Ok(())
        })
        .await;
        assert!(scope_result.is_ok());
        set_speeds.borrow().clone()
    }

    fn mix_of(member_profile_uids: Vec<ProfileUID>) -> ProfileKind {
        ProfileKind::Mix {
            member_profile_uids,
            mix_function_type: Some(ProfileMixFunctionType::Max),
        }
    }

    /// An Overlay that offsets by nothing.
    fn overlay_on(member_profile_uids: Vec<ProfileUID>) -> ProfileKind {
        ProfileKind::Overlay {
            member_profile_uids,
            offset_profile: Some(vec![(0, 0), (100, 0)]),
        }
    }

    type Layer = fn(Vec<ProfileUID>) -> ProfileKind;

    /// Every way to build on a Profile, lowest layer first.
    const LAYERINGS: [&[Layer]; 5] = [
        &[mix_of],
        &[overlay_on],
        &[mix_of, mix_of],
        &[mix_of, overlay_on],
        &[mix_of, mix_of, overlay_on],
    ];

    /// Sets `channel_name` to the top Profile of `layers`, built on `members`.
    async fn set_layered_profile(
        engine: &Engine,
        config: &Config,
        device_uid: &DeviceUID,
        channel_name: &str,
        layers: &[Layer],
        members: Vec<ProfileUID>,
    ) {
        let top = layers.iter().fold(members, |members, layer| {
            vec![create_profile_of_kind(config, layer(members))]
        });
        let setting = Setting {
            channel_name: channel_name.to_string(),
            kind: SettingKind::Profile {
                profile_uid: top[0].clone(),
            },
        };
        config.set_device_setting(device_uid, &setting);
        engine
            .set_config_setting(device_uid, &setting)
            .await
            .unwrap();
    }

    #[test]
    #[serial]
    fn a_profile_edit_reaches_every_channel_built_on_it() {
        cc_fs::test_runtime(async {
            for (case, layers) in LAYERINGS.into_iter().enumerate() {
                let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
                let fan = create_controllable_fan(&device, "fan1");
                let temp = create_temp(&device, "temp1");
                let device_uid = device.borrow().uid.clone();
                let graph = flat_graph_profile(&config, &device_uid, &temp, 50);
                let members = vec![graph.clone()];
                set_layered_profile(&engine, &config, &device_uid, &fan, layers, members).await;
                set_temp_status(&device, &temp, 40.0);
                assert_eq!(tick(&engine, &set_speeds).await, vec![50], "{case}");

                set_flat_curve(&config, &graph, 80).await;
                engine.profile_updated(&graph).await;
                set_temp_status(&device, &temp, 40.0);

                assert_eq!(tick(&engine, &set_speeds).await, vec![80], "{case}");
            }
        });
    }

    #[test]
    #[serial]
    fn a_function_edit_reaches_every_channel_built_on_it() {
        cc_fs::test_runtime(async {
            for (case, layers) in LAYERINGS.into_iter().enumerate() {
                let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
                let fan = create_controllable_fan(&device, "fan1");
                let temp = create_temp(&device, "temp1");
                let device_uid = device.borrow().uid.clone();
                let function_uid = create_identity_function(&config, 2, 100);
                let graph = create_graph_profile_with_temp_source_and_function(
                    &config,
                    vec![(0.0, 0), (100.0, 100)],
                    TempSource {
                        device_uid: device_uid.clone(),
                        temp_name: temp.clone(),
                    },
                    &function_uid,
                );
                set_layered_profile(&engine, &config, &device_uid, &fan, layers, vec![graph]).await;
                set_temp_status(&device, &temp, 40.0);
                assert_eq!(tick(&engine, &set_speeds).await, vec![40], "{case}");

                let mut function = config.get_function(&function_uid).unwrap();
                function.step_size_max = 10;
                config.update_function(function).unwrap();
                engine.function_updated(&function_uid).await;
                set_temp_status(&device, &temp, 40.0);
                // The first duty after a change has no step limit.
                tick(&engine, &set_speeds).await;
                set_temp_status(&device, &temp, 80.0);

                assert_eq!(tick(&engine, &set_speeds).await, vec![50], "{case}");
            }
        });
    }

    #[test]
    #[serial]
    fn a_deleted_function_applies_each_fan_once() {
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let fan = create_controllable_fan(&h.device, "fan1");
            let temp = create_temp(&h.device, "temp1");
            let device_uid = h.device.borrow().uid.clone();
            let function_uid = create_identity_function(&h.config, 2, 10);
            let members: Vec<ProfileUID> = (0..5)
                .map(|_| {
                    let temp_source = TempSource {
                        device_uid: device_uid.clone(),
                        temp_name: temp.clone(),
                    };
                    let points = vec![(0.0, 0), (100.0, 100)];
                    create_graph_profile_with_temp_source_and_function(
                        &h.config,
                        points,
                        temp_source,
                        &function_uid,
                    )
                })
                .collect();
            let layers: &[Layer] = &[mix_of, overlay_on];
            set_layered_profile(&h.engine, &h.config, &device_uid, &fan, layers, members).await;
            let handovers_before = h.handover_count.get();

            h.engine.function_deleted(&function_uid).await;

            assert_eq!(h.handover_count.get(), handovers_before + 1);
            let profiles = h.config.get_profiles().await.unwrap();
            assert!(profiles
                .iter()
                .all(|profile| profile.function_uid != function_uid));
        });
    }

    #[test]
    #[serial]
    fn a_deleted_mix_member_leaves_every_channel_built_on_the_mix() {
        cc_fs::test_runtime(async {
            let on_a_mix = LAYERINGS.into_iter().filter(|layers| layers.len() > 1);
            for (case, layers) in std::iter::once(LAYERINGS[0]).chain(on_a_mix).enumerate() {
                let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
                let fan = create_controllable_fan(&device, "fan1");
                let temp = create_temp(&device, "temp1");
                let device_uid = device.borrow().uid.clone();
                let kept = flat_graph_profile(&config, &device_uid, &temp, 50);
                let deleted = flat_graph_profile(&config, &device_uid, &temp, 80);
                let members = vec![kept, deleted.clone()];
                set_layered_profile(&engine, &config, &device_uid, &fan, layers, members).await;
                set_temp_status(&device, &temp, 40.0);
                assert_eq!(tick(&engine, &set_speeds).await, vec![80], "{case}");

                engine.profile_deleted(&deleted).await.unwrap();
                config.delete_profile(&deleted).unwrap();
                set_temp_status(&device, &temp, 40.0);

                assert_eq!(tick(&engine, &set_speeds).await, vec![50], "{case}");
            }
        });
    }

    #[test]
    #[serial]
    fn test_profile_switching() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let profile1_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 50), (50.0, 75), (70.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
            );
            let profile2_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 30), (50.0, 50), (70.0, 70)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
            );

            set_temp_status(&device, &temp_channel_name, 50.);
            engine
                .set_profile(&device_uid, &fan_channel_name, &profile1_uid)
                .await
                .unwrap();
            assert_eq!(tick(&engine, &set_speeds).await, vec![75]);

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile2_uid)
                .await
                .unwrap();
            assert_eq!(tick(&engine, &set_speeds).await, vec![50]);
        });
    }

    #[test]
    #[serial]
    fn test_invalid_profile_handling() {
        cc_fs::test_runtime(async {
            let (device, engine, _config, set_speeds, _) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let device_uid = device.borrow().uid.clone();

            let scope_result = moro_local::async_scope!(|scope| {
                let result = engine
                    .set_profile(&device_uid, &fan_channel_name, &"nonexistent".to_string())
                    .await;
                engine.process_scheduled_speeds(scope);
                result
            })
            .await;

            assert!(scope_result.is_err());
            assert_eq!(set_speeds.borrow().len(), 0);
        });
    }

    #[test]
    #[serial]
    fn test_device_failure_handling() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, should_fail) = setup_single_device();

            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let profile_uid = create_graph_profile_with_temp_source(
                &config,
                vec![(30.0, 50), (50.0, 75), (70.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                set_temp_status(&device, &temp_channel_name, 50.);
                engine.process_scheduled_speeds(scope);

                set_temp_status(&device, &temp_channel_name, 30.);
                should_fail.set(true);
                engine.process_scheduled_speeds(scope);

                // The engine retries the failed apply.
                should_fail.set(false);
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            assert_eq!(set_speeds.borrow().clone(), vec![75, 50]);
        });
    }

    #[test]
    #[serial]
    fn test_standard_function_zero_delay_response() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let function_uid = create_standard_function(&config, 0, 2.0, false);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 25), (40.0, 50), (60.0, 75), (80.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                set_temp_status(&device, &temp_channel_name, 40.);
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            assert_eq!(
                set_speeds.borrow().clone(),
                vec![50],
                "with response_delay=0, speed should apply on first cycle"
            );
        });
    }

    #[test]
    #[serial]
    fn test_standard_function_delay_respected() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let function_uid = create_standard_function(&config, 3, 2.0, false);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 25), (40.0, 50), (60.0, 75), (80.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                // The first cycle applies right away (first-run path).
                set_temp_status(&device, &temp_channel_name, 20.);
                engine.process_scheduled_speeds(scope);

                set_temp_status(&device, &temp_channel_name, 60.);
                engine.process_scheduled_speeds(scope);
                engine.process_scheduled_speeds(scope);

                // Third cycle after change - delay of 3 met
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
            let speeds = set_speeds.borrow().clone();
            assert_eq!(
                speeds.first(),
                Some(&25),
                "first cycle should apply initial temp speed"
            );
            assert_eq!(
                speeds.last(),
                Some(&75),
                "speed should change after response delay"
            );
        });
    }

    /// Two channels is the case that keeps the Profile scheduled while a single channel is
    /// being re-applied, so the processor metadata survives the edit.
    async fn setup_two_channel_delay_test(
        response_delay: u8,
    ) -> (
        DeviceLock,
        Engine,
        Rc<Config>,
        Rc<RefCell<Vec<Duty>>>,
        TempName,
        FunctionUID,
    ) {
        let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
        let fan1_name = create_controllable_fan(&device, "fan1");
        let fan2_name = create_controllable_fan(&device, "fan2");
        let temp_channel_name = create_temp(&device, "temp1");
        let device_uid = device.borrow().uid.clone();

        let function_uid = create_standard_function(&config, response_delay, 2.0, false);
        let profile_uid = create_graph_profile_with_temp_source_and_function(
            &config,
            vec![(20.0, 25), (40.0, 50), (60.0, 75), (80.0, 100)],
            TempSource {
                device_uid: device_uid.clone(),
                temp_name: temp_channel_name.clone(),
            },
            &function_uid,
        );
        for channel_name in [&fan1_name, &fan2_name] {
            let setting = Setting {
                channel_name: channel_name.clone(),
                kind: SettingKind::Profile {
                    profile_uid: profile_uid.clone(),
                },
            };
            // The engine re-applies Profiles from the device settings on a Function
            // edit, so the setting has to be in the config as well.
            config.set_device_setting(&device_uid, &setting);
            engine
                .set_config_setting(&device_uid, &setting)
                .await
                .unwrap();
        }
        (
            device,
            engine,
            config,
            set_speeds,
            temp_channel_name,
            function_uid,
        )
    }

    #[test]
    #[serial]
    fn test_raised_response_delay_applies_to_multi_channel_profile() {
        cc_fs::test_runtime(async {
            // The hysteresis stack is keyed by Profile and outlives the edit here, so a
            // stale stack size would keep the old, shorter delay in force.
            let (device, engine, config, set_speeds, temp_name, function_uid) =
                setup_two_channel_delay_test(2).await;
            process_cycles(&engine, &device, &temp_name, 20., 4).await;

            update_standard_function_response_delay(&config, &function_uid, 10);
            engine.function_updated(&function_uid).await;

            process_cycles(&engine, &device, &temp_name, 60., 5).await;
            let speeds_within_old_delay = set_speeds.borrow().clone();
            assert!(
                speeds_within_old_delay.contains(&75).not(),
                "the raised response delay should still be holding the duty back: \
                 {speeds_within_old_delay:?}"
            );

            process_cycles(&engine, &device, &temp_name, 60., 8).await;
            let speeds_after_new_delay = set_speeds.borrow().clone();
            assert_eq!(
                speeds_after_new_delay.last(),
                Some(&75),
                "duty should change after the raised response delay: {speeds_after_new_delay:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_lowered_response_delay_applies_to_multi_channel_profile() {
        cc_fs::test_runtime(async {
            // Lowering the delay has to shorten an already filled stack, otherwise the
            // old, longer delay keeps holding the duty back.
            let (device, engine, config, set_speeds, temp_name, function_uid) =
                setup_two_channel_delay_test(10).await;
            process_cycles(&engine, &device, &temp_name, 20., 12).await;

            update_standard_function_response_delay(&config, &function_uid, 2);
            engine.function_updated(&function_uid).await;

            process_cycles(&engine, &device, &temp_name, 60., 4).await;
            let speeds_within_old_delay = set_speeds.borrow().clone();
            assert_eq!(
                speeds_within_old_delay.last(),
                Some(&75),
                "duty should change after the lowered response delay: \
                 {speeds_within_old_delay:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_standard_function_spike_normalization() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let function_uid = create_standard_function(&config, 3, 2.0, false);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 25), (40.0, 50), (60.0, 75), (80.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            let scope_result = moro_local::async_scope!(|scope| {
                set_temp_status(&device, &temp_channel_name, 40.);
                engine.process_scheduled_speeds(scope);

                // Fill stack to establish 40C as baseline
                for _ in 0..3 {
                    set_temp_status(&device, &temp_channel_name, 40.);
                    engine.process_scheduled_speeds(scope);
                }
                let speeds_before_spike = set_speeds.borrow().len();

                // Spike to 44C (outside 2.0 deviance of 40C) then return to 41C (within tolerance)
                set_temp_status(&device, &temp_channel_name, 44.);
                engine.process_scheduled_speeds(scope);
                set_temp_status(&device, &temp_channel_name, 41.);
                engine.process_scheduled_speeds(scope);
                set_temp_status(&device, &temp_channel_name, 41.);
                engine.process_scheduled_speeds(scope);

                let speeds_after_spike = set_speeds.borrow().len();
                assert_eq!(
                    speeds_before_spike, speeds_after_spike,
                    "spike normalization should prevent speed change"
                );
                Ok(())
            })
            .await;

            assert!(scope_result.is_ok());
        });
    }

    #[test]
    #[serial]
    fn test_only_downward_continues_climbing_with_small_steps() {
        cc_fs::test_runtime(async {
            // With only_downward the duty-based comparison keeps bypassing hysteresis as
            // long as the curve demands a higher duty, even when the temp dips slightly
            // below its peak.
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            // step_size_max=5 so the fan can only climb 5% per cycle.
            // step_size_min=2 so small changes are still applied.
            let function_uid = create_standard_function_with_steps(&config, 0, 2.0, true, 2, 5);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 25), (40.0, 50), (60.0, 75), (80.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            // Separate scopes per cycle so spawned speed tasks complete.
            set_temp_status(&device, &temp_channel_name, 60.);
            moro_local::async_scope!(|scope| {
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await
            .unwrap();

            for _ in 0..15 {
                set_temp_status(&device, &temp_channel_name, 58.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let speeds = set_speeds.borrow().clone();
            assert!(!speeds.is_empty(), "at least one speed should be applied");
            let final_duty = *speeds.last().unwrap();
            // At 58C, curve interpolates to ~73%. With the first cycle applying
            // 75% (at 60C), duty stays at 75% since target (73) < current (75).
            assert!(
                final_duty >= 70,
                "fan should reach near target duty (~73%), got {final_duty}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_only_downward_delays_decrease() {
        cc_fs::test_runtime(async {
            // The duty-based bypass must not fire on a drop: the target duty is lower
            // than the current duty, so the hysteresis delay is respected.
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            // response_delay=5 gives ideal_stack_size=5 (5s / 1s poll_rate)
            let function_uid = create_standard_function_with_steps(&config, 5, 2.0, true, 2, 100);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 25), (50.0, 50), (90.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            // Warm up at 80C: first cycle applies immediately (first-run path),
            // subsequent cycles fill the hysteresis stack.
            for _ in 0..7 {
                set_temp_status(&device, &temp_channel_name, 80.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let warmup_speeds = set_speeds.borrow().clone();
            assert!(
                !warmup_speeds.is_empty(),
                "warmup should apply at least one speed"
            );
            let warmup_duty = *warmup_speeds.last().unwrap();
            let warmup_speed_count = warmup_speeds.len();

            // 3 cycles is fewer than response_delay=5: the hysteresis stack still has
            // 80C entries at the front, so duty should NOT change yet.
            for _ in 0..3 {
                set_temp_status(&device, &temp_channel_name, 50.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let after_partial_drop = set_speeds.borrow().clone();
            assert_eq!(
                after_partial_drop.len(),
                warmup_speed_count,
                "no new speeds should be applied before delay elapses"
            );
            assert_eq!(
                *after_partial_drop.last().unwrap(),
                warmup_duty,
                "duty should NOT have dropped yet (hysteresis delay not elapsed)"
            );

            // 2 more cycles make 5 since the drop: the stack is fully flushed with 50C
            // and duty should change.
            for _ in 0..2 {
                set_temp_status(&device, &temp_channel_name, 50.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let final_speeds = set_speeds.borrow().clone();
            let final_duty = *final_speeds.last().unwrap();
            assert!(
                final_duty < warmup_duty,
                "duty should have dropped after hysteresis delay elapsed, \
                 warmup={warmup_duty}, final={final_duty}"
            );
            assert_eq!(
                final_duty, 50,
                "duty should match the profile target at 50C"
            );
        });
    }

    #[test]
    #[serial]
    fn test_only_downward_no_oscillation_with_temp_noise() {
        cc_fs::test_runtime(async {
            // The bypass requires target_duty >= last_duty + step_min, so noise that
            // creates duty diffs below step_min is filtered out.
            // Profile slope at 50C: (100-50)/(90-50) = 1.25 duty/degree.
            // Noise of ±2C = ~2.5% duty change, below step_min=5.
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            let function_uid = create_standard_function_with_steps(&config, 3, 2.0, true, 5, 100);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 25), (50.0, 50), (90.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            for _ in 0..5 {
                set_temp_status(&device, &temp_channel_name, 80.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            for _ in 0..5 {
                set_temp_status(&device, &temp_channel_name, 50.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let duty_after_drop = *set_speeds.borrow().last().unwrap();
            let count_after_drop = set_speeds.borrow().len();

            // ±2C around 50C is within deviance=2.0.
            let noise_temps = [51., 49., 52., 48., 50., 51., 49., 50., 52., 50.];
            for &temp in &noise_temps {
                set_temp_status(&device, &temp_channel_name, temp);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let final_count = set_speeds.borrow().len();
            assert_eq!(
                final_count, count_after_drop,
                "temp noise should not cause any duty changes"
            );
            assert_eq!(
                *set_speeds.borrow().last().unwrap(),
                duty_after_drop,
                "duty should remain stable despite temp noise"
            );
        });
    }

    #[test]
    #[serial]
    fn test_bypass_min_at_extremes_reaches_100_below_min_diff() {
        cc_fs::test_runtime(async {
            let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
            let fan_channel_name = create_controllable_fan(&device, "fan1");
            let temp_channel_name = create_temp(&device, "temp1");
            let device_uid = device.borrow().uid.clone();

            // step_size_min=20 so a +5 final jump would normally be filtered.
            let function_uid = create_identity_function_with_bypass(&config, 20, 100, true);
            let profile_uid = create_graph_profile_with_temp_source_and_function(
                &config,
                vec![(20.0, 0), (80.0, 95), (90.0, 100)],
                TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: temp_channel_name.clone(),
                },
                &function_uid,
            );

            engine
                .set_profile(&device_uid, &fan_channel_name, &profile_uid)
                .await
                .unwrap();

            // Tick 1: 80C, target=95. First-application path applies 95.
            set_temp_status(&device, &temp_channel_name, 80.);
            moro_local::async_scope!(|scope| {
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await
            .unwrap();

            // Subsequent ticks at 90C: target=100, abs_diff=5, below step_min=20.
            // Without bypass this would stay at 95; with bypass it must reach 100.
            for _ in 0..3 {
                set_temp_status(&device, &temp_channel_name, 90.);
                moro_local::async_scope!(|scope| {
                    engine.process_scheduled_speeds(scope);
                    Ok(())
                })
                .await
                .unwrap();
            }

            let speeds = set_speeds.borrow().clone();
            assert!(!speeds.is_empty(), "at least one speed should be applied");
            assert_eq!(
                *speeds.last().unwrap(),
                100,
                "bypass should let the fan reach exactly 100% despite step_size_min=20"
            );
        });
    }

    /// Each cycle gets its own scope so spawned speed tasks complete before the next
    /// one starts.
    async fn process_cycles(
        engine: &Engine,
        device: &DeviceLock,
        temp_name: &TempName,
        temp_celsius: Temp,
        cycle_count: usize,
    ) {
        for _ in 0..cycle_count {
            set_temp_status(device, temp_name, temp_celsius);
            let cycle_result: Result<()> = moro_local::async_scope!(|scope| {
                engine.process_scheduled_speeds(scope);
                Ok(())
            })
            .await;
            cycle_result.unwrap();
        }
    }

    /// 45C interpolates to 34% and 75C to 65%, giving a 31% span for a 1% step to
    /// work through.
    fn ramp_test_curve() -> Vec<(Temp, Duty)> {
        vec![(40.0, 30), (60.0, 45), (75.0, 65), (85.0, 100)]
    }

    async fn setup_ramp_test(
        create_function: impl FnOnce(&Config) -> FunctionUID,
    ) -> (DeviceLock, Engine, TempName, Rc<RefCell<Vec<Duty>>>) {
        let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
        let fan_channel_name = create_controllable_fan(&device, "fan1");
        let temp_channel_name = create_temp(&device, "temp1");
        let device_uid = device.borrow().uid.clone();

        let function_uid = create_function(&config);
        let profile_uid = create_graph_profile_with_temp_source_and_function(
            &config,
            ramp_test_curve(),
            TempSource {
                device_uid: device_uid.clone(),
                temp_name: temp_channel_name.clone(),
            },
            &function_uid,
        );

        engine
            .set_profile(&device_uid, &fan_channel_name, &profile_uid)
            .await
            .unwrap();
        (device, engine, temp_channel_name, set_speeds)
    }

    #[test]
    #[serial]
    fn test_standard_function_continues_stepping_down_with_small_steps() {
        cc_fs::test_runtime(async {
            // Issue #602: with a max decreasing step of 1 the limiter needs many cycles
            // to reach the target, but the hysteresis gate stops feeding the chain once
            // the temp goes flat, so only the 30 cycle safety latch advances the fan.
            // The limiter must step once per cycle instead. The 20 flat cycles stay
            // well under the latch.
            // The reporter's function: 1% max step down, 3s delay, 2C deviance.
            let (device, engine, temp_channel_name, set_speeds) = setup_ramp_test(|config| {
                create_standard_function_with_asymmetric_steps(config, 3, 2.0, false, 1, 100, 1, 1)
            })
            .await;

            process_cycles(&engine, &device, &temp_channel_name, 75., 6).await;
            let settled_count = set_speeds.borrow().len();
            assert_eq!(
                set_speeds.borrow().last(),
                Some(&65),
                "should settle on the 75C target before the drop"
            );

            process_cycles(&engine, &device, &temp_channel_name, 45., 20).await;

            let speeds = set_speeds.borrow().clone();
            let ramp = &speeds[settled_count..];
            // 20 held cycles minus the 2 the hysteresis stack needs to accept
            // the new temp, so exactly one step per cycle from there on.
            assert_eq!(ramp.len(), 18, "limiter must step once per cycle: {ramp:?}");
            assert_eq!(ramp[0], 64, "first step down from 65%: {ramp:?}");
            assert!(
                ramp.windows(2).all(|w| w[0] - w[1] == 1),
                "every step must be exactly the 1% max decreasing step: {ramp:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_standard_function_continues_stepping_up_with_small_steps() {
        cc_fs::test_runtime(async {
            // With only_downward=false the upward bypass never runs, so an upward ramp
            // would stall on the latch too.
            let (device, engine, temp_channel_name, set_speeds) = setup_ramp_test(|config| {
                create_standard_function_with_asymmetric_steps(config, 3, 2.0, false, 1, 1, 1, 1)
            })
            .await;

            process_cycles(&engine, &device, &temp_channel_name, 45., 10).await;
            let settled_count = set_speeds.borrow().len();
            assert_eq!(
                set_speeds.borrow().last(),
                Some(&34),
                "should settle on the 45C target before the climb"
            );

            process_cycles(&engine, &device, &temp_channel_name, 75., 20).await;

            let speeds = set_speeds.borrow().clone();
            let ramp = &speeds[settled_count..];
            // 20 held cycles minus the 2 the hysteresis stack needs to accept
            // the new temp, so exactly one step per cycle from there on.
            assert_eq!(ramp.len(), 18, "limiter must step once per cycle: {ramp:?}");
            assert_eq!(ramp[0], 35, "first step up from 34%: {ramp:?}");
            assert!(
                ramp.windows(2).all(|w| w[1] - w[0] == 1),
                "every step must be exactly the 1% max increasing step: {ramp:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_standard_function_stops_stepping_at_target() {
        cc_fs::test_runtime(async {
            // The 31 step ramp gets 80 cycles, far more than it needs.
            let (device, engine, temp_channel_name, set_speeds) = setup_ramp_test(|config| {
                create_standard_function_with_asymmetric_steps(config, 3, 2.0, false, 1, 100, 1, 1)
            })
            .await;

            process_cycles(&engine, &device, &temp_channel_name, 75., 6).await;
            let settled_count = set_speeds.borrow().len();

            process_cycles(&engine, &device, &temp_channel_name, 45., 80).await;

            let speeds = set_speeds.borrow().clone();
            let ramp = &speeds[settled_count..];
            assert_eq!(
                ramp.last(),
                Some(&34),
                "ramp must settle exactly on the 45C target: {ramp:?}"
            );
            assert!(
                ramp.iter().all(|&duty| (34..65).contains(&duty)),
                "ramp must stay between the start and target duty: {ramp:?}"
            );
            assert!(
                ramp.windows(2).all(|w| w[1] <= w[0]),
                "a downward ramp must never step back up: {ramp:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_standard_function_holds_within_deadband_when_not_clamped() {
        cc_fs::test_runtime(async {
            // The continuation must not turn the hysteresis gate into a no-op. Without
            // a max clamp the limiter reaches the target in a single write, so a later
            // temp drift inside the deviance band must apply nothing at all.
            // The 20 held cycles stay under the safety latch.
            let (device, engine, temp_channel_name, set_speeds) = setup_ramp_test(|config| {
                create_standard_function_with_steps(config, 3, 2.0, false, 1, 100)
            })
            .await;

            process_cycles(&engine, &device, &temp_channel_name, 60., 6).await;
            let settled_count = set_speeds.borrow().len();
            assert_eq!(
                set_speeds.borrow().last(),
                Some(&45),
                "should settle on the 60C target before the drift"
            );

            process_cycles(&engine, &device, &temp_channel_name, 61., 20).await;

            let speeds = set_speeds.borrow().clone();
            assert!(
                speeds[settled_count..].is_empty(),
                "drift inside the deviance band must not apply anything: {:?}",
                &speeds[settled_count..]
            );
        });
    }

    fn create_windowed_function(
        config: &Config,
        stabilization_window_up: u8,
        stabilization_window_down: u16,
        step_size_min: Duty,
        step_size_max: Duty,
        threshold_hopping: bool,
    ) -> FunctionUID {
        let function_uid = Uuid::new_v4().to_string();
        config
            .set_function(windowed_function(
                &function_uid,
                stabilization_window_up,
                stabilization_window_down,
                step_size_min,
                step_size_max,
                threshold_hopping,
            ))
            .unwrap();
        function_uid
    }

    fn windowed_function(
        function_uid: &FunctionUID,
        stabilization_window_up: u8,
        stabilization_window_down: u16,
        step_size_min: Duty,
        step_size_max: Duty,
        threshold_hopping: bool,
    ) -> Function {
        Function {
            uid: function_uid.clone(),
            name: "WindowedFunction".to_string(),
            step_size_min,
            step_size_max,
            threshold_hopping,
            kind: FunctionKind::Standard {
                deviance: Some(0.0),
                only_downward: Some(false),
                response_delay: Some(0),
                stabilization_window_up,
                stabilization_window_down,
            },
            ..Default::default()
        }
    }

    /// 40C interpolates to 50%, 60C to 75%.
    fn window_test_curve() -> Vec<(Temp, Duty)> {
        vec![(20.0, 25), (40.0, 50), (60.0, 75), (80.0, 100)]
    }

    struct WindowTest {
        device: DeviceLock,
        engine: Engine,
        config: Rc<Config>,
        temp_name: TempName,
        set_speeds: Rc<RefCell<Vec<Duty>>>,
        function_uid: FunctionUID,
    }

    impl WindowTest {
        /// Runs one tick at `temp_celsius` and returns the duties written in it.
        async fn tick(&self, temp_celsius: Temp) -> Vec<Duty> {
            set_temp_status(&self.device, &self.temp_name, temp_celsius);
            tick(&self.engine, &self.set_speeds).await
        }

        /// Runs `tick_count` ticks at `temp_celsius` and returns each tick's writes.
        async fn ticks(&self, temp_celsius: Temp, tick_count: usize) -> Vec<Vec<Duty>> {
            let mut writes = Vec::with_capacity(tick_count);
            for _ in 0..tick_count {
                writes.push(self.tick(temp_celsius).await);
            }
            writes
        }
    }

    /// The Profile goes on `channel_count` fans, each set from the device settings so a
    /// Function edit re-applies it.
    async fn setup_window_test(
        curve: Vec<(Temp, Duty)>,
        channel_count: usize,
        create_function: impl FnOnce(&Config) -> FunctionUID,
    ) -> WindowTest {
        let (device, engine, config, set_speeds, _should_fail) = setup_single_device();
        let temp_name = create_temp(&device, "temp1");
        let device_uid = device.borrow().uid.clone();
        let function_uid = create_function(&config);
        let profile_uid = create_graph_profile_with_temp_source_and_function(
            &config,
            curve,
            TempSource {
                device_uid: device_uid.clone(),
                temp_name: temp_name.clone(),
            },
            &function_uid,
        );
        for fan_index in 1..=channel_count {
            let setting = Setting {
                channel_name: create_controllable_fan(&device, &format!("fan{fan_index}")),
                kind: SettingKind::Profile {
                    profile_uid: profile_uid.clone(),
                },
            };
            config.set_device_setting(&device_uid, &setting);
            engine
                .set_config_setting(&device_uid, &setting)
                .await
                .unwrap();
        }
        WindowTest {
            device,
            engine,
            config,
            temp_name,
            set_speeds,
            function_uid,
        }
    }

    fn no_writes(writes: &[Vec<Duty>]) -> bool {
        writes.iter().all(Vec::is_empty)
    }

    #[test]
    #[serial]
    fn stabilization_windows_ignore_a_spike_and_hold_after_load() {
        cc_fs::test_runtime(async {
            // "Ignore spikes shorter than 3s, hold speed for 60s after load."
            let t = setup_window_test(window_test_curve(), 1, |config| {
                create_windowed_function(config, 3, 60, 2, 100, true)
            })
            .await;
            assert_eq!(t.tick(40.).await, vec![50]);
            assert!(no_writes(&t.ticks(40., 3).await));

            let spike = [t.ticks(60., 2).await, t.ticks(40., 3).await].concat();
            assert!(
                no_writes(&spike),
                "a 2s spike must not move the fan: {spike:?}"
            );

            let rise = t.ticks(60., 3).await;
            assert!(no_writes(&rise), "the rise is held for 3s: {rise:?}");
            assert_eq!(t.tick(60.).await, vec![75], "applied 3s after the rise");

            let hold = t.ticks(40., 60).await;
            assert!(
                hold.concat().iter().all(|&duty| duty == 75),
                "only the safety latch re-applies the held duty: {hold:?}"
            );
            assert_eq!(
                hold.concat().len(),
                1,
                "one latch re-apply in 60s: {hold:?}"
            );
            assert_eq!(t.tick(40.).await, vec![50], "applied 60s after the drop");
        });
    }

    #[test]
    #[serial]
    fn a_down_window_goes_from_a_dip_straight_to_the_later_target() {
        cc_fs::test_runtime(async {
            // With only downward hysteresis the fan drops to the 50C duty when the delay
            // expires and then climbs to the 62C duty. The window skips the undershoot.
            let t = setup_window_test(vec![(20.0, 20), (80.0, 80)], 1, |config| {
                create_windowed_function(config, 0, 10, 2, 100, true)
            })
            .await;
            assert_eq!(t.tick(75.).await, vec![75]);

            let writes = [t.ticks(50., 3).await, t.ticks(62., 15).await].concat();

            assert_eq!(writes.concat(), vec![62], "{writes:?}");
            assert_eq!(
                writes.iter().position(|w| w.is_empty().not()),
                Some(10),
                "the 75C target leaves the 10s window on the 10th tick after it: {writes:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn a_window_expiring_on_a_flat_temp_releases_without_the_safety_latch() {
        cc_fs::test_runtime(async {
            // The hysteresis gate is silent on a flat temp, so nothing new reaches the window
            // after the drop. The held target has to release it, well before the 30s latch.
            let t = setup_window_test(window_test_curve(), 1, |config| {
                create_windowed_function(config, 0, 10, 2, 100, true)
            })
            .await;
            assert_eq!(t.tick(60.).await, vec![75]);

            let hold = t.ticks(40., 10).await;
            assert!(no_writes(&hold), "{hold:?}");
            assert_eq!(t.tick(40.).await, vec![50]);
            assert!(no_writes(&t.ticks(40., 5).await));
        });
    }

    #[test]
    #[serial]
    fn a_hold_at_full_speed_writes_nothing_while_the_temp_moves() {
        cc_fs::test_runtime(async {
            // Every temp change reaches the window, and bypass_min_at_extremes lets a 100%
            // duty through the min step even when it is already applied.
            let t = setup_window_test(window_test_curve(), 1, |config| {
                let function_uid = Uuid::new_v4().to_string();
                config
                    .set_function(Function {
                        bypass_min_at_extremes: true,
                        ..windowed_function(&function_uid, 0, 10, 2, 100, true)
                    })
                    .unwrap();
                function_uid
            })
            .await;
            assert_eq!(t.tick(80.).await, vec![100]);

            let mut hold = Vec::with_capacity(10);
            for temp_celsius in [60., 61., 60., 61., 60., 61., 60., 61., 60., 61.] {
                hold.push(t.tick(temp_celsius).await);
            }

            assert!(no_writes(&hold), "{hold:?}");
            assert_eq!(
                t.tick(60.).await,
                vec![76],
                "the release goes to the highest target left in the window, 61C's"
            );
        });
    }

    fn hysteresis_function_without_hopping(
        function_uid: &FunctionUID,
        response_delay: u8,
    ) -> Function {
        Function {
            uid: function_uid.clone(),
            name: "HysteresisFunction".to_string(),
            step_size_min: 2,
            step_size_max: 100,
            threshold_hopping: false,
            kind: FunctionKind::Standard {
                deviance: Some(2.0),
                only_downward: Some(false),
                response_delay: Some(response_delay),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        }
    }

    #[test]
    #[serial]
    fn the_first_tick_without_hopping_applies_the_current_temp() {
        cc_fs::test_runtime(async {
            let t = setup_window_test(window_test_curve(), 1, |config| {
                let function_uid = Uuid::new_v4().to_string();
                config
                    .set_function(hysteresis_function_without_hopping(&function_uid, 0))
                    .unwrap();
                function_uid
            })
            .await;
            assert_eq!(t.tick(60.).await, vec![75]);
            assert!(no_writes(&t.ticks(60., 3).await));
        });
    }

    /// `setup_window_test` leaves the history as startup and wake do: zeros before one reading.
    #[test]
    #[serial]
    fn the_first_tick_with_a_response_delay_applies_the_current_temp() {
        cc_fs::test_runtime(async {
            for only_downward in [false, true] {
                let t = setup_window_test(window_test_curve(), 1, |config| {
                    create_standard_function(config, 5, 2.0, only_downward)
                })
                .await;
                assert_eq!(t.tick(60.).await, vec![75], "{only_downward}");
                assert!(no_writes(&t.ticks(60., 6).await), "{only_downward}");
            }
        });
    }

    #[test]
    #[serial]
    fn a_drop_right_after_the_first_tick_waits_for_the_whole_response_delay() {
        cc_fs::test_runtime(async {
            let t = setup_window_test(window_test_curve(), 1, |config| {
                create_standard_function(config, 5, 2.0, true)
            })
            .await;
            assert_eq!(t.tick(60.).await, vec![75]);
            let held = t.ticks(40., 4).await;
            assert!(no_writes(&held), "{held:?}");
            assert_eq!(t.tick(40.).await, vec![50]);
        });
    }

    /// Replaying the readings from before the Profile was applied would lag the fan behind the
    /// temp, then make it jump.
    #[test]
    #[serial]
    fn a_profile_applied_mid_session_ignores_earlier_readings() {
        const HELD: Option<Duty> = None;
        let steady = [60., 60., 60., 60., 60., 60., 60.];
        let rising = [60., 64., 68., 72., 76., 80., 84.];
        let falling = [60., 56., 52., 48., 44., 40., 36.];
        let at_once = [60, 64, 68, 72, 76, 80, 84].map(Some);
        let held = [Some(60), HELD, HELD, HELD, HELD, HELD, HELD];
        let rise_after_delay = [Some(60), HELD, HELD, HELD, HELD, Some(64), Some(68)];
        let fall_after_delay = [Some(60), HELD, HELD, HELD, HELD, Some(56), Some(52)];
        cc_fs::test_runtime(async {
            for (only_downward, temps, expected) in [
                (false, steady, held),
                (false, rising, rise_after_delay),
                (false, falling, fall_after_delay),
                (true, steady, held),
                (true, rising, at_once),
                (true, falling, fall_after_delay),
            ] {
                // Each duty equals its temp.
                let t = setup_window_test(vec![(0., 0), (100., 100)], 1, |config| {
                    create_standard_function(config, 5, 2.0, only_downward)
                })
                .await;
                for earlier in [40., 44., 48., 52., 56.] {
                    set_temp_status(&t.device, &t.temp_name, earlier);
                }

                let mut written = Vec::with_capacity(temps.len());
                for temp in temps {
                    written.push(t.tick(temp).await.last().copied());
                }

                assert_eq!(written, expected, "{only_downward} {temps:?}");
            }
        });
    }

    #[test]
    #[serial]
    fn a_source_at_0c_writes_its_extreme_duty_once() {
        cc_fs::test_runtime(async {
            let curve = vec![(0.0, 0), (40.0, 50), (80.0, 100)];
            let t = setup_window_test(curve, 1, |config| {
                let function_uid = Uuid::new_v4().to_string();
                let function = Function {
                    bypass_min_at_extremes: true,
                    ..hysteresis_function_without_hopping(&function_uid, 0)
                };
                config.set_function(function).unwrap();
                function_uid
            })
            .await;
            assert_eq!(t.tick(0.).await, vec![0]);
            let after = t.ticks(0., 5).await;
            assert!(no_writes(&after), "{after:?}");
        });
    }

    #[test]
    #[serial]
    fn a_function_edit_without_hopping_keeps_the_fan_on_its_target() {
        cc_fs::test_runtime(async {
            let t = setup_window_test(window_test_curve(), 1, |config| {
                let function_uid = Uuid::new_v4().to_string();
                config
                    .set_function(hysteresis_function_without_hopping(&function_uid, 3))
                    .unwrap();
                function_uid
            })
            .await;
            let settle = t.ticks(60., 6).await;
            assert_eq!(settle.concat().last(), Some(&75), "{settle:?}");

            t.config
                .update_function(hysteresis_function_without_hopping(&t.function_uid, 3))
                .unwrap();
            t.engine.function_updated(&t.function_uid).await;

            let after_edit = t.ticks(60., 3).await;
            assert!(
                after_edit.concat().iter().all(|&duty| duty == 75),
                "{after_edit:?}"
            );
        });
    }

    #[test]
    #[serial]
    fn a_window_change_to_0_or_100_skips_the_min_step() {
        cc_fs::test_runtime(async {
            let t = setup_window_test(
                vec![(20.0, 0), (30.0, 4), (70.0, 96), (80.0, 100)],
                1,
                |config| {
                    let function_uid = Uuid::new_v4().to_string();
                    config
                        .set_function(Function {
                            bypass_min_at_extremes: true,
                            ..windowed_function(&function_uid, 0, 3, 10, 100, true)
                        })
                        .unwrap();
                    function_uid
                },
            )
            .await;
            assert_eq!(t.tick(70.).await, vec![96]);
            assert_eq!(t.tick(80.).await, vec![100]);
            assert!(no_writes(&t.ticks(80., 3).await));

            assert_eq!(t.ticks(30., 4).await.concat(), vec![4]);
            assert!(no_writes(&t.ticks(30., 3).await));
            assert_eq!(
                t.ticks(20., 4).await,
                vec![vec![], vec![], vec![], vec![0]],
                "0% is written once the window holding 4% expires"
            );
        });
    }

    #[test]
    #[serial]
    fn the_step_limiter_still_bounds_a_window_release() {
        cc_fs::test_runtime(async {
            // With a max step below 100 the issue #602 continuation replays the temp on every
            // tick of the hold. The window receives the target it would have repeated anyway.
            let t = setup_window_test(window_test_curve(), 1, |config| {
                create_windowed_function(config, 0, 5, 1, 5, true)
            })
            .await;
            assert_eq!(t.tick(60.).await, vec![75]);

            let hold = t.ticks(40., 5).await;
            assert!(no_writes(&hold), "{hold:?}");
            let release = t.ticks(40., 8).await;
            assert_eq!(release.concat(), vec![70, 65, 60, 55, 50], "{release:?}");
            assert!(no_writes(&release[5..]));
        });
    }

    #[test]
    #[serial]
    fn a_latch_tick_without_hopping_gives_the_window_one_stale_target() {
        cc_fs::test_runtime(async {
            // Without hopping the latch tick replays the last applied temp, so a drop that
            // starts on it reaches the window one tick late.
            let t = setup_window_test(window_test_curve(), 1, |config| {
                create_windowed_function(config, 0, 3, 2, 100, false)
            })
            .await;
            assert_eq!(t.tick(60.).await, vec![75]);
            assert!(no_writes(&t.ticks(60., 30).await));

            assert_eq!(
                t.tick(40.).await,
                vec![75],
                "the latch re-applies the held duty"
            );
            assert!(no_writes(&t.ticks(40., 3).await));
            assert_eq!(t.tick(40.).await, vec![50]);
        });
    }

    #[test]
    #[serial]
    fn a_function_edit_restarts_the_window_of_a_multi_channel_profile() {
        cc_fs::test_runtime(async {
            // Two channels keep the Profile scheduled, and its processor metadata alive,
            // through the re-apply.
            let t = setup_window_test(window_test_curve(), 2, |config| {
                create_windowed_function(config, 0, 60, 2, 100, true)
            })
            .await;
            assert_eq!(t.tick(60.).await, vec![75, 75]);
            assert!(no_writes(&t.ticks(40., 5).await));

            t.config
                .update_function(windowed_function(&t.function_uid, 0, 60, 2, 100, true))
                .unwrap();
            t.engine.function_updated(&t.function_uid).await;

            assert_eq!(t.tick(40.).await, vec![50, 50]);
        });
    }

    #[test]
    fn log_device_channel_resolves_names() {
        crate::rt::test_runtime(async {
            let device = Rc::new(RefCell::new(Device::new(
                "nct6798".to_string(),
                DeviceType::Hwmon,
                0,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            )));
            let device_uid = device.borrow().uid.clone();
            let mut devices: HashMap<DeviceUID, DeviceLock> = HashMap::new();
            devices.insert(device_uid.clone(), device);
            let all_devices = Rc::new(devices);
            let config = Rc::new(Config::init_default_config().unwrap());
            config.create_device_list(&all_devices);

            let tmp = tempfile::tempdir().unwrap();
            let overrides = Rc::new(
                crate::overrides::OverridesController::init_from(tmp.path().join("overrides.toml"))
                    .await,
            );
            overrides
                .set_device_name(&device_uid, "hint", Some("Motherboard"))
                .await
                .unwrap();
            overrides
                .set_channel_label(
                    &device_uid,
                    "hint",
                    &"fan1".to_string(),
                    None,
                    Some("Front Intake"),
                )
                .await
                .unwrap();

            overrides.capture_detected_names(&all_devices, &config);
            let engine = Engine::new(
                Rc::clone(&all_devices),
                &Rc::new(Repositories::default()),
                config,
                Rc::new(crate::calibration::CalibrationStore::empty()),
                Rc::new(crate::calibration::FanStateMap::new()),
                overrides,
            );

            assert_eq!(
                engine.log_device_channel(&device_uid, "fan1"),
                "Motherboard (nct6798) | Front Intake (fan1)"
            );
            assert_eq!(
                engine.log_device_channel(&device_uid, "fan2"),
                "Motherboard (nct6798) | fan2"
            );
            // No layer names the device: the pair must still read as a device and a channel
            // rather than leak a bare UID.
            let unknown_uid = "unknown-uid".to_string();
            assert_eq!(
                engine.log_device_channel(&unknown_uid, "fan1"),
                "unknown device (unknown-uid) | fan1"
            );
        });
    }

    fn setup_calibrated_device() -> (DeviceLock, Engine, Rc<crate::calibration::CalibrationStore>) {
        let h = setup_harness();
        // Calibration requests name their channels, and the engine refuses ones it lacks.
        for fan in ["fan1", "fan2"] {
            h.device
                .borrow_mut()
                .info
                .channels
                .insert(fan.to_string(), ChannelInfo::default());
        }
        (h.device, h.engine, h.calibration_store)
    }

    fn setup_engine_with_speed_recorder() -> (Engine, Rc<Config>, DeviceUID, Rc<RefCell<Vec<u8>>>) {
        let h = setup_harness();
        let device_uid = h.device.borrow().uid.clone();
        (h.engine, h.config, device_uid, h.set_speeds)
    }

    fn sample_smooth_calibration() -> crate::calibration::Calibration {
        use crate::calibration::{CurveKind, DutySample};
        let up: Vec<DutySample> = (0..21usize)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * 5,
                rpm: 100 * u32::try_from(i).expect("fits in u32"),
            })
            .collect();
        let down = up.clone();
        crate::calibration::Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 500,
            min_start_duty: 5,
            min_sustain_duty: 5,
            min_stable_duty: 5,
            max_eff_duty: 95,
            rpm_max: 2000,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: chrono::Local::now(),
        }
    }

    fn push_channel_status(
        device: &DeviceLock,
        channel: ChannelName,
        rpm: Option<u32>,
        duty_device: f64,
    ) {
        // `duty_device` is the value a repo would have observed from hardware
        // before the mapping pass runs.
        use crate::device::ChannelStatus;
        let mut status = Status::default();
        status.channels.push(ChannelStatus {
            name: channel,
            rpm,
            duty: Some(duty_device),
            ..Default::default()
        });
        device.borrow_mut().set_status(status);
    }

    #[test]
    #[serial]
    fn unmanaged_channel_restores_to_auto_not_manual() {
        // The sweep sets pwm_enable=1, so the post-sweep restore-to-auto is
        // load-bearing. A channel that starts Unmanaged, whether via the Default
        // profile "0" or with no stored setting, must come back Unmanaged and
        // keep its stored setting untouched.
        use crate::calibration::DiagnosisHost;
        use crate::setting::{Setting, SettingKind, DEFAULT_PROFILE_UID};
        cc_fs::test_runtime(async {
            let (engine, config, device_uid, set_speeds) = setup_engine_with_speed_recorder();

            let chan_default = "fan1".to_string();
            config.set_device_setting(
                &device_uid,
                &Setting {
                    channel_name: chan_default.clone(),
                    kind: SettingKind::Profile {
                        profile_uid: DEFAULT_PROFILE_UID.to_string(),
                    },
                },
            );
            let snapshot = engine.snapshot_channel(&device_uid, &chan_default);
            engine
                .restore_setting(&snapshot)
                .await
                .expect("restore default profile");
            assert!(
                set_speeds.borrow().is_empty(),
                "restoring Unmanaged must take the reset path, not write a manual duty: {:?}",
                set_speeds.borrow()
            );
            let stored = config
                .get_device_channel_settings(&device_uid, &chan_default)
                .expect("setting present");
            assert!(
                matches!(
                    &stored.kind,
                    SettingKind::Profile { profile_uid } if profile_uid == DEFAULT_PROFILE_UID
                ),
                "calibration must leave the stored Unmanaged setting untouched"
            );

            let chan_unset = "fan2".to_string();
            let snapshot_unset = engine.snapshot_channel(&device_uid, &chan_unset);
            engine
                .restore_setting(&snapshot_unset)
                .await
                .expect("restore unset channel");
            assert!(
                set_speeds.borrow().is_empty(),
                "restoring an unset channel must not write a manual duty"
            );
        });
    }

    #[test]
    #[serial]
    fn unmanaged_channel_gets_its_duty_from_before_calibration_back() {
        // A reset leaves the duty where the sweep put it.
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            push_channel_status(&h.device, "fan2".to_string(), Some(800), 40.0);

            let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");
            assert_eq!(snapshot.prior_device_duty, Some(40));
            h.engine
                .restore_setting(&snapshot)
                .await
                .expect("restore unset channel");
            assert_eq!(*h.set_speeds.borrow(), vec![40]);
        });
    }

    fn save_fixed_speed(h: &MockHarness, channel_name: &str, speed_fixed: Duty) {
        let device_uid = h.device.borrow().uid.clone();
        h.config.set_device_setting(
            &device_uid,
            &Setting {
                channel_name: channel_name.to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed },
            },
        );
    }

    #[test]
    #[serial]
    fn a_setting_changed_during_calibration_applies_when_it_ends() {
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            push_channel_status(&h.device, "fan2".to_string(), Some(800), 40.0);
            save_fixed_speed(&h, "fan2", 60);
            let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");

            save_fixed_speed(&h, "fan2", 30);
            h.engine.restore_setting(&snapshot).await.unwrap();
            assert_eq!(*h.set_speeds.borrow(), vec![30]);

            let unmanaged = Setting {
                channel_name: "fan2".to_string(),
                kind: SettingKind::Reset {
                    reset_to_default: true,
                },
            };
            h.config.set_device_setting(&device_uid, &unmanaged);
            h.engine.restore_setting(&snapshot).await.unwrap();

            // The duty from before the sweep, and then the reset.
            assert_eq!(*h.set_speeds.borrow(), vec![30, 40]);
        });
    }

    /// Runs `update` while another change to the device is in progress, which ends with a fixed
    /// speed of 30 saved for `fan2`.
    async fn after_a_change_in_progress(h: &MockHarness, update: impl Future<Output = ()>) {
        let device_uid = h.device.borrow().uid.clone();
        let change_in_progress = h.engine.lock_settings(&device_uid).await;
        let end_change = async {
            crate::rt::sleep(std::time::Duration::from_millis(5)).await;
            save_fixed_speed(h, "fan2", 30);
            drop(change_in_progress);
        };
        futures_util::join!(update, end_change);
    }

    #[test]
    #[serial]
    fn an_update_never_brings_a_replaced_profile_back() {
        cc_fs::test_runtime(async {
            for update in ["Profile updated", "Function updated", "Profile deleted"] {
                let h = setup_harness();
                let device_uid = h.device.borrow().uid.clone();
                let fixed_60 = ProfileKind::Fixed {
                    speed_fixed: Some(60),
                };
                let profile_uid = create_profile_of_kind(&h.config, fixed_60);
                set_channel_profile(&h, "fan2", &profile_uid);
                let function_uid = Profile::default().function_uid;

                after_a_change_in_progress(&h, async {
                    match update {
                        "Profile updated" => h.engine.profile_updated(&profile_uid).await,
                        "Function updated" => h.engine.function_updated(&function_uid).await,
                        _ => h.engine.profile_deleted(&profile_uid).await.unwrap(),
                    }
                })
                .await;

                assert!(h.set_speeds.borrow().is_empty(), "{update}");
                let saved = h.config.get_device_channel_settings(&device_uid, "fan2");
                assert_eq!(
                    saved.unwrap().kind,
                    SettingKind::SpeedFixed { speed_fixed: 30 },
                    "{update}"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn no_calibration_change_brings_a_replaced_speed_back() {
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            for update in ["Restore", "Delete"] {
                let h = setup_harness();
                let device_uid = h.device.borrow().uid.clone();
                save_fixed_speed(&h, "fan2", 60);
                let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");
                let key = (device_uid, "fan2".to_string());

                after_a_change_in_progress(&h, async {
                    if update == "Restore" {
                        h.engine.restore_setting(&snapshot).await.unwrap();
                    } else {
                        h.engine.delete_calibration(&key).await.unwrap();
                    }
                })
                .await;

                assert_eq!(*h.set_speeds.borrow(), vec![30], "{update}");
            }
        });
    }

    fn create_profile_of_kind(config: &Config, kind: ProfileKind) -> ProfileUID {
        let profile_uid = Uuid::new_v4().to_string();
        config
            .set_profile(Profile {
                uid: profile_uid.clone(),
                name: "Test Profile".to_string(),
                kind,
                ..Default::default()
            })
            .unwrap();
        profile_uid
    }

    fn set_channel_profile(h: &MockHarness, channel_name: &str, profile_uid: &ProfileUID) {
        let device_uid = h.device.borrow().uid.clone();
        h.config.set_device_setting(
            &device_uid,
            &Setting {
                channel_name: channel_name.to_string(),
                kind: SettingKind::Profile {
                    profile_uid: profile_uid.clone(),
                },
            },
        );
    }

    #[test]
    #[serial]
    fn default_type_profile_with_any_uid_gets_its_prior_duty_back() {
        // A Default-type profile is not only uid "0": the UI creates more
        // of them, and each restores by a reset.
        use crate::calibration::DiagnosisHost;
        use crate::setting::DEFAULT_PROFILE_UID;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let profile_uid = create_profile_of_kind(&h.config, ProfileKind::Default);
            assert_ne!(profile_uid, DEFAULT_PROFILE_UID);
            set_channel_profile(&h, "fan2", &profile_uid);
            push_channel_status(&h.device, "fan2".to_string(), Some(800), 40.0);

            let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");
            h.engine
                .restore_setting(&snapshot)
                .await
                .expect("restore default-type profile");

            assert_eq!(*h.set_speeds.borrow(), vec![40]);
        });
    }

    #[test]
    #[serial]
    fn managed_profile_restore_does_not_write_the_prior_duty() {
        // Only the profile's own duty (60) may be written: the prior duty
        // (40) ahead of it would be a stray write on a managed channel.
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let profile_uid = create_profile_of_kind(
                &h.config,
                ProfileKind::Fixed {
                    speed_fixed: Some(60),
                },
            );
            set_channel_profile(&h, "fan2", &profile_uid);
            push_channel_status(&h.device, "fan2".to_string(), Some(800), 40.0);

            let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");
            h.engine
                .restore_setting(&snapshot)
                .await
                .expect("restore fixed profile");

            assert_eq!(*h.set_speeds.borrow(), vec![60]);
        });
    }

    #[test]
    #[serial]
    fn default_profile_channel_gets_its_prior_duty_back() {
        use crate::calibration::DiagnosisHost;
        use crate::setting::DEFAULT_PROFILE_UID;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            set_channel_profile(&h, "fan2", &DEFAULT_PROFILE_UID.to_string());
            push_channel_status(&h.device, "fan2".to_string(), Some(800), 40.0);

            let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");
            assert_eq!(snapshot.prior_device_duty, Some(40));
            h.engine
                .restore_setting(&snapshot)
                .await
                .expect("restore default profile");

            assert_eq!(*h.set_speeds.borrow(), vec![40]);
        });
    }

    #[test]
    #[serial]
    fn smooth_calibrated_channel_snapshots_device_duty_not_true_duty() {
        // The status holds true-duty on this channel and the restore
        // writes raw, so the snapshot must hold the device duty.
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            let (device, engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            let calibration = sample_smooth_calibration();
            calibration_store
                .insert_unsaved((device_uid.clone(), channel.clone()), calibration.clone());
            push_channel_status(&device, channel.clone(), Some(400), 20.0);
            // 400 RPM between the 100 RPM floor and 2000 RPM max:
            // (400 - 100) / (2000 - 100) * 100 = 15.8, shown as 16%.
            let reported = device
                .borrow()
                .latest_channel(&channel)
                .and_then(|sample| sample.duty);
            assert_eq!(reported, Some(16.0));
            let device_duty = calibration
                .true_to_device(16)
                .expect("smooth calibration maps")
                .sustain;
            assert_ne!(device_duty, 16);

            let snapshot = engine.snapshot_channel(&device_uid, &channel);

            assert_eq!(snapshot.prior_device_duty, Some(device_duty));
        });
    }

    #[test]
    #[serial]
    fn failed_prior_duty_write_does_not_skip_the_reset() {
        // Both writes fail, so the reset's error coming back shows the
        // reset ran after the failed duty write.
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            push_channel_status(&h.device, "fan2".to_string(), Some(800), 40.0);
            let snapshot = h.engine.snapshot_channel(&device_uid, "fan2");
            assert_eq!(snapshot.prior_device_duty, Some(40));
            h.should_fail.set(true);
            h.reset_should_fail.set(true);

            let restore = h.engine.restore_setting(&snapshot).await;

            assert!(matches!(
                CCError::from(restore.unwrap_err()),
                CCError::ExternalError { msg } if msg == "Simulated failure to reset"
            ));
            assert!(h.set_speeds.borrow().is_empty());
        });
    }

    #[test]
    #[serial]
    fn channel_without_a_usable_duty_snapshots_no_prior_duty() {
        use crate::calibration::DiagnosisHost;
        use crate::device::ChannelStatus;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();

            let no_status = h.engine.snapshot_channel(&device_uid, "fan2");
            assert_eq!(no_status.prior_device_duty, None);

            let mut status = Status::default();
            status.channels.push(ChannelStatus {
                name: "fan2".to_string(),
                rpm: Some(800),
                duty: None,
                ..Default::default()
            });
            h.device.borrow_mut().set_status(status);
            let no_duty = h.engine.snapshot_channel(&device_uid, "fan2");
            assert_eq!(no_duty.prior_device_duty, None);

            push_channel_status(&h.device, "fan2".to_string(), Some(800), f64::NAN);
            let non_finite = h.engine.snapshot_channel(&device_uid, "fan2");
            assert_eq!(non_finite.prior_device_duty, None);

            h.engine
                .restore_setting(&non_finite)
                .await
                .expect("restore unset channel");
            assert!(h.set_speeds.borrow().is_empty());
        });
    }

    #[test]
    #[serial]
    fn apply_true_duty_rewrites_calibrated_smooth_channel() {
        // The rewrite runs inside Device::set_status via the engine-installed
        // augmenter, so the calibration must be in the store before the status
        // push.
        cc_fs::test_runtime(async {
            let (device, _engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            calibration_store
                .insert_unsaved((device_uid, channel.clone()), sample_smooth_calibration());
            push_channel_status(&device, channel.clone(), Some(1000), 50.0);

            let observed = device.borrow().latest_status().unwrap();
            let chan = observed
                .channels
                .iter()
                .find(|c| c.name == channel)
                .expect("channel present");
            // 1000 RPM on a 0..=2000 curve with rpm_floor at index 1 (=100):
            // (1000 - 100) / (2000 - 100) * 100 = ~47%.
            let true_duty = chan.duty.expect("duty rewritten");
            assert!(
                (40.0..=55.0).contains(&true_duty),
                "expected ~47% true-duty, got {true_duty}"
            );
        });
    }

    #[test]
    #[serial]
    fn apply_true_duty_leaves_uncalibrated_channel_alone() {
        cc_fs::test_runtime(async {
            let (device, _engine, _calibration_store) = setup_calibrated_device();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            push_channel_status(&device, channel.clone(), Some(1000), 50.0);

            let observed = device.borrow().latest_status().unwrap();
            let chan = observed
                .channels
                .iter()
                .find(|c| c.name == channel)
                .expect("channel present");
            assert_eq!(chan.duty, Some(50.0));
        });
    }

    #[test]
    #[serial]
    fn apply_true_duty_uses_device_duty_when_rpm_missing() {
        // Without an RPM reading the value is whatever the calibration's
        // down-curve maps the device-duty to: about 47% for a synthetic
        // 0..=2000 linear curve at device-duty 50%.
        cc_fs::test_runtime(async {
            let (device, _engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            calibration_store
                .insert_unsaved((device_uid, channel.clone()), sample_smooth_calibration());
            push_channel_status(&device, channel.clone(), None, 50.0);

            let observed = device.borrow().latest_status().unwrap();
            let chan = observed
                .channels
                .iter()
                .find(|c| c.name == channel)
                .expect("channel present");
            let true_duty = chan.duty.expect("duty rewritten via device-duty path");
            assert!(
                (40.0..=55.0).contains(&true_duty),
                "expected ~47% device-duty-derived true-duty, got {true_duty}"
            );
        });
    }

    #[test]
    #[serial]
    fn apply_true_duty_keeps_device_value_when_rpm_diverges() {
        // Switching to the RPM-derived value on disagreement tripped
        // false-positively on firmware-kick fans, so the device-derived value
        // always wins when present: the display reflects what the daemon wrote,
        // not transient RPM dips.
        cc_fs::test_runtime(async {
            let (device, _engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            calibration_store
                .insert_unsaved((device_uid, channel.clone()), sample_smooth_calibration());
            // Device-duty 50% implies ~47% true while the fan reports 0 RPM: the
            // display must not drop to 0%.
            push_channel_status(&device, channel.clone(), Some(0), 50.0);

            let observed = device.borrow().latest_status().unwrap();
            let chan = observed
                .channels
                .iter()
                .find(|c| c.name == channel)
                .expect("channel present");
            let true_duty = chan.duty.expect("duty rewritten");
            assert!(
                (40.0..=55.0).contains(&true_duty),
                "expected ~47% device-derived true-duty, got {true_duty}"
            );
        });
    }

    #[test]
    #[serial]
    fn diagnosis_host_current_rpm_reads_status_history() {
        cc_fs::test_runtime(async {
            use crate::calibration::DiagnosisHost as _;
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            push_channel_status(&device, channel.clone(), Some(1234), 50.0);

            let observed = engine.current_rpm(&device_uid, &channel).await;
            assert_eq!(observed, Some(1234));
        });
    }

    #[test]
    #[serial]
    fn diagnosis_host_current_rpm_none_for_unknown_channel() {
        // None makes the diagnoser record a zero sample.
        cc_fs::test_runtime(async {
            use crate::calibration::DiagnosisHost as _;
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            push_channel_status(&device, "fan1".to_string(), Some(800), 30.0);

            let observed = engine.current_rpm(&device_uid, "fan-missing").await;
            assert_eq!(observed, None);
        });
    }

    #[test]
    #[serial]
    fn diagnosis_host_max_temp_finds_hottest_value() {
        // The sensor identity and the over-limit count let a temp gate name the
        // offending reading and report breadth rather than a bare number.
        cc_fs::test_runtime(async {
            use crate::calibration::DiagnosisHost as _;
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let mut status = Status::default();
            status.temps.push(TempStatus {
                name: "t1".to_string(),
                temp: 45.0,
            });
            status.temps.push(TempStatus {
                name: "t2".to_string(),
                temp: 72.5,
            });
            status.temps.push(TempStatus {
                name: "t3".to_string(),
                temp: 80.0,
            });
            device
                .borrow_mut()
                .initialize_status_history_with(status, 1.0);

            let hottest = engine.hottest_temp(70.0).await;
            assert!(
                (hottest.celsius - 80.0).abs() < f64::EPSILON,
                "expected 80.0, got {}",
                hottest.celsius
            );
            assert!(
                hottest.sensor.contains("t3"),
                "sensor label must name the hottest reading (t3), got {}",
                hottest.sensor
            );
            assert!(
                hottest.sensor.contains("t1").not(),
                "sensor label must not name the cooler reading (t1), got {}",
                hottest.sensor
            );
            assert_eq!(hottest.over_limit_count, 2);
        });
    }

    #[test]
    #[serial]
    fn start_calibration_diagnosis_preflight_rejects_hot_system() {
        // The registry entry must be cleared so subsequent attempts can run.
        cc_fs::test_runtime(async {
            use crate::calibration::DiagnosisFailure;
            let (device, engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let mut status = Status::default();
            status.temps.push(TempStatus {
                name: "cpu".to_string(),
                temp: 80.0,
            });
            device
                .borrow_mut()
                .initialize_status_history_with(status, 1.0);
            let err = engine
                .start_calibration_diagnosis(device_uid.clone(), "fan1".to_string())
                .await
                .expect_err("preflight rejects hot system");
            assert!(matches!(err, DiagnosisFailure::PreflightTempTooHigh { .. }));
            let key: crate::calibration::ChannelKey = (device_uid, "fan1".to_string());
            assert!(!calibration_store.has(&key));
            assert!(!engine.is_calibration_in_progress(&key));
        });
    }

    #[test]
    #[serial]
    fn start_calibration_diagnosis_blocked_by_active_alert() {
        // An alert already Active on the channel was not caused by calibration, so
        // the fan itself is suspect and the sweep aborts in preflight.
        cc_fs::test_runtime(async {
            use crate::calibration::{CalibrationAlertGate, DiagnosisFailure};
            struct StubGate;
            impl CalibrationAlertGate for StubGate {
                fn active_alert_for_channel(
                    &self,
                    _device_uid: &str,
                    channel_name: &str,
                ) -> Option<String> {
                    (channel_name == "fan1").then(|| "Fan Alarm".to_string())
                }
            }
            let (device, engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            engine.set_alert_gate(Rc::new(StubGate));
            let err = engine
                .start_calibration_diagnosis(device_uid.clone(), "fan1".to_string())
                .await
                .expect_err("active alert blocks the sweep");
            assert!(matches!(err, DiagnosisFailure::BlockedByAlert { .. }));
            let key: crate::calibration::ChannelKey = (device_uid, "fan1".to_string());
            assert!(!calibration_store.has(&key));
            assert!(!engine.is_calibration_in_progress(&key));
        });
    }

    #[test]
    #[serial]
    fn calibration_batch_begin_rejects_active_alert() {
        cc_fs::test_runtime(async {
            use crate::calibration::CalibrationAlertGate;
            struct StubGate;
            impl CalibrationAlertGate for StubGate {
                fn active_alert_for_channel(
                    &self,
                    _device_uid: &str,
                    channel_name: &str,
                ) -> Option<String> {
                    (channel_name == "fan1").then(|| "Fan Alarm".to_string())
                }
            }
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            engine.set_alert_gate(Rc::new(StubGate));
            let err = engine
                .begin_calibration_batch(vec![(device_uid.clone(), "fan1".to_string())], 1)
                .expect_err("blocked channel rejects the batch");
            assert!(err.to_string().contains("Fan Alarm"));
            // The rejected batch was never installed, so a clean one begins.
            engine
                .begin_calibration_batch(vec![(device_uid, "fan2".to_string())], 1)
                .expect("unblocked channel begins");
        });
    }

    #[test]
    #[serial]
    fn calibration_batch_drives_each_channel_to_terminal() {
        // With a hot system every sweep short-circuits in preflight, so each entry
        // ends Failed, which still proves the queue advances through every channel
        // and ends.
        cc_fs::test_runtime(async {
            let (device, engine, _store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let mut status = Status::default();
            status.temps.push(TempStatus {
                name: "cpu".to_string(),
                temp: 80.0,
            });
            device
                .borrow_mut()
                .initialize_status_history_with(status, 1.0);
            let channels = vec![
                (device_uid.clone(), "fan1".to_string()),
                (device_uid.clone(), "fan2".to_string()),
            ];
            engine
                .begin_calibration_batch(channels, 1)
                .expect("batch begins");
            engine.drive_calibration_batch().await;
            let status = engine
                .calibration_batch_status()
                .expect("batch status present");
            assert!(!status.active);
            assert_eq!(status.entries.len(), 2);
            assert_eq!(status.entries[0].phase, "failed");
            assert_eq!(status.entries[1].phase, "failed");
        });
    }

    #[test]
    #[serial]
    fn calibration_batch_drives_a_concurrent_group() {
        // With concurrency 2 the driver runs both channels in one group (the
        // moro_local scope). A hot system fails both in preflight, which still
        // proves the concurrent path drives and joins.
        cc_fs::test_runtime(async {
            let (device, engine, _store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let mut status = Status::default();
            status.temps.push(TempStatus {
                name: "cpu".to_string(),
                temp: 80.0,
            });
            device
                .borrow_mut()
                .initialize_status_history_with(status, 1.0);
            let channels = vec![
                (device_uid.clone(), "fan1".to_string()),
                (device_uid.clone(), "fan2".to_string()),
            ];
            engine
                .begin_calibration_batch(channels, 2)
                .expect("batch begins");
            engine.drive_calibration_batch().await;
            let status = engine
                .calibration_batch_status()
                .expect("batch status present");
            assert!(!status.active);
            assert_eq!(status.entries.len(), 2);
            assert_eq!(status.entries[0].phase, "failed");
            assert_eq!(status.entries[1].phase, "failed");
        });
    }

    #[test]
    #[serial]
    fn a_wake_ends_the_whole_calibration_batch() {
        cc_fs::test_runtime(async {
            let (device, engine, _store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channels = ["fan1", "fan2"].map(|fan| (device_uid.clone(), fan.to_string()));
            engine
                .begin_calibration_batch(channels.to_vec(), 1)
                .unwrap();
            tokio::time::pause();
            let wake = async {
                crate::rt::sleep(std::time::Duration::from_millis(100)).await;
                engine.cancel_calibrations_after_sleep();
            };

            futures_util::join!(engine.drive_calibration_batch(), wake);

            let batch = engine.calibration_batch_status().unwrap();
            assert!(batch.active.not());
            assert!(batch.entries.iter().all(|entry| entry.phase == "cancelled"));
        });
    }

    #[test]
    #[serial]
    fn calibration_batch_refuses_unknown_channels() {
        cc_fs::test_runtime(async {
            let (device, engine, _store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            for unknown in [
                (device_uid.clone(), "fan9".to_string()),
                ("no-such-device".to_string(), "fan1".to_string()),
            ] {
                let err = engine
                    .begin_calibration_batch(
                        vec![(device_uid.clone(), "fan1".to_string()), unknown],
                        1,
                    )
                    .expect_err("an unknown channel refuses the batch");
                assert!(matches!(
                    err.downcast_ref::<CCError>(),
                    Some(CCError::NotFound { .. })
                ));
            }
            engine
                .begin_calibration_batch(vec![(device_uid, "fan1".to_string())], 1)
                .expect("a refused batch was never installed");
        });
    }

    #[test]
    #[serial]
    fn calibration_batch_refuses_empty_and_oversized_as_user_errors() {
        // An empty or oversized batch is the client's mistake: a 400, not the busy 409.
        cc_fs::test_runtime(async {
            let (device, engine, _store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let max = crate::calibration::MAX_BATCH_CHANNELS;
            let oversized = vec![(device_uid, "fan1".to_string()); max + 1];
            for channels in [Vec::new(), oversized] {
                let err = engine
                    .begin_calibration_batch(channels, 1)
                    .expect_err("a malformed batch is refused");
                assert!(matches!(
                    err.downcast_ref::<CCError>(),
                    Some(CCError::UserError { .. })
                ));
            }
        });
    }

    #[test]
    #[serial]
    fn calibration_batch_rejects_second_while_active() {
        cc_fs::test_runtime(async {
            let (device, engine, _store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let mut status = Status::default();
            status.temps.push(TempStatus {
                name: "cpu".to_string(),
                temp: 80.0,
            });
            device
                .borrow_mut()
                .initialize_status_history_with(status, 1.0);
            let channels = vec![(device_uid.clone(), "fan1".to_string())];
            engine
                .begin_calibration_batch(channels.clone(), 1)
                .expect("first begin");
            let err = engine
                .begin_calibration_batch(channels.clone(), 1)
                .expect_err("second begin conflicts");
            assert!(err.to_string().contains("already in progress"));
            engine.drive_calibration_batch().await;
            engine
                .begin_calibration_batch(channels, 1)
                .expect("begin allowed after finish");
        });
    }

    #[test]
    #[serial]
    fn cancel_calibration_returns_false_when_not_running() {
        // The REST layer maps false to a 404.
        cc_fs::test_runtime(async {
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let key: crate::calibration::ChannelKey = (device_uid, "fan1".to_string());
            assert!(!engine.cancel_calibration_diagnosis(&key));
        });
    }

    #[test]
    #[serial]
    fn set_calibration_overrides_returns_none_for_missing_calibration() {
        // The REST handler maps Ok(None) to a 404. The persistence branch is
        // exercised end-to-end: it writes to the configured calibration file,
        // which the unit test environment cannot create.
        cc_fs::test_runtime(async {
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let key: crate::calibration::ChannelKey = (device_uid, "fan1".to_string());
            let result = engine
                .set_calibration_overrides(&key, Some(true), Some(5000), Some(false))
                .await
                .expect("ok");
            assert!(result.is_none(), "no calibration stored -> None");
        });
    }

    #[test]
    #[serial]
    fn apply_true_duty_skips_stepped_calibration() {
        // A Stepped channel shows the raw device value, matching how the dispatch
        // layer leaves stepped channels in passthrough mode.
        cc_fs::test_runtime(async {
            use crate::calibration::CurveKind;
            let (device, _engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            device
                .borrow_mut()
                .initialize_status_history_with(Status::default(), 1.0);
            let mut cal = sample_smooth_calibration();
            cal.curve_kind = CurveKind::Stepped;
            calibration_store.insert_unsaved((device_uid, channel.clone()), cal);
            push_channel_status(&device, channel.clone(), Some(1000), 50.0);

            let observed = device.borrow().latest_status().unwrap();
            let chan = observed
                .channels
                .iter()
                .find(|c| c.name == channel)
                .expect("channel present");
            assert_eq!(chan.duty, Some(50.0));
        });
    }

    /// The backfill / clear tests need every history entry to share the same
    /// shape, which `initialize_status_history_with` provides via its zero-fill
    /// of fields whose presence matches the first status.
    fn seed_history_with_channel(
        device: &DeviceLock,
        channel: ChannelName,
        rpm: Option<u32>,
        duty: Option<f64>,
    ) {
        use crate::device::ChannelStatus;
        let mut initial = Status::default();
        initial.channels.push(ChannelStatus {
            name: channel,
            rpm,
            duty,
            ..Default::default()
        });
        device
            .borrow_mut()
            .initialize_status_history_with(initial, 1.0);
    }

    #[test]
    #[serial]
    fn backfill_history_fills_none_entries_on_smooth_calibration() {
        // The `true` result lets the caller flip `was_rpm_only` and prompt the UI
        // to reload.
        cc_fs::test_runtime(async {
            let (device, engine, calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            seed_history_with_channel(&device, channel.clone(), Some(1000), None);
            let calibration = sample_smooth_calibration();
            calibration_store
                .insert_unsaved((device_uid.clone(), channel.clone()), calibration.clone());

            let filled = engine.backfill_history_duties_from_calibration(
                &(device_uid, channel.clone()),
                &calibration,
            );
            assert!(filled, "backfill must report filling entries");

            let observed = device.borrow();
            assert!(observed.history_len() > 0, "history must be populated");
            for status in observed.history_statuses().iter() {
                let chan = status
                    .channels
                    .iter()
                    .find(|c| c.name == channel)
                    .expect("channel present in every entry");
                assert!(
                    chan.duty.is_some(),
                    "every entry's duty must be filled, got None"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn backfill_history_returns_false_for_stepped_calibration() {
        // A stepped calibration has no duty mapping, so the backfill is a no-op.
        cc_fs::test_runtime(async {
            use crate::calibration::CurveKind;
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            seed_history_with_channel(&device, channel.clone(), Some(1000), None);
            let mut calibration = sample_smooth_calibration();
            calibration.curve_kind = CurveKind::Stepped;

            let filled = engine.backfill_history_duties_from_calibration(
                &(device_uid, channel.clone()),
                &calibration,
            );
            assert!(filled.not(), "stepped calibration must not fill anything");

            let observed = device.borrow();
            for status in observed.history_statuses().iter() {
                let chan = status
                    .channels
                    .iter()
                    .find(|c| c.name == channel)
                    .expect("channel present");
                assert!(chan.duty.is_none(), "stepped backfill must leave duty=None");
            }
        });
    }

    #[test]
    #[serial]
    fn backfill_history_returns_false_when_no_none_entries() {
        // Existing duties must not be overwritten, and `false` keeps the caller
        // from setting `was_rpm_only`.
        cc_fs::test_runtime(async {
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            seed_history_with_channel(&device, channel.clone(), Some(1000), Some(60.0));
            let calibration = sample_smooth_calibration();

            let filled = engine.backfill_history_duties_from_calibration(
                &(device_uid, channel.clone()),
                &calibration,
            );
            assert!(
                filled.not(),
                "no None entries existed, backfill must report false"
            );
        });
    }

    #[test]
    #[serial]
    fn backfill_history_skips_channels_without_rpm() {
        cc_fs::test_runtime(async {
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            seed_history_with_channel(&device, channel.clone(), None, None);
            let calibration = sample_smooth_calibration();

            let filled = engine.backfill_history_duties_from_calibration(
                &(device_uid, channel.clone()),
                &calibration,
            );
            assert!(
                filled.not(),
                "with no rpm available, backfill must report false"
            );
            let observed = device.borrow();
            for status in observed.history_statuses().iter() {
                let chan = status
                    .channels
                    .iter()
                    .find(|c| c.name == channel)
                    .expect("channel present");
                assert!(chan.duty.is_none(), "duty must stay None when rpm is None");
            }
        });
    }

    #[test]
    #[serial]
    fn backfill_history_returns_false_for_missing_device() {
        // The diagnoser completion path might race with device removal, so an
        // unknown device uid must not panic.
        cc_fs::test_runtime(async {
            let (_device, engine, _calibration_store) = setup_calibrated_device();
            let calibration = sample_smooth_calibration();
            let filled = engine.backfill_history_duties_from_calibration(
                &("unknown-device".to_string(), "fan1".to_string()),
                &calibration,
            );
            assert!(filled.not(), "missing device must not fill anything");
        });
    }

    #[test]
    #[serial]
    fn clear_history_resets_duty_for_channel() {
        // Drives the calibration-delete path on an RPM-only channel so the chart
        // reverts to its pre-calibration state once the UI reloads.
        cc_fs::test_runtime(async {
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let channel = "fan1".to_string();
            seed_history_with_channel(&device, channel.clone(), Some(1000), Some(45.0));

            engine.clear_history_duties_for_channel(&(device_uid, channel.clone()));

            let observed = device.borrow();
            assert!(observed.history_len() > 0, "history must be populated");
            for status in observed.history_statuses().iter() {
                let chan = status
                    .channels
                    .iter()
                    .find(|c| c.name == channel)
                    .expect("channel present");
                assert!(chan.duty.is_none(), "clear must reset every entry to None");
            }
        });
    }

    #[test]
    #[serial]
    fn clear_history_leaves_other_channels_untouched() {
        cc_fs::test_runtime(async {
            use crate::device::ChannelStatus;
            let (device, engine, _calibration_store) = setup_calibrated_device();
            let device_uid = device.borrow().uid.clone();
            let mut initial = Status::default();
            initial.channels.push(ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1000),
                duty: Some(40.0),
                ..Default::default()
            });
            initial.channels.push(ChannelStatus {
                name: "fan2".to_string(),
                rpm: Some(1500),
                duty: Some(55.0),
                ..Default::default()
            });
            device
                .borrow_mut()
                .initialize_status_history_with(initial, 1.0);

            engine.clear_history_duties_for_channel(&(device_uid, "fan1".to_string()));

            let observed = device.borrow();
            for status in observed.history_statuses().iter() {
                let fan1 = status
                    .channels
                    .iter()
                    .find(|c| c.name == "fan1")
                    .expect("fan1 present");
                let fan2 = status
                    .channels
                    .iter()
                    .find(|c| c.name == "fan2")
                    .expect("fan2 present");
                assert!(fan1.duty.is_none(), "fan1 must be cleared");
                assert!(
                    fan2.duty.is_some(),
                    "fan2 must keep its duty (not in clear scope)"
                );
            }
        });
    }

    /// AutoHWCurve is the prerequisite for the `set_graph_profile` hardware branch.
    fn create_firmware_curve_fan(device: &DeviceLock, fan_name: &str) -> ChannelName {
        let fan_channel_name = fan_name.to_string();
        device.borrow_mut().info.channels.insert(
            fan_channel_name.clone(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    fixed_enabled: true,
                    extension: Some(crate::device::ChannelExtensionNames::AutoHWCurve),
                    ..Default::default()
                }),
            },
        );
        fan_channel_name
    }

    fn enable_hw_curve(config: &Config, device_uid: &UID, channel_name: &str) {
        use crate::setting::{CCChannelSettings, CCDeviceSettings, ChannelExtensions};
        let mut cc_settings = CCDeviceSettings::default();
        cc_settings.channel_settings.insert(
            channel_name.to_string(),
            CCChannelSettings {
                extension: Some(ChannelExtensions::AutoHWCurve {
                    auto_hw_curve_enabled: true,
                }),
                ..Default::default()
            },
        );
        config.set_cc_settings_for_device(device_uid, &cc_settings);
    }

    async fn apply_firmware_curve_profile(
        h: &MockHarness,
        points: Vec<(Temp, Duty)>,
    ) -> Vec<(Temp, Duty)> {
        let fan = create_firmware_curve_fan(&h.device, "fan1");
        let temp = create_temp(&h.device, "temp1");
        let device_uid = h.device.borrow().uid.clone();
        enable_hw_curve(&h.config, &device_uid, &fan);
        let profile_uid = create_graph_profile_with_temp_source(
            &h.config,
            points,
            TempSource {
                device_uid: device_uid.clone(),
                temp_name: temp,
            },
        );
        h.engine
            .set_profile(&device_uid, &fan, &profile_uid)
            .await
            .expect("firmware profile applies");
        let applied = h.applied_profiles.borrow();
        assert_eq!(applied.len(), 1, "exactly one curve write expected");
        applied[0].clone()
    }

    #[test]
    #[serial]
    fn firmware_curve_maps_points_through_calibration() {
        // A calibrated channel draws its curve in true-duty, which
        // the firmware cannot interpret. The hardware branch must write
        // device-duty instead, or the firmware runs the fan below its
        // calibrated floor. Expected values follow from the fixture's
        // linear curve (rpm = duty * 20, floor 100 rpm at duty 5):
        // true 10 -> 14, true 50 -> 52. The 0 and 100 endpoints are
        // preserved exactly so an off-point stays off (AMD's zero-RPM
        // detection depends on it) and full duty stays full.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            h.calibration_store.insert_unsaved(
                (device_uid, "fan1".to_string()),
                sample_smooth_calibration(),
            );

            let applied = apply_firmware_curve_profile(
                &h,
                vec![(30.0, 0), (50.0, 10), (70.0, 50), (90.0, 100)],
            )
            .await;

            assert_eq!(
                applied,
                vec![(30.0, 0), (50.0, 14), (70.0, 52), (90.0, 100)]
            );
        });
    }

    #[test]
    #[serial]
    fn firmware_curve_passes_through_when_uncalibrated() {
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let points = vec![(30.0, 20), (50.0, 40), (70.0, 100)];

            let applied = apply_firmware_curve_profile(&h, points.clone()).await;

            assert_eq!(applied, points);
        });
    }

    #[test]
    #[serial]
    fn firmware_curve_passes_through_for_stepped_calibration() {
        // A stepped channel has no forward map (duties pass
        // through in software mode too), so the firmware curve must not
        // be rewritten.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let mut stepped = sample_smooth_calibration();
            stepped.curve_kind = crate::calibration::CurveKind::Stepped;
            h.calibration_store
                .insert_unsaved((device_uid, "fan1".to_string()), stepped);
            let points = vec![(30.0, 20), (50.0, 40), (70.0, 100)];

            let applied = apply_firmware_curve_profile(&h, points.clone()).await;

            assert_eq!(applied, points);
        });
    }

    #[test]
    #[serial]
    fn firmware_curve_forgets_stale_dispatcher_state() {
        // The dispatcher's kick/sustain state describes writes the
        // daemon makes itself. Once the firmware owns the channel it is
        // stale, and the status augmenter's cache tier would otherwise
        // keep displaying the last commanded true-duty.
        use crate::calibration::{ChannelEntry, FanState};
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let key = (device_uid, "fan1".to_string());
            h.fan_state_map.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::On,
                    under_diagnosis: false,
                    commanded_true_duty: Some(42),
                },
            );
            assert_eq!(h.fan_state_map.commanded_true_duty(&key), Some(42));

            let _ = apply_firmware_curve_profile(&h, vec![(30.0, 20), (70.0, 100)]).await;

            assert!(
                h.fan_state_map.commanded_true_duty(&key).is_none(),
                "entering firmware control must drop the dispatcher state"
            );
        });
    }

    #[test]
    #[serial]
    fn a_firmware_curve_counts_as_driving_the_channel() {
        // The firmware may stop the fan, so a coasting one needs its kick afterwards.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let key = (h.device.borrow().uid.clone(), "fan1".to_string());
            assert!(h.fan_state_map.is_driven(&key).not());

            let _ = apply_firmware_curve_profile(&h, vec![(30.0, 0), (70.0, 100)]).await;

            assert!(h.fan_state_map.is_driven(&key));
        });
    }

    #[test]
    #[serial]
    fn reset_forgets_kick_in_flight() {
        // Resetting a channel mid-kick must drop the dispatcher
        // state, so the deferred walk-down and sustain writes abort
        // instead of spinning the fan up again after the reset.
        use crate::calibration::{ChannelEntry, FanState};
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let key = (device_uid.clone(), "fan1".to_string());
            h.fan_state_map.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::Kicking { sustain_target: 30 },
                    under_diagnosis: false,
                    commanded_true_duty: Some(35),
                },
            );
            assert!(h.fan_state_map.entry(&key).state.is_kicking());

            h.engine
                .set_reset(&device_uid, "fan1")
                .await
                .expect("reset applies");

            let entry = h.fan_state_map.entry(&key);
            assert_eq!(entry.state, FanState::Off);
            assert!(entry.commanded_true_duty.is_none());
        });
    }

    /// `fan1` already turns. Also returns its sustain duty for 50%, which is below its kick.
    fn setup_spinning_calibrated_fan() -> (MockHarness, Duty) {
        use crate::device::ChannelStatus;
        let h = setup_harness();
        create_controllable_fan(&h.device, "fan1");
        let status = Status {
            temps: vec![TempStatus {
                name: "temp1".to_string(),
                temp: 20.0,
            }],
            channels: vec![ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(800),
                ..Default::default()
            }],
            ..Default::default()
        };
        h.device
            .borrow_mut()
            .initialize_status_history_with(status, 1.0);
        let mut calibration = sample_smooth_calibration();
        for sample in &mut calibration.down_curve[1..] {
            // 300 RPM more than on the way up, so each speed holds at 15% less duty.
            sample.rpm = (sample.rpm + 300).min(calibration.rpm_max);
        }
        let mapped = calibration.true_to_device(50).unwrap();
        assert!(mapped.kick > mapped.sustain);
        let device_uid = h.device.borrow().uid.clone();
        h.calibration_store
            .insert_unsaved((device_uid, "fan1".to_string()), calibration);
        (h, mapped.sustain)
    }

    #[test]
    #[serial]
    fn a_profile_on_a_spinning_calibrated_fan_starts_at_its_sustain_duty() {
        cc_fs::test_runtime(async {
            let (h, sustain) = setup_spinning_calibrated_fan();
            let device_uid = h.device.borrow().uid.clone();
            let profile_uid = flat_graph_profile(&h.config, &device_uid, "temp1", 50);

            h.engine
                .set_profile(&device_uid, "fan1", &profile_uid)
                .await
                .unwrap();

            assert_eq!(tick(&h.engine, &h.set_speeds).await, vec![sustain]);
        });
    }

    #[test]
    #[serial]
    fn a_fixed_speed_on_a_spinning_calibrated_fan_starts_at_its_sustain_duty() {
        cc_fs::test_runtime(async {
            let (h, sustain) = setup_spinning_calibrated_fan();
            let device_uid = h.device.borrow().uid.clone();

            h.engine
                .set_fixed_speed(&device_uid, "fan1", 50)
                .await
                .unwrap();

            assert_eq!(*h.set_speeds.borrow(), vec![sustain]);
        });
    }

    /// A fan with a smooth calibration, whose writes wait for each other in pairs.
    struct PairedKicks {
        engine: Engine,
        device_uid: DeviceUID,
        /// Flat at 70%.
        profile_uid: ProfileUID,
        fan_state_map: Rc<crate::calibration::FanStateMap>,
        stub: Rc<StubRepo>,
    }

    fn setup_paired_kicks() -> PairedKicks {
        let device = Rc::new(RefCell::new(Device::new(
            "Test Device".to_string(),
            DeviceType::Hwmon,
            0,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        )));
        let device_uid = device.borrow().uid.clone();
        let all_devices = Rc::new(HashMap::from([(device_uid.clone(), Rc::clone(&device))]));
        let config = Rc::new(Config::init_default_config().unwrap());
        config.create_device_list(&all_devices);
        let fan = create_controllable_fan(&device, "fan1");
        let temp_source = TempSource {
            device_uid: device_uid.clone(),
            temp_name: create_temp(&device, "temp1"),
        };
        let points = vec![(0.0, 70), (100.0, 70)];
        let profile_uid = create_graph_profile_with_temp_source(&config, points, temp_source);
        let calibration_store = Rc::new(crate::calibration::CalibrationStore::empty());
        calibration_store.insert_unsaved((device_uid.clone(), fan), sample_smooth_calibration());
        let stub = Rc::new(StubRepo {
            write_meeting: Some(Rc::new(tokio::sync::Barrier::new(2))),
            ..StubRepo::new(DeviceType::Hwmon)
        });
        let repos = RepositoriesBuilder {
            hwmon: Some(Rc::clone(&stub) as Rc<dyn Repository>),
            ..Default::default()
        };
        let fan_state_map = Rc::new(crate::calibration::FanStateMap::new());
        let engine = Engine::new(
            all_devices,
            &Rc::new(repos.build()),
            config,
            calibration_store,
            Rc::clone(&fan_state_map),
            Rc::new(crate::overrides::OverridesController::empty()),
        );
        PairedKicks {
            engine,
            device_uid,
            profile_uid,
            fan_state_map,
            stub,
        }
    }

    /// A new setting that only moved the sustain of the kick before it would write nothing, and
    /// that kick would wait on for its pair.
    #[test]
    #[serial]
    fn a_setting_during_an_unanswered_kick_starts_its_own() {
        cc_fs::test_runtime(async {
            tokio::time::pause();
            for is_profile in [false, true] {
                let fan = setup_paired_kicks();
                let (engine, device_uid) = (&fan.engine, &fan.device_uid);
                let second = async {
                    if is_profile {
                        let applied = engine.set_profile(device_uid, "fan1", &fan.profile_uid);
                        applied.await.unwrap();
                        tick(engine, &RefCell::default()).await;
                    } else {
                        let applied = engine.set_fixed_speed(device_uid, "fan1", 70);
                        applied.await.unwrap();
                    }
                };

                let first = engine.set_fixed_speed(device_uid, "fan1", 50);
                let both = async { futures_util::join!(first, second) };
                let answered = crate::rt::timeout(std::time::Duration::from_secs(60), both).await;

                assert!(answered.is_ok(), "profile: {is_profile}");
                assert_eq!(fan.stub.written.get(), 2);
                let entry = fan
                    .fan_state_map
                    .entry(&(device_uid.clone(), "fan1".to_string()));
                let sustain = sample_smooth_calibration()
                    .true_to_device(70)
                    .unwrap()
                    .sustain;
                assert_eq!(entry.state.sustain_target(), Some(sustain));
                assert_eq!(entry.commanded_true_duty, Some(70));
            }
        });
    }

    #[test]
    #[serial]
    fn a_failed_takeover_lets_an_unanswered_kick_settle() {
        use crate::calibration::FanState;
        cc_fs::test_runtime(async {
            tokio::time::pause();
            for is_profile in [false, true] {
                let fan = setup_paired_kicks();
                let (engine, device_uid) = (&fan.engine, &fan.device_uid);
                let key = (device_uid.clone(), "fan1".to_string());
                let failed_change = async {
                    let state = fan.fan_state_map.entry(&key).state;
                    assert!(matches!(state, FanState::KickQueued { .. }), "{state:?}");
                    fan.stub.failing_manual_controls.set(true);
                    let changed = if is_profile {
                        let applied = engine.set_profile(device_uid, "fan1", &fan.profile_uid);
                        applied.await
                    } else {
                        engine.set_fixed_speed(device_uid, "fan1", 70).await
                    };
                    assert!(changed.is_err());
                    let write_meeting = fan.stub.write_meeting.as_ref().unwrap();
                    let answer_writes = async {
                        loop {
                            write_meeting.wait().await;
                        }
                    };
                    // Virtual time, long past the kick window and the walk-down.
                    let ten_minutes = std::time::Duration::from_secs(600);
                    let _: Result<(), _> = crate::rt::timeout(ten_minutes, answer_writes).await;
                };

                let kick = engine.set_fixed_speed(device_uid, "fan1", 50);
                let (kicked, ()) = futures_util::join!(kick, failed_change);

                kicked.unwrap();
                let calibration = sample_smooth_calibration();
                let sustain = calibration.true_to_device(50).unwrap().sustain;
                assert_eq!(fan.stub.last_duty.get(), Some(sustain));
                let entry = fan.fan_state_map.entry(&key);
                assert_eq!(entry.state, FanState::On, "profile: {is_profile}");
                assert_eq!(entry.commanded_true_duty, Some(50));
            }
        });
    }

    #[test]
    #[serial]
    fn failed_reset_forgets_kick_and_writes_no_duty() {
        // A reset can fail after its effect landed, with the
        // firmware already owning the fan, so a failed reset must not
        // write a duty that pulls the channel back into manual.
        use crate::calibration::{ChannelEntry, FanState};
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let key = (device_uid.clone(), "fan1".to_string());
            h.fan_state_map.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::Kicking { sustain_target: 30 },
                    under_diagnosis: false,
                    commanded_true_duty: Some(35),
                },
            );
            assert!(h.fan_state_map.entry(&key).state.is_kicking());
            assert!(h.set_speeds.borrow().is_empty());
            h.reset_should_fail.set(true);

            let reset = h.engine.set_reset(&device_uid, "fan1").await;

            assert!(reset.is_err());
            assert!(h.set_speeds.borrow().is_empty());
            assert_eq!(h.fan_state_map.entry(&key), ChannelEntry::default_off());
        });
    }

    #[test]
    #[serial]
    fn device_refusals_are_external_errors() {
        // A write the device or its driver refuses answers 502, not 500, and keeps the
        // driver's message.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            h.should_fail.set(true);
            h.reset_should_fail.set(true);

            let fixed = h.engine.set_fixed_speed(&device_uid, "fan1", 50).await;
            let reset = h.engine.set_reset(&device_uid, "fan1").await;

            for (result, driver_msg) in [
                (fixed, "Simulated failure to apply speed"),
                (reset, "Simulated failure to reset"),
            ] {
                let err = result.unwrap_err();
                assert!(matches!(
                    CCError::from(err),
                    CCError::ExternalError { msg } if msg == driver_msg
                ));
            }
        });
    }

    #[test]
    #[serial]
    fn no_change_takes_a_fan_from_a_sweep() {
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            for change in ["Fixed", "Graph", "Hardware curve", "Reset", "Delete"] {
                let h = setup_harness();
                let device_uid = h.device.borrow().uid.clone();
                let fan = create_firmware_curve_fan(&h.device, "fan2");
                push_channel_status(&h.device, fan.clone(), Some(800), 40.0);
                if change == "Hardware curve" {
                    enable_hw_curve(&h.config, &device_uid, &fan);
                }
                let temp_source = TempSource {
                    device_uid: device_uid.clone(),
                    temp_name: create_temp(&h.device, "temp1"),
                };
                let points = vec![(30.0, 20), (70.0, 100)];
                let profile_uid =
                    create_graph_profile_with_temp_source(&h.config, points, temp_source);
                save_fixed_speed(&h, &fan, 60);
                let key = (device_uid.clone(), fan.clone());
                let snapshot = h.engine.snapshot_channel(&device_uid, &fan);
                h.fan_state_map.begin_diagnosis(key.clone());

                let changed = match change {
                    "Fixed" => h.engine.set_fixed_speed(&device_uid, &fan, 30).await,
                    "Reset" => h.engine.set_reset(&device_uid, &fan).await,
                    "Delete" => h.engine.delete_calibration(&key).await.map(|_| ()),
                    _ => h.engine.set_profile(&device_uid, &fan, &profile_uid).await,
                };

                assert!(changed.is_ok(), "{change}: {changed:?}");
                assert!(h.fan_state_map.is_under_diagnosis(&key), "{change}");
                assert_eq!(h.handover_count.get(), 0, "{change}");
                assert!(h.set_speeds.borrow().is_empty(), "{change}");
                assert!(h.applied_profiles.borrow().is_empty(), "{change}");

                h.fan_state_map.set_under_diagnosis(key, false);
                h.engine.restore_setting(&snapshot).await.unwrap();
                assert_eq!(h.handover_count.get(), 1, "{change}");
            }
        });
    }

    #[test]
    #[serial]
    fn reset_keeps_a_sweep_under_diagnosis() {
        // A reset arriving mid-sweep must not clear the sweep's
        // flag, or later applies would write over its raw duties.
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            let key = (device_uid.clone(), "fan1".to_string());
            h.fan_state_map.begin_diagnosis(key.clone());
            assert!(h.fan_state_map.is_under_diagnosis(&key));

            h.engine
                .set_reset(&device_uid, "fan1")
                .await
                .expect("reset applies");

            assert!(h.fan_state_map.is_under_diagnosis(&key));
            assert_eq!(
                h.fan_state_map.entry(&key).state,
                crate::calibration::FanState::Off
            );
        });
    }

    #[test]
    #[serial]
    fn duty_floor_comes_from_channel_info_and_repository() {
        // The sweep's floor is the stricter of what the channel
        // reports (a liquidctl pump header's min_duty, say) and what the
        // repository clamps behind the daemon's back (an RDNA3 card's
        // PMFW speed range).
        use crate::calibration::DiagnosisHost;
        cc_fs::test_runtime(async {
            let h = setup_harness();
            let device_uid = h.device.borrow().uid.clone();
            create_controllable_fan(&h.device, "fan1");
            h.device.borrow_mut().info.channels.insert(
                "pump".to_string(),
                ChannelInfo {
                    label: None,
                    kind: ChannelKind::Speed(SpeedOptions {
                        min_duty: 20,
                        fixed_enabled: true,
                        ..Default::default()
                    }),
                },
            );

            assert_eq!(h.engine.duty_floor(&device_uid, "fan1"), 0);
            assert_eq!(h.engine.duty_floor(&device_uid, "pump"), 20);
            assert_eq!(h.engine.duty_floor(&device_uid, "nope"), 0);
            assert_eq!(
                h.engine.duty_floor(&"no-such-device".to_string(), "fan1"),
                0
            );
        });
    }
}

#[cfg(test)]
mod lcd_shutdown_tests {
    use crate::cc_fs;
    use crate::config::Config;
    use crate::device::{
        ChannelInfo, ChannelKind, Device, DeviceInfo, DeviceType, DeviceUID, LcdInfo, UID,
    };
    use crate::engine::main::Engine;
    use crate::paths;
    use crate::repositories::repository::{
        DeviceList, DeviceLock, RepositoriesBuilder, Repository,
    };
    use crate::setting::{LcdModeKind, LcdSettings, Setting, SettingKind};
    use anyhow::Result;
    use async_trait::async_trait;

    use serial_test::serial;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    const LCD_CHANNEL: &str = "lcd";

    struct LcdRecorder {
        applied: Rc<RefCell<Vec<LcdSettings>>>,
    }

    #[async_trait(?Send)]
    impl Repository for LcdRecorder {
        fn device_type(&self) -> DeviceType {
            DeviceType::Liquidctl
        }
        async fn initialize_devices(&mut self) -> Result<()> {
            Ok(())
        }
        async fn devices(&self) -> DeviceList {
            Vec::new()
        }
        async fn preload_statuses(self: Rc<Self>) {}
        fn update_statuses(&self, _timestamp: chrono::DateTime<chrono::Local>) -> Result<()> {
            Ok(())
        }
        async fn shutdown(&self) -> Result<()> {
            Ok(())
        }
        async fn apply_setting_reset(&self, _d: &UID, _c: &str) -> Result<()> {
            Ok(())
        }
        async fn apply_setting_manual_control(&self, _d: &UID, _c: &str) -> Result<()> {
            Ok(())
        }
        async fn apply_setting_speed_fixed(&self, _d: &UID, _c: &str, _s: u8) -> Result<()> {
            Ok(())
        }
        async fn apply_setting_speed_profile(
            &self,
            _d: &UID,
            _c: &str,
            _t: &crate::setting::TempSource,
            _p: &[(f64, u8)],
        ) -> Result<()> {
            Ok(())
        }
        async fn apply_setting_lighting(
            &self,
            _d: &UID,
            _c: &str,
            _l: &crate::setting::LightingSettings,
        ) -> Result<()> {
            Ok(())
        }
        async fn apply_setting_lcd(&self, _d: &UID, _c: &str, lcd: &LcdSettings) -> Result<()> {
            self.applied.borrow_mut().push(lcd.clone());
            Ok(())
        }
        async fn apply_setting_pwm_mode(&self, _d: &UID, _c: &str, _m: u8) -> Result<()> {
            Ok(())
        }
        async fn reinitialize_devices(&self) {}
    }

    fn setup_lcd_engine() -> (Engine, Rc<Config>, DeviceUID, Rc<RefCell<Vec<LcdSettings>>>) {
        setup_lcd_engine_on(Config::init_default_config().unwrap())
    }

    fn setup_lcd_engine_on(
        config: Config,
    ) -> (Engine, Rc<Config>, DeviceUID, Rc<RefCell<Vec<LcdSettings>>>) {
        let applied = Rc::new(RefCell::new(Vec::new()));
        let repos = RepositoriesBuilder {
            liquidctl: Some(Rc::new(LcdRecorder {
                applied: Rc::clone(&applied),
            })),
            ..Default::default()
        }
        .build();

        let mut info = DeviceInfo::default();
        info.channels.insert(
            LCD_CHANNEL.to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Lcd {
                    modes: Vec::new(),
                    info: Some(LcdInfo {
                        screen_width: 320,
                        screen_height: 320,
                        max_image_size_bytes: 10_000_000,
                        gif_supported: true,
                    }),
                },
            },
        );
        let device = Rc::new(RefCell::new(Device::new(
            "Test LCD Device".to_string(),
            DeviceType::Liquidctl,
            0,
            None,
            info,
            None,
            1.0,
        )));
        let device_uid = device.borrow().uid.clone();
        let mut devices: HashMap<DeviceUID, DeviceLock> = HashMap::new();
        devices.insert(device_uid.clone(), device);

        let all_devices = Rc::new(devices);
        let config = Rc::new(config);
        config.create_device_list(&all_devices);
        let engine = Engine::new(
            all_devices,
            &Rc::new(repos),
            Rc::clone(&config),
            Rc::new(crate::calibration::CalibrationStore::empty()),
            Rc::new(crate::calibration::FanStateMap::new()),
            Rc::new(crate::overrides::OverridesController::empty()),
        );
        (engine, config, device_uid, applied)
    }

    fn lcd_setting(mode: LcdModeKind) -> Setting {
        Setting {
            channel_name: LCD_CHANNEL.to_string(),
            kind: SettingKind::Lcd {
                lcd: LcdSettings {
                    brightness: None,
                    orientation: None,
                    mode,
                },
            },
        }
    }

    /// The stock image here is the baseline the bug report expects to hold after a removal.
    #[test]
    #[serial]
    fn temp_mode_without_a_shutdown_setting_gets_the_stock_image() {
        cc_fs::test_runtime(async {
            let (engine, config, device_uid, applied) = setup_lcd_engine();
            config.set_device_setting(
                &device_uid,
                &lcd_setting(LcdModeKind::Temp { temp_source: None }),
            );

            engine.apply_lcd_shutdown_images().await;

            assert_eq!(applied.borrow().len(), 1, "the stock image must be applied");
        });
    }

    /// A single shared name let the second upload overwrite the first screen's picture,
    /// and both settings then named that file.
    #[test]
    #[serial]
    fn each_channel_gets_its_own_live_image_file() {
        cc_fs::test_runtime(async {
            let (engine, _config, device_uid, _applied) = setup_lcd_engine();
            let first = engine
                .save_lcd_image(
                    &device_uid,
                    "lcd1",
                    &mime::IMAGE_PNG,
                    b"screen-one".to_vec(),
                )
                .await
                .unwrap();
            let second = engine
                .save_lcd_image(
                    &device_uid,
                    "lcd2",
                    &mime::IMAGE_PNG,
                    b"screen-two".to_vec(),
                )
                .await
                .unwrap();

            assert_ne!(first, second, "each channel needs its own file");
            let kept = cc_fs::read_image(std::path::Path::new(&first))
                .await
                .unwrap();
            assert_eq!(
                kept, b"screen-one",
                "the second screen's upload must not overwrite the first"
            );
        });
    }

    /// The retrieved content type is read back off the path. The old check matched one
    /// fixed filename, which a per-channel path never is.
    #[test]
    #[serial]
    fn a_gif_keeps_its_extension_on_a_per_channel_path() {
        cc_fs::test_runtime(async {
            let (engine, _config, device_uid, _applied) = setup_lcd_engine();
            let path = engine
                .save_lcd_image(&device_uid, LCD_CHANNEL, &mime::IMAGE_GIF, b"gif".to_vec())
                .await
                .unwrap();

            assert!(path.ends_with(".gif"), "a gif must stay a gif: {path}");
        });
    }

    /// The screen shows a daemon-drawn mode, which otherwise gets the stock image at
    /// shutdown.
    #[test]
    #[serial]
    fn safe_mode_applies_no_lcd_shutdown_image() {
        use crate::config_health::{ConfigHealth, FileClass, FileProblem};
        cc_fs::test_runtime(async {
            let health = ConfigHealth::new(vec![FileProblem {
                name: "modes.json".to_string(),
                path: paths::config_dir().join("unused-modes.json"),
                class: FileClass::Control,
                error: "broken".to_string(),
            }]);
            let config = Config::init_default_config().unwrap().with_health(health);
            let (engine, config, device_uid, applied) = setup_lcd_engine_on(config);
            config.set_device_setting(
                &device_uid,
                &lcd_setting(LcdModeKind::Temp { temp_source: None }),
            );

            engine.apply_lcd_shutdown_images().await;

            assert!(applied.borrow().is_empty());
        });
    }

    #[test]
    #[serial]
    fn a_hand_removed_shutdown_image_drops_its_setting_and_uses_the_stock_image() {
        cc_fs::test_runtime(async {
            let (engine, config, device_uid, applied) = setup_lcd_engine();
            config.set_device_setting(
                &device_uid,
                &lcd_setting(LcdModeKind::Temp { temp_source: None }),
            );
            let user_image = paths::config_dir().join("lcd_shutdown/gone.png");
            config.set_lcd_shutdown_setting(
                &device_uid,
                LCD_CHANNEL,
                &LcdSettings {
                    brightness: None,
                    orientation: None,
                    mode: LcdModeKind::Image {
                        image_file_processed: Some(user_image.to_str().unwrap().to_string()),
                    },
                },
            );
            // The file was never written: this is the hand-deleted state.
            assert_eq!(config.get_all_lcd_shutdown_settings().unwrap().len(), 1);

            engine.apply_lcd_shutdown_images().await;

            assert!(
                config.get_all_lcd_shutdown_settings().unwrap().is_empty(),
                "the stale shutdown setting must be dropped from the config"
            );
            assert_eq!(
                applied.borrow().len(),
                1,
                "the stock image must stand in for the missing one"
            );
        });
    }

    /// A shutdown image that is still on disk must keep its setting, or the pruning would
    /// eat working configurations.
    #[test]
    #[serial]
    fn a_present_shutdown_image_is_applied_and_kept() {
        cc_fs::test_runtime(async {
            let (engine, config, device_uid, applied) = setup_lcd_engine();
            config.set_device_setting(
                &device_uid,
                &lcd_setting(LcdModeKind::Temp { temp_source: None }),
            );
            let user_image = paths::config_dir().join("lcd_shutdown/present.png");
            cc_fs::create_dir_all(&paths::config_dir().join("lcd_shutdown"))
                .await
                .unwrap();
            cc_fs::write(&user_image, b"not-a-real-png".to_vec())
                .await
                .unwrap();
            config.set_lcd_shutdown_setting(
                &device_uid,
                LCD_CHANNEL,
                &LcdSettings {
                    brightness: None,
                    orientation: None,
                    mode: LcdModeKind::Image {
                        image_file_processed: Some(user_image.to_str().unwrap().to_string()),
                    },
                },
            );

            engine.apply_lcd_shutdown_images().await;

            assert_eq!(
                config.get_all_lcd_shutdown_settings().unwrap().len(),
                1,
                "a working shutdown setting must survive"
            );
            assert_eq!(
                applied.borrow().len(),
                1,
                "the user's image must be applied"
            );
        });
    }

    /// A user's own picture that is still on disk is theirs to keep, so widening the
    /// fallback must not paint the stock image over a working screen.
    #[test]
    #[serial]
    fn a_present_user_image_is_left_alone() {
        cc_fs::test_runtime(async {
            let (engine, config, device_uid, applied) = setup_lcd_engine();
            let picture = paths::config_dir().join("lcd_images/mine.png");
            cc_fs::create_dir_all(&paths::config_dir().join("lcd_images"))
                .await
                .unwrap();
            cc_fs::write(&picture, b"not-a-real-png".to_vec())
                .await
                .unwrap();
            config.set_device_setting(
                &device_uid,
                &lcd_setting(LcdModeKind::Image {
                    image_file_processed: Some(picture.to_str().unwrap().to_string()),
                }),
            );

            engine.apply_lcd_shutdown_images().await;

            assert!(
                applied.borrow().is_empty(),
                "a screen showing an existing image must be left as the user set it"
            );
        });
    }

    /// None and Liquid mean the device drives its own screen, so the engine must keep its
    /// hands off regardless of the Image widening.
    #[test]
    #[serial]
    fn device_driven_modes_are_left_alone() {
        cc_fs::test_runtime(async {
            for mode in [LcdModeKind::None, LcdModeKind::Liquid] {
                let (engine, config, device_uid, applied) = setup_lcd_engine();
                config.set_device_setting(&device_uid, &lcd_setting(mode));

                engine.apply_lcd_shutdown_images().await;

                assert!(
                    applied.borrow().is_empty(),
                    "a device-driven screen must not get the stock image"
                );
            }
        });
    }

    /// The reported bug: an externally driven screen (coolerdash and friends) has its
    /// current setting rewritten to the shutdown image when that image is applied. After the
    /// user removes the shutdown image, the stock embedded image must still take over.
    #[test]
    #[serial]
    fn stock_image_returns_after_removing_an_applied_shutdown_image() {
        cc_fs::test_runtime(async {
            let (engine, config, device_uid, applied) = setup_lcd_engine();
            // An external service owns the screen: its image lives outside the config dir.
            config.set_device_setting(
                &device_uid,
                &lcd_setting(LcdModeKind::Image {
                    image_file_processed: Some("/run/coolerdash/live.png".to_string()),
                }),
            );
            let user_image = paths::config_dir().join("lcd_shutdown/user.png");
            cc_fs::create_dir_all(&paths::config_dir().join("lcd_shutdown"))
                .await
                .unwrap();
            cc_fs::write(&user_image, b"not-a-real-png".to_vec())
                .await
                .unwrap();
            let shutdown = LcdSettings {
                brightness: None,
                orientation: None,
                mode: LcdModeKind::Image {
                    image_file_processed: Some(user_image.to_str().unwrap().to_string()),
                },
            };
            config.set_lcd_shutdown_setting(&device_uid, LCD_CHANNEL, &shutdown);

            // First shutdown: the user's image is applied, and because the screen was
            // externally driven the engine persists it as the current setting.
            engine.apply_lcd_shutdown_images().await;
            assert_eq!(
                applied.borrow().len(),
                1,
                "the user's image must be applied"
            );

            cc_fs::remove_file(&user_image).await.unwrap();
            config.remove_lcd_shutdown_setting(&device_uid, LCD_CHANNEL);
            applied.borrow_mut().clear();

            engine.apply_lcd_shutdown_images().await;

            assert_eq!(
                applied.borrow().len(),
                1,
                "the stock embedded shutdown image must be applied once the user's is removed"
            );
        });
    }
}
