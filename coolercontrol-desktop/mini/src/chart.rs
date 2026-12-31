// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Where everything in a time chart goes, by the rules of the web UI's chart (`TimeChart.vue`,
//! `chartScales.ts` and the uPlot library behind them). Positions run from 0 to 1, from the plot's
//! left and top.

use crate::bridge::ffi::{Axis, Chart, Curve, Hover, HoverRow, Tick};
use crate::catalog::{Catalog, LineId};
use crate::format::{group_digits, Texts};
use crate::history::History;
use chrono::{DateTime, Local, Offset, TimeZone};
use coolercontrol_client::ui_settings::{Dashboard, DataType, UiSettings};
use std::ops::Not;

/// uPlot's smallest gap between the ticks of a vertical axis, in pixels.
const TICK_SPACE: f64 = 30.0;
const TIME_STEPS: [f64; 4] = [15.0, 60.0, 300.0, 900.0];
/// The page's space between two times, in its base font size.
const TIME_TICK_REMS: f64 = 6.25;
/// More decades than any reading spans.
const STEP_DECADES_MAX: i32 = 12;
const UNIT_TICKS_MAX: f64 = 10.0;
/// How much of the plot's height around the pointer counts as pointed at.
const HOVER_BAND: f64 = 0.04;
/// Far below a pixel. Without it, rounding puts a line at 100% just above the plot's top.
const ROUNDING: f64 = 1e-9;
/// How many plot heights a curve may leave the plot by. A line there looks vertical, and a broken
/// sensor's reading no longer gives lengths that are too large to compute with.
const OFF_SCALE_MAX: f64 = 1000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scale {
    Percent,
    Frequency,
    Watts,
}

