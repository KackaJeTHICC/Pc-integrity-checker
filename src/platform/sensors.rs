//! What graphics cards report about themselves while a test runs: heat, power,
//! speed limits and, on NVIDIA cards, PCIe packets that had to be sent again.

use super::Sampler;
use crate::model::{Outcome, Status};
use crate::util::plural;
use std::time::Duration;

/// One reading of one card. A value the card does not report is `None`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sample {
    pub key: String,
    pub name: String,
    pub temperature: Option<f64>,
    pub watts: Option<f64>,
    pub power_percent: Option<f64>,
    pub fan_percent: Option<f64>,
    pub fan_rpm: Option<f64>,
    /// NVIDIA's reasons for running below full clock, as a bit mask.
    pub limits: u64,
    /// PCIe packets sent again since the driver started.
    pub replays: Option<u64>,
    /// Memory errors ECC could not repair since the driver started.
    pub ecc: Option<u64>,
}

const SOFT_HEAT: u64 = 0x20;
const HARD_HEAT: u64 = 0x40;
const POWER_BRAKE: u64 = 0x80;

/// Readings of one card over a whole test.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trace {
    pub name: String,
    pub samples: usize,
    pub temperature: Option<f64>,
    pub watts: Option<f64>,
    pub power_percent: Option<f64>,
    pub fan_percent: Option<f64>,
    pub fan_rpm: Option<f64>,
    pub soft_heat: usize,
    pub hard_heat: usize,
    pub power_brake: usize,
    replays: Option<(u64, u64)>,
    ecc: Option<(u64, u64)>,
}

fn peak(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => a.or(b),
    }
}

/// First and last value of a counter.
fn span(old: Option<(u64, u64)>, now: Option<u64>) -> Option<(u64, u64)> {
    now.map(|n| (old.map_or(n, |o| o.0), n)).or(old)
}

fn growth(c: Option<(u64, u64)>) -> u64 {
    c.map_or(0, |(a, b)| b.saturating_sub(a))
}

impl Trace {
    pub fn add(&mut self, s: &Sample) {
        self.name = s.name.clone();
        self.samples += 1;
        self.temperature = peak(self.temperature, s.temperature);
        self.watts = peak(self.watts, s.watts);
        self.power_percent = peak(self.power_percent, s.power_percent);
        self.fan_percent = peak(self.fan_percent, s.fan_percent);
        self.fan_rpm = peak(self.fan_rpm, s.fan_rpm);
        self.soft_heat += (s.limits & SOFT_HEAT != 0) as usize;
        self.hard_heat += (s.limits & HARD_HEAT != 0) as usize;
        self.power_brake += (s.limits & POWER_BRAKE != 0) as usize;
        self.replays = span(self.replays, s.replays);
        self.ecc = span(self.ecc, s.ecc);
    }

    pub fn judge(&self, out: &mut Outcome) {
        let name = &self.name;
        let mut parts = vec![];
        parts.extend(self.temperature.map(|v| format!("up to {v:.0} °C")));
        parts.extend(self.watts.map(|v| format!("{v:.0} W")));
        parts.extend(self.power_percent.map(|v| format!("{v:.0}% of its power limit")));
        parts.extend(self.fan_percent.map(|v| format!("fan {v:.0}%")));
        parts.extend(self.fan_rpm.map(|v| format!("fan {v:.0} rpm")));
        parts.extend(self.replays.map(|_| format!("{} PCIe retries", growth(self.replays))));
        if !parts.is_empty() {
            out.fact(format!("{name} sensors"), parts.join(", "));
        }
        let again = growth(self.replays);
        if again > 0 {
            out.advise(
                Status::Warn,
                format!("{name} had to send {} again over PCIe", plural(again as usize, "packet", "packets")),
                "The data arrived in the end, but the connection between card and mainboard is not clean.",
                "Reseat the card and clean its contacts. If you use a riser cable, test without it. If it stays, lower the PCIe speed of the slot by one step in the BIOS.",
            );
        }
        let broken = growth(self.ecc);
        if broken > 0 {
            out.advise(
                Status::Fail,
                format!("{name} counted {} it could not repair", plural(broken as usize, "memory error", "memory errors")),
                "Counted by the card's own error correction during this test.",
                "Remove any memory overclock and test again. If it stays, the card is faulty.",
            );
        }
        if self.power_brake > 0 {
            out.advise(
                Status::Warn,
                format!("{name} was told to cut its power use"),
                "Its power brake signal was on during the load. The power supply or mainboard sends it when power runs short.",
                "Check the power cables to the card. Use separate cables instead of one split cable, and make sure the power supply is strong enough.",
            );
        }
        if self.hard_heat > 0 {
            out.advise(
                Status::Warn,
                format!("{name} got too hot and cut its speed in half or more"),
                "",
                "Clean the heatsink, check that the fans spin and improve the airflow in the case.",
            );
        } else if self.temperature.is_some_and(|t| (95.0..150.0).contains(&t)) {
            out.advise(
                Status::Warn,
                format!("{name} reached {:.0} °C", self.temperature.unwrap_or_default()),
                "",
                "Clean the heatsink, check that the fans spin and improve the airflow in the case.",
            );
        } else if self.soft_heat * 4 > self.samples {
            out.add(Status::Info, format!("{name} held back because of heat"), "It sat at its temperature target for much of the test. Common on small cards and laptops.");
        }
    }
}

