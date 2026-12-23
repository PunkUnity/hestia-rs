//! A controller's accelerometer and gyroscope. Linux gives them an input
//! device of their own, next to the gamepad's. It is open only while the
//! host wants readings.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hestia_core::stream::input::{MotionSensor, capabilities};

use super::{EV_ABS, EV_SYN, SYN_DROPPED, SYN_REPORT, abs_info};
use crate::padmap::{ABS_RX, ABS_X};

const INPUT_PROP_ACCELEROMETER: u32 = 6;
const NINTENDO: u16 = 0x057e;
/// The kernel counts acceleration in g.
const GRAVITY: f32 = 9.80665;

/// Readings a second the host wants, in [`MotionSensor::ALL`] order.
pub(super) type Rates = [u16; 2];

pub(super) struct Motion {
    path: PathBuf,
    nintendo: bool,
    sensors: [Option<Sensor>; 2],
    file: Option<File>,
    failed: bool,
    sync_lost: bool,
}

impl Motion {
    /// The sensors of the gamepad at `pad` (an evdev node), if it has any.
    pub(super) fn find(pad: &Path, vendor: Option<u16>) -> io::Result<Option<Self>> {
        match sibling(Path::new("/sys/class/input"), pad) {
            Some(path) => Self::open(path, vendor == Some(NINTENDO)),
            None => Ok(None),
        }
    }

    fn open(path: PathBuf, nintendo: bool) -> io::Result<Option<Self>> {
        let file = open(&path)?;
        let sensor = |sensor| Sensor::open(file.as_raw_fd(), sensor);
        let sensors = MotionSensor::ALL.map(sensor);
        Ok(sensors.iter().any(Option::is_some).then_some(Self {
            path,
            nintendo,
            sensors,
            file: None,
            failed: false,
            sync_lost: false,
        }))
    }

    pub(super) fn capabilities(&self) -> u16 {
        let bits = [capabilities::ACCELEROMETER, capabilities::GYROSCOPE];
        self.sensors
            .iter()
            .zip(bits)
            .filter(|(sensor, _)| sensor.is_some())
            .fold(0, |all, (_, bit)| all | bit)
    }

    /// Opens the device once the host wants readings, closes it when it no
    /// longer does.
    pub(super) fn follow(&mut self, rates: Rates) {
        let wanted = rates != [0; 2] && !self.failed;
        if wanted == self.file.is_some() {
            return;
        }
        if !wanted {
            self.file = None;
            return;
        }
        match open(&self.path) {
            Ok(file) => {
                self.file = Some(file);
                self.sync_lost = false;
                self.resync();
                for sensor in self.sensors.iter_mut().flatten() {
                    sensor.pace = Pace::default();
                }
            }
            Err(e) => self.fail(&e),
        }
    }

    pub(super) fn fd(&self) -> Option<RawFd> {
        self.file.as_ref().map(AsRawFd::as_raw_fd)
    }

    fn fail(&mut self, e: &io::Error) {
        log::warn!("motion sensors stopped ({}): {e}", self.path.display());
        self.file = None;
        self.failed = true;
    }

    /// Where every axis stands now.
    fn resync(&mut self) {
        let Some(fd) = self.fd() else { return };
        for sensor in self.sensors.iter_mut().flatten() {
            for (axis, raw) in (sensor.first_axis()..).zip(&mut sensor.raw) {
                if let Ok(info) = abs_info(fd, axis) {
                    *raw = info.value;
                }
            }
        }
    }

    /// Reads what's pending and hands over the readings that are due.
    pub(super) fn read(&mut self, rates: Rates, mut send: impl FnMut(MotionSensor, [f32; 3])) {
        // SAFETY: input_event is plain data, valid when zeroed.
        let mut events: [libc::input_event; 64] = unsafe { std::mem::zeroed() };
        while let Some(fd) = self.fd() {
            // SAFETY: read() fills at most the array, with whole events.
            let n = unsafe { libc::read(fd, events.as_mut_ptr().cast(), std::mem::size_of_val(&events)) };
            if n <= 0 {
                let e = io::Error::last_os_error();
                if n == 0 || !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                    self.fail(&e);
                }
                return;
            }
            let count = n as usize / std::mem::size_of::<libc::input_event>();
            let now = Instant::now();
            for e in &events[..count] {
                self.event(e.type_, e.code, e.value, rates, now, &mut send);
            }
            if count < events.len() {
                return;
            }
        }
    }

    fn event(
        &mut self,
        kind: u16,
        code: u16,
        value: i32,
        rates: Rates,
        now: Instant,
        send: &mut impl FnMut(MotionSensor, [f32; 3]),
    ) {
        match (kind, code) {
            (EV_SYN, SYN_DROPPED) => self.sync_lost = true,
            // What follows a drop is incomplete up to the next report.
            (EV_SYN, SYN_REPORT) if std::mem::take(&mut self.sync_lost) => self.resync(),
            (EV_SYN, SYN_REPORT) => {
                for (sensor, hz) in self.sensors.iter_mut().zip(rates) {
                    let Some(sensor) = sensor else { continue };
                    if let Some(value) = sensor.pace.add(sensor.value(), hz, now) {
                        send(sensor.kind, oriented(value, self.nintendo));
                    }
                }
            }
            (EV_ABS, _) if !self.sync_lost => {
                for sensor in self.sensors.iter_mut().flatten() {
                    let axis = code.wrapping_sub(sensor.first_axis());
                    if let Some(raw) = sensor.raw.get_mut(usize::from(axis)) {
                        *raw = value;
                    }
                }
            }
            _ => {}
        }
    }
}