impl Scale {
    fn of(kind: DataType) -> Self {
        match kind {
            DataType::Rpm | DataType::Freq => Self::Frequency,
            DataType::Watts => Self::Watts,
            _ => Self::Percent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Range {
    min: f64,
    max: f64,
}

impl Range {
    fn position(self, value: f64) -> f64 {
        (value - self.min) / (self.max - self.min)
    }
}

/// A dashboard's readings on their scales. What is left to add is the size of the plot.
pub struct TimeChart<'a> {
    pub history: &'a History,
    pub catalog: &'a Catalog,
    pub dashboard: &'a Dashboard,
    pub ui: &'a UiSettings,
    pub texts: &'a Texts,
}

impl TimeChart<'_> {
    /// `height` is the plot's, in pixels.
    pub fn draw(&self, height: f64) -> Chart {
        let time_range = self.time_range();
        let ranges = self.ranges();
        let curves = self
            .history
            .lines()
            .iter()
            .filter_map(|line| {
                let range = ranges(Scale::of(line.id.kind))?;
                let mut points: Vec<f64> = Vec::with_capacity(line.values.len() * 2);
                for (time, value) in self.history.times().iter().zip(&line.values) {
                    if value.is_nan().not() {
                        let value = self.scaled(line.id.kind, f64::from(*value));
                        let position = range.position(value).clamp(-OFF_SCALE_MAX, OFF_SCALE_MAX);
                        push_point(&mut points, time_range.position(*time), 1.0 - position);
                    }
                }
                Some(Curve {
                    color: self.catalog.color(&line.id).argb(),
                    dash: dash(&line.id).to_vec(),
                    points,
                })
            })
            .collect();
        Chart {
            curves,
            percent: self.axis(Scale::Percent, ranges(Scale::Percent), height),
            frequency: self.axis(Scale::Frequency, ranges(Scale::Frequency), height),
            watts: self.axis(Scale::Watts, ranges(Scale::Watts), height),
        }
    }

    /// The times along the bottom, for a plot this many pixels wide.
    pub fn time_ticks(&self, width: f64, rem: f64) -> Vec<Tick> {
        time_ticks(&Local, self.time_range(), width, rem, self.ui.time24)
    }

    /// What is near this point, or everything at its time.
    pub fn hover(&self, x: f64, y: f64, all: bool) -> Hover {
        let range = self.time_range();
        let time = range.min + x * (range.max - range.min);
        let times = self.history.times();
        let distance = |index: &usize| (times[*index] - time).abs();
        let Some(index) = (0..times.len()).min_by(|a, b| distance(a).total_cmp(&distance(b)))
        else {
            return Hover::default();
        };
        let ranges = self.ranges();
        // The lower end of the target. It stays inside the plot, so the lines at its edges can be
        // reached.
        let target = (1.0 - y - HOVER_BAND / 2.0).clamp(0.0, 1.0 - HOVER_BAND);
        let reach = target - ROUNDING..target + HOVER_BAND + ROUNDING;
        let rows = self
            .history
            .lines()
            .iter()
            .filter_map(|line| {
                let value = f64::from(line.values[index]);
                let position =
                    ranges(Scale::of(line.id.kind))?.position(self.scaled(line.id.kind, value));
                let near = reach.contains(&position);
                (value.is_nan().not() && (all || near)).then(|| HoverRow {
                    color: self.catalog.color(&line.id).argb(),
                    label: self.catalog.label(&line.id),
                    value: self.texts.reading(
                        line.id.kind,
                        value,
                        self.ui.frequency_precision,
                        self.catalog.unit(&line.id),
                    ),
                })
            })
            .collect();
        // One between each two readings.
        let intervals = u32::try_from(times.len() - 1).unwrap_or(u32::MAX).max(1);
        Hover {
            column: range.position(times[index]),
            column_width: 1.0 / f64::from(intervals),
            target_top: 1.0 - target - HOVER_BAND,
            target_height: HOVER_BAND,
            rows,
        }
    }

    /// The page can show rpm and MHz in thousands.
    fn scaled(&self, kind: DataType, value: f64) -> f64 {
        match Scale::of(kind) {
            Scale::Frequency => value / self.ui.frequency_precision,
            _ => value,
        }
    }

    fn time_range(&self) -> Range {
        let times = self.history.times();
        let min = times.front().copied().unwrap_or(0.0);
        let max = times.back().copied().unwrap_or(0.0);
        Range {
            min,
            // A single reading has no span to divide by.
            max: if max > min { max } else { min + 1.0 },
        }
    }

    /// Every scale's range, found up front: an automatic one goes through every reading.
    fn ranges(&self) -> impl Fn(Scale) -> Option<Range> + use<> {
        let [percent, frequency, watts] =
            [Scale::Percent, Scale::Frequency, Scale::Watts].map(|scale| self.range(scale));
        move |scale| match scale {
            Scale::Percent => percent,
            Scale::Frequency => frequency,
            Scale::Watts => watts,
        }
    }

    /// None when no line is on this scale.
    fn range(&self, scale: Scale) -> Option<Range> {
        let mut lines = self
            .history
            .lines()
            .iter()
            .filter(|line| Scale::of(line.id.kind) == scale)
            .peekable();
        lines.peek()?;
        let dashboard = self.dashboard;
        let precision = self.ui.frequency_precision;
        let (auto, min, max) = match scale {
            Scale::Percent => (
                dashboard.auto_scale_degree,
                dashboard.degree_min,
                dashboard.degree_max,
            ),
            Scale::Frequency => (
                dashboard.auto_scale_frequency,
                dashboard.frequency_min / precision,
                dashboard.frequency_max / precision,
            ),
            Scale::Watts => (
                dashboard.auto_scale_watts,
                dashboard.watts_min,
                dashboard.watts_max,
            ),
        };
        if auto.not() && max > min {
            return Some(Range { min, max });
        }
        let highest = lines
            .flat_map(|line| {
                line.values
                    .iter()
                    .filter(|value| value.is_nan().not())
                    .map(|value| self.scaled(line.id.kind, f64::from(*value)))
            })
            .fold(0.0, f64::max);
        let empty_max = if scale == Scale::Frequency {
            90.5
        } else {
            10.5
        };
        Some(auto_range(if highest > 0.0 { highest } else { empty_max }))
    }

    fn axis(&self, scale: Scale, range: Option<Range>, height: f64) -> Axis {
        let Some(range) = range else {
            return Axis::default();
        };
        let precision = self.ui.frequency_precision;
        let unit = match scale {
            Scale::Frequency => self.shared_unit(),
            _ => None,
        };
        let steps = match scale {
            Scale::Percent => tick_steps(10.0, range.max),
            Scale::Frequency => match &unit {
                Some(_) => unit_steps(range.max * precision)
                    .into_iter()
                    .map(|step| step / precision)
                    .collect(),
                None if precision > 1.0 => krpm_steps(range.max),
                None => rpm_steps(range.max),
            },
            Scale::Watts => watts_steps(range.max),
        };
        let label = |value: f64, step: f64| match (scale, &unit) {
            (Scale::Frequency, Some(_)) => group_digits(&format!("{:.0}", value * precision)),
            (Scale::Frequency, None) if precision > 1.0 => group_digits(&format!("{value:.1}")),
            (Scale::Frequency, None) => group_digits(&format!("{value:.0}")),
            _ if step.fract() == 0.0 => format!("{value:.0}"),
            _ => format!("{value:.1}"),
        };
        Axis {
            shown: true,
            title: match (scale, unit.clone()) {
                (Scale::Percent, _) => self.texts.percent_axis(),
                (Scale::Frequency, Some(unit)) => unit,
                (Scale::Frequency, None) if precision > 1.0 => self.texts.krpm_axis.clone(),
                (Scale::Frequency, None) => self.texts.rpm_axis.clone(),
                (Scale::Watts, _) => self.texts.watts_axis.clone(),
            },
            ticks: ticks(range, height, &steps)
                .into_iter()
                .map(|(value, step)| Tick {
                    at: 1.0 - range.position(value),
                    label: label(value, step),
                })
                .collect(),
        }
    }

    /// The unit every rpm and MHz line agrees on, when that is neither rpm nor MHz.
    fn shared_unit(&self) -> Option<String> {
        let mut units = self
            .history
            .lines()
            .iter()
            .filter(|line| Scale::of(line.id.kind) == Scale::Frequency)
            .map(|line| self.catalog.unit(&line.id));
        let first = units.next()??;
        units
            .all(|unit| unit == Some(first))
            .then(|| first.to_owned())
    }
}

/// Adds a point to a curve. A flat stretch keeps only its two ends: many readings repeat, and
/// drawing costs by the piece.
fn push_point(points: &mut Vec<f64>, x: f64, y: f64) {
    // Copied values are compared, so equal readings are equal to the last bit.
    #[allow(clippy::float_cmp)]
    if let [.., y1, x2, y2] = points.as_mut_slice()
        && *y1 == y
        && *y2 == y
    {
        *x2 = x;
        return;
    }
    points.extend([x, y]);
}

/// Dash and gap lengths in pixels, by kind of data. A pump's lines other than its speed are dashed
/// like a load.
fn dash(line: &LineId) -> &'static [f64] {
    const LOAD: &[f64] = &[6.0, 3.0];
    let is_pump = line.channel.to_lowercase().contains("pump");
    match line.kind {
        DataType::Rpm | DataType::Freq => &[1.0, 1.0],
        _ if is_pump => LOAD,
        DataType::Load => LOAD,
        DataType::Duty => &[10.0, 3.0, 2.0, 3.0],
        DataType::Watts => &[6.0, 3.0, 2.0, 6.0],
        DataType::Temp | DataType::Unknown => &[],
    }
}