/// Asks every card once per call.
pub struct CardReader(Option<nvml::Nvml>);

impl CardReader {
    pub fn open() -> Self {
        CardReader(nvml::Nvml::open())
    }

    pub fn read(&self) -> Vec<Sample> {
        let mut now = self.0.as_ref().map(|n| n.read()).unwrap_or_default();
        now.extend(super::gpu_sensors(self.0.is_some()));
        now
    }
}

/// Follows every graphics card until finished.
pub struct GpuWatch(Sampler<Vec<(String, Trace)>>);

impl GpuWatch {
    pub fn start() -> Self {
        GpuWatch(Sampler::start(|wait| {
            let cards = CardReader::open();
            let mut list: Vec<(String, Trace)> = vec![];
            let mut last = false;
            loop {
                // The first reading comes before the load, so that nothing counted
                // during the test is missed.
                for s in &cards.read() {
                    match list.iter_mut().find(|l| l.0 == s.key) {
                        Some(l) => l.1.add(s),
                        None => {
                            let mut t = Trace::default();
                            t.add(s);
                            list.push((s.key.clone(), t));
                        }
                    }
                }
                if last {
                    return list;
                }
                last = !wait(Duration::from_secs(1));
            }
        }))
    }

    pub fn finish(mut self) -> Vec<Trace> {
        self.0.finish().unwrap_or_default().into_iter().map(|l| l.1).collect()
    }

    /// Stops watching and reports what was seen.
    pub fn report(self, out: &mut Outcome) {
        self.finish().iter().for_each(|t| t.judge(out));
    }
}

/// NVIDIA's management library, which comes with the driver.
mod nvml {
    use super::Sample;
    use libloading::{Library, Symbol};
    use std::ffi::{CStr, c_char, c_int, c_uint, c_ulonglong, c_void};

    type Device = *mut c_void;

    pub struct Nvml(Library);

    impl Nvml {
        pub fn open() -> Option<Self> {
            #[cfg(windows)]
            // By full path, so no file beside the app can stand in for it.
            let path = std::path::PathBuf::from(std::env::var_os("SystemRoot")?).join(r"System32\nvml.dll");
            #[cfg(not(windows))]
            let path = "libnvidia-ml.so.1";
            let lib = Nvml(unsafe { Library::new(path) }.ok()?);
            let start = lib.get::<unsafe extern "C" fn() -> c_int>(b"nvmlInit_v2\0")?;
            (unsafe { start() } == 0).then_some(())?;
            Some(lib)
        }

        fn get<T>(&self, name: &[u8]) -> Option<Symbol<'_, T>> {
            unsafe { self.0.get(name) }.ok()
        }

        /// Calls a query of the form `f(device, &value)`.
        fn ask<T: Default>(&self, name: &[u8], d: Device) -> Option<T> {
            let f = self.get::<unsafe extern "C" fn(Device, *mut T) -> c_int>(name)?;
            let mut v = T::default();
            (unsafe { f(d, &mut v) } == 0).then_some(v)
        }

        pub fn read(&self) -> Vec<Sample> {
            let mut count: c_uint = 0;
            let (Some(size), Some(open)) = (
                self.get::<unsafe extern "C" fn(*mut c_uint) -> c_int>(b"nvmlDeviceGetCount_v2\0"),
                self.get::<unsafe extern "C" fn(c_uint, *mut Device) -> c_int>(b"nvmlDeviceGetHandleByIndex_v2\0"),
            ) else {
                return vec![];
            };
            if unsafe { size(&mut count) } != 0 {
                return vec![];
            }
            (0..count)
                .filter_map(|i| {
                    let mut d: Device = std::ptr::null_mut();
                    (unsafe { open(i, &mut d) } == 0).then(|| self.sample(i, d))
                })
                .collect()
        }