struct Sensor {
    kind: MotionSensor,
    /// Device units per g or per degree a second.
    resolution: [f32; 3],
    raw: [i32; 3],
    pace: Pace,
}

impl Sensor {
    /// Without a resolution the numbers mean nothing.
    fn open(fd: RawFd, kind: MotionSensor) -> Option<Self> {
        let mut sensor = Self {
            kind,
            resolution: [0.0; 3],
            raw: [0; 3],
            pace: Pace::default(),
        };
        for (axis, resolution) in (sensor.first_axis()..).zip(&mut sensor.resolution) {
            let info = abs_info(fd, axis).ok().filter(|info| info.resolution > 0)?;
            *resolution = info.resolution as f32;
        }
        Some(sensor)
    }

    fn first_axis(&self) -> u16 {
        match self.kind {
            MotionSensor::Accelerometer => ABS_X,
            MotionSensor::Gyroscope => ABS_RX,
        }
    }

    fn value(&self) -> [f32; 3] {
        let unit = match self.kind {
            MotionSensor::Accelerometer => GRAVITY,
            MotionSensor::Gyroscope => 1.0,
        };
        std::array::from_fn(|i| self.raw[i] as f32 / self.resolution[i] * unit)
    }
}

/// Controllers report faster than hosts ask for. Skipping reports would lose
/// part of a fast turn, so each reading is the average since the last one.
#[derive(Default)]
struct Pace {
    sum: [f32; 3],
    count: u16,
    due: Option<Instant>,
}

impl Pace {
    fn add(&mut self, value: [f32; 3], hz: u16, now: Instant) -> Option<[f32; 3]> {
        if hz == 0 {
            *self = Self::default();
            return None;
        }
        for (sum, value) in self.sum.iter_mut().zip(value) {
            *sum += value;
        }
        self.count = self.count.saturating_add(1);
        let due = self.due.unwrap_or(now);
        if now < due {
            return None;
        }
        let period = Duration::from_secs(1) / u32::from(hz);
        // Counting from `due` keeps the rate right when reports don't line
        // up with it. After a pause, start over instead of catching up.
        self.due = Some((due + period).max(now));
        let count = f32::from(std::mem::take(&mut self.count));
        Some(std::mem::take(&mut self.sum).map(|sum| sum / count))
    }
}