/// uPlot's `rangeNum(0, highest, 0.1, true)`: a tenth of headroom, rounded up to a tenth of the
/// highest value's power of ten.
fn auto_range(highest: f64) -> Range {
    let unit = 10_f64.powf(highest.log10().floor()) / 10.0;
    let steps = highest * 1.1 / unit;
    // Floating point can leave 1100 as 1100.0000000000002, which must not add a step.
    Range {
        min: 0.0,
        max: (steps - 1e-9).ceil() * unit,
    }
}

fn steps_of(base: f64) -> Vec<f64> {
    [1.0, 2.0, 2.5, 5.0, 10.0]
        .map(|factor| base * factor)
        .to_vec()
}

/// 1, 2, 2.5 and 5 times the base, for as many decades as the scale needs.
fn tick_steps(base: f64, scale_max: f64) -> Vec<f64> {
    let mut steps = Vec::new();
    for decade in 0..STEP_DECADES_MAX {
        let unit = base * 10_f64.powi(decade);
        steps.extend([1.0, 2.0, 2.5, 5.0].map(|factor| unit * factor));
        if unit * 10.0 > scale_max {
            break;
        }
    }
    steps.extend(steps.last().map(|last| last * 2.0));
    steps
}

/// Whole steps that leave about ten ticks, for units of any size.
fn unit_steps(scale_max: f64) -> Vec<f64> {
    tick_steps(1.0, scale_max)
        .into_iter()
        .filter(|step| step.fract() == 0.0 && step * UNIT_TICKS_MAX >= scale_max)
        .collect()
}