        fn sample(&self, index: c_uint, d: Device) -> Sample {
            let mut name = [0 as c_char; 96];
            let named = self
                .get::<unsafe extern "C" fn(Device, *mut c_char, c_uint) -> c_int>(b"nvmlDeviceGetName\0")
                .is_some_and(|f| unsafe { f(d, name.as_mut_ptr(), name.len() as c_uint) } == 0);
            let temperature = self.get::<unsafe extern "C" fn(Device, c_uint, *mut c_uint) -> c_int>(b"nvmlDeviceGetTemperature\0").and_then(|f| {
                let mut v = 0;
                (unsafe { f(d, 0, &mut v) } == 0).then_some(v as f64)
            });
            let ecc = self.get::<unsafe extern "C" fn(Device, c_uint, c_uint, *mut c_ulonglong) -> c_int>(b"nvmlDeviceGetTotalEccErrors\0").and_then(|f| {
                // Uncorrected errors since the driver was loaded.
                let mut v = 0;
                (unsafe { f(d, 1, 0, &mut v) } == 0).then_some(v)
            });
            Sample {
                key: format!("nvidia{index}"),
                name: if named { unsafe { CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned() } else { "NVIDIA graphics".into() },
                temperature,
                watts: self.ask::<c_uint>(b"nvmlDeviceGetPowerUsage\0", d).map(|mw| mw as f64 / 1000.0),
                fan_percent: self.ask::<c_uint>(b"nvmlDeviceGetFanSpeed\0", d).map(f64::from),
                limits: self.ask::<c_ulonglong>(b"nvmlDeviceGetCurrentClocksThrottleReasons\0", d).unwrap_or(0),
                replays: self.ask::<c_uint>(b"nvmlDeviceGetPcieReplayCounter\0", d).map(u64::from),
                ecc,
                ..Default::default()
            }
        }
    }

    impl Drop for Nvml {
        fn drop(&mut self) {
            if let Some(f) = self.get::<unsafe extern "C" fn() -> c_int>(b"nvmlShutdown\0") {
                unsafe { f() };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(samples: &[Sample]) -> (Trace, Outcome) {
        let mut t = Trace::default();
        samples.iter().for_each(|s| t.add(s));
        let mut out = Outcome::default();
        t.judge(&mut out);
        (t, out)
    }

    #[test]
    fn a_healthy_card_raises_nothing() {
        let s = Sample { name: "Card".into(), temperature: Some(70.0), replays: Some(12), ecc: Some(0), ..Default::default() };
        let (t, out) = run(&[s.clone(), Sample { temperature: Some(64.0), ..s }]);
        assert_eq!(t.temperature, Some(70.0));
        assert!(out.findings.is_empty(), "old retries from before the test don't count");
        assert!(out.facts[0].1.contains("0 PCIe retries"));
    }

    #[test]
    fn retries_heat_and_lost_memory_during_the_test_are_reported() {
        let a = Sample { replays: Some(5), ecc: Some(1), ..Default::default() };
        let retry = run(&[a.clone(), Sample { replays: Some(9), ..a.clone() }]).1;
        assert_eq!(retry.worst(), Status::Warn);
        assert!(retry.findings[0].title.contains("4 packets"));
        assert_eq!(run(&[a.clone(), Sample { ecc: Some(2), ..a.clone() }]).1.worst(), Status::Fail);
        assert_eq!(run(&[a.clone(), Sample { limits: HARD_HEAT, ..a.clone() }]).1.worst(), Status::Warn);
        assert_eq!(run(&[a.clone(), Sample { limits: POWER_BRAKE, ..a }]).1.worst(), Status::Warn);
    }

    #[test]
    fn a_value_missing_once_does_not_reset_the_counter() {
        let s = |n| Sample { replays: n, ..Default::default() };
        assert_eq!(run(&[s(Some(3)), s(None), s(Some(4))]).0.replays, Some((3, 4)));
    }

    #[test]
    fn watching_works_on_any_machine() {
        let w = GpuWatch::start();
        std::thread::sleep(Duration::from_millis(100));
        let mut out = Outcome::default();
        w.report(&mut out);
        assert!(out.worst() < Status::Fail || !out.findings.is_empty());
    }
}