/// X right, Y up, Z at the player. Sony's and Valve's drivers report it that
/// way, Nintendo's has an order of its own (as SDL found out too).
fn oriented([x, y, z]: [f32; 3], nintendo: bool) -> [f32; 3] {
    if nintendo { [-y, z, -x] } else { [x, y, z] }
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// The accelerometer of the hardware behind the evdev node `pad`, found in
/// `class` (`/sys/class/input`). Virtual controllers have no hardware.
fn sibling(class: &Path, pad: &Path) -> Option<PathBuf> {
    let inputs = class.join(pad.file_name()?).join("device/device/input");
    let mut inputs = std::fs::read_dir(inputs).ok()?.flatten().map(|entry| entry.path());
    inputs.find_map(|input| {
        let properties = std::fs::read_to_string(input.join("properties")).ok()?;
        // A bitmap in hexadecimal words, the lowest last.
        let lowest = u64::from_str_radix(properties.split_whitespace().last()?, 16).ok()?;
        if lowest & (1 << INPUT_PROP_ACCELEROMETER) == 0 {
            return None;
        }
        let nodes = std::fs::read_dir(&input).ok()?.flatten().map(|entry| entry.file_name());
        let node = nodes
            .into_iter()
            .find(|name| name.to_string_lossy().starts_with("event"))?;
        Some(pad.with_file_name(node))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DS4: [f32; 2] = [8192.0, 1024.0];

    fn motion(resolution: [f32; 2], nintendo: bool) -> Motion {
        let sensor = |i: usize| {
            Some(Sensor {
                kind: MotionSensor::ALL[i],
                resolution: [resolution[i]; 3],
                raw: [0; 3],
                pace: Pace::default(),
            })
        };
        Motion {
            path: PathBuf::new(),
            nintendo,
            sensors: [sensor(0), sensor(1)],
            file: None,
            failed: false,
            sync_lost: false,
        }
    }

    /// Sends one report of accelerometer and gyroscope axes.
    fn report(motion: &mut Motion, axes: [i32; 6], rates: Rates, now: Instant) -> Vec<(MotionSensor, [f32; 3])> {
        let mut sent = Vec::new();
        let mut send = |sensor, value| sent.push((sensor, value));
        for (code, value) in (ABS_X..).zip(axes) {
            motion.event(EV_ABS, code, value, rates, now, &mut send);
        }
        motion.event(EV_SYN, SYN_REPORT, 0, rates, now, &mut send);
        sent
    }

    #[test]
    fn readings_are_in_metres_and_degrees_a_second() {
        let mut motion = motion(DS4, false);
        // Lying flat and turning right: gravity pulls along Y.
        let sent = report(&mut motion, [0, 8192, 0, 0, -92160, 512], [100, 100], Instant::now());
        assert_eq!(
            sent,
            [
                (MotionSensor::Accelerometer, [0.0, GRAVITY, 0.0]),
                (MotionSensor::Gyroscope, [0.0, -90.0, 0.5]),
            ]
        );
    }

    #[test]
    fn nintendo_axes_are_reordered() {
        // Flat on a table, hid-nintendo has gravity on its Z.
        let mut motion = motion([4096.0, 14247.0], true);
        let sent = report(&mut motion, [0, 0, 4096, 0, 0, 0], [100, 0], Instant::now());
        assert_eq!(sent, [(MotionSensor::Accelerometer, [0.0, GRAVITY, 0.0])]);
    }

    #[test]
    fn only_what_the_host_asked_for_is_sent() {
        let mut motion = motion(DS4, false);
        let now = Instant::now();
        assert!(report(&mut motion, [1, 2, 3, 4, 5, 6], [0, 0], now).is_empty());
        let sent = report(&mut motion, [0; 6], [0, 100], now);
        assert_eq!(sent, [(MotionSensor::Gyroscope, [0.0; 3])]);
    }

    #[test]
    fn a_slower_rate_keeps_the_whole_turn() {
        // A DualShock 4 reports 250 times a second, the host asks for 100.
        let mut motion = motion(DS4, false);
        let start = Instant::now();
        let mut sent = Vec::new();
        for i in 0..250 {
            let now = start + Duration::from_millis(4 * i);
            let speed = if (100..104).contains(&i) { 102_400 } else { 0 };
            sent.extend(report(&mut motion, [0, 0, 0, speed, 0, 0], [0, 100], now));
        }
        assert!((99..=101).contains(&sent.len()), "{}", sent.len());
        // Four reports at 100 degrees a second, whichever readings they fell in.
        let turned: f32 = sent.windows(2).map(|pair| pair[1].1[0]).sum::<f32>() / 100.0;
        assert!((turned - 1.6).abs() < 0.35, "{turned}");
    }

    #[test]
    fn a_pause_is_not_caught_up() {
        let mut pace = Pace::default();
        let start = Instant::now();
        assert!(pace.add([0.0; 3], 100, start).is_some());
        let later = start + Duration::from_secs(5);
        assert!(pace.add([0.0; 3], 100, later).is_some());
        let due = (1..=20).filter(|i| pace.add([0.0; 3], 100, later + Duration::from_millis(*i)).is_some());
        assert!(due.count() <= 3);
    }

    #[test]
    fn a_dropped_report_is_not_mixed_in() {
        let mut motion = motion(DS4, false);
        let now = Instant::now();
        let mut sent = 0;
        let mut send = |_, _| sent += 1;
        motion.event(EV_SYN, SYN_DROPPED, 0, [100; 2], now, &mut send);
        motion.event(EV_ABS, ABS_X, 8192, [100; 2], now, &mut send);
        motion.event(EV_SYN, SYN_REPORT, 0, [100; 2], now, &mut send);
        assert_eq!(sent, 0);
        assert_eq!(report(&mut motion, [0; 6], [100; 2], now).len(), 2);
    }

    #[test]
    fn the_sensors_belong_to_the_same_hardware() {
        let root = std::env::temp_dir().join(format!("hestia-motion-{}", std::process::id()));
        let hardware = root.join("event10/device/device/input");
        for (input, event, properties) in [
            ("input55", "event10", "0"),
            ("input56", "event11", "40"),
            ("input57", "event12", "5"),
        ] {
            std::fs::create_dir_all(hardware.join(input).join(event)).unwrap();
            std::fs::write(hardware.join(input).join("properties"), format!("{properties}\n")).unwrap();
        }
        let found = sibling(&root, Path::new("/dev/input/event10"));
        // Steam's virtual controller, for one.
        let without = sibling(&root, Path::new("/dev/input/event20"));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, Some(PathBuf::from("/dev/input/event11")));
        assert_eq!(without, None);
    }
}