fn rpm_steps(scale_max: f64) -> Vec<f64> {
    match scale_max {
        max if max > 7000.0 => tick_steps(1000.0, max),
        max if max > 3000.0 => steps_of(500.0),
        max if max > 1300.0 => steps_of(200.0),
        max if max > 700.0 => steps_of(100.0),
        _ => steps_of(50.0),
    }
}

fn krpm_steps(scale_max: f64) -> Vec<f64> {
    match scale_max {
        max if max > 2.0 => tick_steps(1.0, max),
        max if max > 1.0 => steps_of(0.5),
        _ => steps_of(0.2),
    }
}

fn watts_steps(scale_max: f64) -> Vec<f64> {
    const STEPS: [(f64, f64); 11] = [
        (7000.0, 1000.0),
        (3000.0, 500.0),
        (1200.0, 200.0),
        (500.0, 100.0),
        (180.0, 50.0),
        (120.0, 20.0),
        (50.0, 10.0),
        (23.0, 5.0),
        (13.0, 2.0),
        (7.0, 1.0),
        (1.0, 0.5),
    ];
    let step = STEPS
        .iter()
        .find(|(above, _)| scale_max > *above)
        .map_or(0.1, |(_, step)| *step);
    steps_of(step)
}

/// Each tick with its step: the first of `steps` whose ticks have room.
fn ticks(range: Range, height: f64, steps: &[f64]) -> Vec<(f64, f64)> {
    let span = range.max - range.min;
    let fits = |step: &&f64| height * **step / span >= TICK_SPACE;
    let Some(step) = steps.iter().find(fits).copied() else {
        return Vec::new();
    };
    multiples(range, step, 0.0)
        .map(|value| (value, step))
        .collect()
}

/// The multiples of `step`, moved by `offset`, inside the range.
fn multiples(range: Range, step: f64, offset: f64) -> impl Iterator<Item = f64> {
    let first = ((range.min + offset) / step).ceil();
    (0_u32..)
        .map(move |index| (first + f64::from(index)) * step - offset)
        .take_while(move |value| *value <= range.max + step * 1e-9)
}

fn time_ticks<Z: TimeZone>(zone: &Z, range: Range, width: f64, rem: f64, time24: bool) -> Vec<Tick>
where
    Z::Offset: std::fmt::Display,
{
    let span = range.max - range.min;
    let Some(step) = TIME_STEPS
        .into_iter()
        .find(|step| width * step / span >= rem * TIME_TICK_REMS)
    else {
        return Vec::new();
    };
    let format = match (time24, step < 60.0) {
        (true, true) => "%H:%M:%S",
        (true, false) => "%H:%M",
        (false, true) => "%-I:%M:%S",
        (false, false) => "%-I:%M",
    };
    #[allow(clippy::cast_possible_truncation)]
    let local = |time: f64| {
        DateTime::from_timestamp(time.round() as i64, 0).map(|time| time.with_timezone(zone))
    };
    // Some time zones are a quarter of an hour off, which 15 minute ticks would show.
    let offset = local(range.min).map_or(0, |time| time.offset().fix().local_minus_utc());
    multiples(range, step, f64::from(offset))
        .filter_map(|time| {
            Some(Tick {
                at: range.position(time),
                label: local(time)?.format(format).to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Selection;
    use chrono::FixedOffset;
    use coolercontrol_client::api::{DeviceStatus, NameOverrides};

    struct Fixture {
        history: History,
        catalog: Catalog,
        dashboard: Dashboard,
        ui: UiSettings,
        texts: Texts,
    }

    impl Fixture {
        fn new(dashboard: &str, ui: &str) -> Self {
            let status: Vec<DeviceStatus> = serde_json::from_str(
                r#"[{"uid":"d","status_history":[
                {"timestamp":"2026-01-01T12:00:00Z","temps":[{"name":"t","temp":20}],
                    "channels":[{"name":"fan","rpm":600,"duty":40},{"name":"flow","rpm":80}]},
                {"timestamp":"2026-01-01T12:01:00Z","temps":[{"name":"t","temp":50}],
                    "channels":[{"name":"fan","rpm":1200,"duty":60},{"name":"flow","rpm":90}]}]}]"#,
            )
            .unwrap();
            let devices = serde_json::from_str(
                r#"[{"uid":"d","type":"Hwmon","info":{"temps":{"t":{"label":"Water"}},
                "channels":{"fan":{"label":"Front","speed_options":{}},
                    "flow":{"label":"Loop [l/h]"}}}}]"#,
            )
            .unwrap();
            let dashboard: Dashboard = serde_json::from_str(dashboard).unwrap();
            let ui: UiSettings = serde_json::from_str(ui).unwrap();
            let selection = Selection::new(&dashboard, &ui);
            Self {
                history: History::load(60, &selection, &status),
                catalog: Catalog::new(devices, &ui, &NameOverrides::default(), &status),
                dashboard,
                ui,
                texts: Texts::default(),
            }
        }

        fn chart(&self) -> TimeChart<'_> {
            TimeChart {
                history: &self.history,
                catalog: &self.catalog,
                dashboard: &self.dashboard,
                ui: &self.ui,
                texts: &self.texts,
            }
        }
    }

    fn labels(axis: &Axis) -> Vec<&str> {
        axis.ticks.iter().map(|tick| tick.label.as_str()).collect()
    }

    #[test]
    fn auto_ranges_match_uplot() {
        // Expected values computed with uPlot 1.6's rangeNum(0, max, 0.1, true).
        for (highest, expected) in [
            (10.5, 12.0),
            (90.5, 100.0),
            (50.0, 55.0),
            (1200.0, 1400.0),
            (1000.0, 1100.0),
            (0.9, 0.99),
            (100.0, 110.0),
        ] {
            let max = auto_range(highest).max;
            assert!((max - expected).abs() < 1e-9, "{highest}: {max}");
        }
    }

    #[test]
    fn a_fixed_axis_uses_the_dashboards_limits() {
        let fixture = Fixture::new(
            r#"{"dataTypes":["Temp"],"degreeMax":80,"degreeMin":20}"#,
            "{}",
        );
        let chart = fixture.chart().draw(600.0);
        assert_eq!(
            labels(&chart.percent),
            ["20", "30", "40", "50", "60", "70", "80"]
        );
        assert_eq!(chart.percent.title, "%  /  °C");
        assert_eq!(chart.curves[0].points, [0.0, 1.0, 1.0, 0.5]);
        assert!(chart.frequency.shown.not());
        assert!(chart.watts.shown.not());
    }

    #[test]
    fn a_reading_far_off_the_scale_leaves_the_plot_only_so_far() {
        // Millions of times the highest value on the scale.
        let fixture = Fixture::new(
            r#"{"dataTypes":["Temp"],"degreeMax":0.00001,"degreeMin":0}"#,
            "{}",
        );
        let chart = fixture.chart().draw(600.0);
        assert_eq!(chart.curves[0].points, [0.0, -999.0, 1.0, -999.0]);
    }

    #[test]
    fn a_flat_stretch_keeps_only_its_ends() {
        let mut points = Vec::new();
        for (x, y) in [
            (0.0, 5.0),
            (1.0, 5.0),
            (2.0, 5.0),
            (3.0, 5.0),
            (4.0, 7.0),
            (5.0, 5.0),
        ] {
            push_point(&mut points, x, y);
        }
        assert_eq!(points, [0.0, 5.0, 3.0, 5.0, 4.0, 7.0, 5.0, 5.0]);
    }

    #[test]
    fn a_low_plot_has_wider_steps() {
        let fixture = Fixture::new(r#"{"dataTypes":["Temp"]}"#, "{}");
        let chart = fixture.chart().draw(120.0);
        assert_eq!(labels(&chart.percent), ["0", "25", "50", "75", "100"]);
    }

    #[test]
    fn thousands_change_the_frequency_axis() {
        let only_fan = r#"{"dataTypes":["RPM"],
            "deviceChannelNames":[{"deviceUID":"d","channelName":"fan"}]}"#;
        let rpm = Fixture::new(only_fan, "{}");
        let axis = rpm.chart().draw(300.0).frequency;
        assert_eq!(labels(&axis)[..3], ["0", "200", "400"]);
        assert_eq!(axis.title, "rpm / MHz");
        let krpm = Fixture::new(only_fan, r#"{"frequencyPrecision":1000}"#);
        let axis = krpm.chart().draw(300.0).frequency;
        assert_eq!(labels(&axis), ["0.0", "0.5", "1.0"]);
        assert_eq!(axis.title, "krpm / GHz");
    }

    #[test]
    fn a_unit_titles_the_axis_only_when_every_line_has_it() {
        let flow = Fixture::new(
            r#"{"dataTypes":["RPM"],"deviceChannelNames":[{"deviceUID":"d","channelName":"flow"}]}"#,
            r#"{"frequencyPrecision":1000}"#,
        );
        let axis = flow.chart().draw(600.0).frequency;
        assert_eq!(axis.title, "l/h");
        assert_eq!(labels(&axis)[..3], ["0", "10", "20"]);
        let mixed = Fixture::new(r#"{"dataTypes":["RPM"]}"#, "{}");
        assert_eq!(mixed.chart().draw(600.0).frequency.title, "rpm / MHz");
    }

    #[test]
    fn hovering_finds_the_lines_near_the_pointer() {
        let fixture = Fixture::new("{}", r#"{"frequencyPrecision":1000}"#);
        let chart = fixture.chart();
        let rows = |x, y, all| -> Vec<String> {
            chart
                .hover(x, y, all)
                .rows
                .into_iter()
                .map(|row| format!("{} {}", row.label, row.value))
                .collect()
        };
        assert_eq!(rows(0.9, 0.5, false), ["Water 50.0 °C"]);
        assert_eq!(rows(0.1, 0.795, false), ["Water 20.0 °C"]);
        assert!(rows(0.1, 0.3, false).is_empty());
        assert_eq!(rows(1.0, 0.0, true).len(), 4);
        assert!(rows(1.0, 0.0, true).contains(&"Front 1200 rpm".to_owned()));
        assert!(rows(1.0, 0.0, true).contains(&"Loop [l/h] 90 l/h".to_owned()));
    }

    #[test]
    fn lines_at_the_edges_of_the_plot_can_be_pointed_at() {
        let limits = r#"{"dataTypes":["Temp"],"degreeMax":50,"degreeMin":20}"#;
        let fixture = Fixture::new(limits, "{}");
        let hover = |x, y| fixture.chart().hover(x, y, false);
        for y in [0.0, 0.01, 0.02] {
            assert_eq!(hover(1.0, y).rows.len(), 1, "{y}");
            assert_eq!(hover(0.0, 1.0 - y).rows.len(), 1, "{y}");
        }
        let top = hover(0.9, 0.0);
        assert_eq!((top.column, top.column_width), (1.0, 1.0));
        assert!(top.target_top.abs() < ROUNDING, "{}", top.target_top);
    }

    #[test]
    fn nothing_to_show_is_an_empty_chart() {
        let mut fixture = Fixture::new("{}", "{}");
        fixture.history = History::new(60);
        let chart = fixture.chart();
        assert!(chart.draw(300.0).curves.is_empty());
        assert_eq!(chart.hover(0.5, 0.5, true), Hover::default());
    }

    #[test]
    fn times_align_to_the_local_clock() {
        // Nepal is 5:45 ahead of UTC. 1,767,268,800 is 2026-01-01 12:00 UTC, 17:45 there.
        let nepal = FixedOffset::east_opt(20_700).unwrap();
        let start = 1_767_268_800.0;
        let range = |seconds| Range {
            min: start + 1.0,
            max: start + 1.0 + seconds,
        };
        let labels = |seconds, width, time24| -> Vec<String> {
            time_ticks(&nepal, range(seconds), width, 14.0, time24)
                .into_iter()
                .map(|tick| tick.label)
                .collect()
        };
        assert_eq!(
            labels(60.0, 800.0, true),
            ["17:45:15", "17:45:30", "17:45:45", "17:46:00"]
        );
        assert_eq!(labels(60.0, 300.0, false), ["5:46"]);
        assert_eq!(
            labels(3600.0, 400.0, true),
            ["18:00", "18:15", "18:30", "18:45"]
        );
        assert!(labels(3600.0, 50.0, true).is_empty());
    }
}
