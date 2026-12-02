use hidapi::{HidApi, HidDevice};
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

const MARKER: &[u8] = b"\x02#AndroidHeadTracker#1.";
const SONY: u16 = 0x054c;
pub(crate) const MAX_GAP: f64 = 0.25;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct Sample {
    pub time: f64,
    pub rate: [f64; 3],
}

pub(crate) enum Event {
    Waiting(String),
    Connected(String),
    Break,
    Sample(Sample),
}

pub(crate) struct Feed {
    pub events: Receiver<Event>,
    pub started: Instant,
    pub rescan: SyncSender<()>,
}

pub(crate) fn start(device_path: Option<CString>, wake: cpui::Waker) -> Feed {
    let (tx, events) = mpsc::sync_channel(512);
    let (rescan, requests) = mpsc::sync_channel(1);
    let started = Instant::now();
    thread::spawn(move || {
        let send = |event| {
            let result = tx.send(event);
            wake.wake();
            result.is_ok()
        };
        loop {
            let result = connect(device_path.as_deref())
                .and_then(|tracker| stream(tracker, started, &requests, &send));
            match result {
                Ok(true) => continue,
                Ok(false) => break,
                Err(message) => {
                    if !send(Event::Waiting(message)) {
                        break;
                    }
                    if requests.recv_timeout(Duration::from_secs(2))
                        == Err(mpsc::RecvTimeoutError::Disconnected)
                    {
                        break;
                    }
                }
            }
        }
    });
    Feed {
        events,
        started,
        rescan,
    }
}

pub(crate) fn probe(path: Option<&std::ffi::CStr>) -> Result<(), String> {
    let Tracker { hid, name, period } = connect(path)?;
    let start = Instant::now();
    let mut decoder = Decoder::new(period);
    let mut samples = 0;
    let mut first = 0.0;
    let mut last = 0.0;
    let mut peak = [0.0_f64; 3];
    let mut native_gyro = 0;
    println!("Reading {name} for five seconds. Turn your head left and right.");
    while start.elapsed() < Duration::from_secs(5) {
        let Some(packet) = read(&hid)? else { continue };
        native_gyro += usize::from(packet.gyro != [0; 3]);
        match decoder.sample(packet, start.elapsed().as_secs_f64()) {
            Some(Some(sample)) => {
                if samples == 0 {
                    first = sample.time;
                }
                last = sample.time;
                for (peak, rate) in peak.iter_mut().zip(sample.rate) {
                    *peak = peak.max(rate.abs());
                }
                samples += 1;
            }
            Some(None) => {}
            None => samples = 0,
        }
    }
    println!(
        "Peak derived rate X/Y/Z: {:.3} / {:.3} / {:.3} rad/s. Reports with nonzero native gyro: {native_gyro}.",
        peak[0], peak[1], peak[2]
    );
    if samples < 8 || last - first < 0.35 {
        return Err(format!(
            "{name} did not deliver continuous head-tracker reports."
        ));
    }
    println!(
        "{name}: {samples} angular-rate samples at {:.1} Hz",
        (samples - 1) as f64 / (last - first)
    );
    Ok(())
}

struct Tracker {
    hid: HidDevice,
    name: String,
    period: f64,
}

fn connect(path: Option<&std::ffi::CStr>) -> Result<Tracker, String> {
    let api = HidApi::new().map_err(|e| format!("Could not enumerate HID devices: {e}"))?;
    if let Some(path) = path {
        let label = path.to_string_lossy();
        let hid = api
            .open_path(path)
            .map_err(|e| format!("Could not open {label}: {e}"))?;
        let name = hid
            .get_product_string()
            .ok()
            .flatten()
            .unwrap_or_else(|| label.into_owned());
        return enable(hid, name);
    }

    let mut devices: Vec<_> = api
        .device_list()
        .filter(|d| d.vendor_id() == SONY)
        .collect();
    devices.sort_by_key(|d| !d.product_string().is_some_and(|name| name.contains("XM6")));
    let mut problem = None;
    for info in devices {
        let name = info.product_string().unwrap_or("Sony head tracker");
        let path = info.path();
        match api.open_path(path) {
            Ok(hid) => match enable(hid, name.to_owned()) {
                Ok(tracker) => return Ok(tracker),
                Err(message) => {
                    problem.get_or_insert(message);
                }
            },
            Err(e) => {
                problem.get_or_insert_with(|| {
                    format!(
                        "Cannot open {}: {e}. Check the hidraw udev rule.",
                        path.to_string_lossy()
                    )
                });
            }
        }
    }
    Err(problem.unwrap_or_else(|| {
        "No Sony head tracker found. Connect the headset over Bluetooth.".to_owned()
    }))
}

fn enable(hid: HidDevice, name: String) -> Result<Tracker, String> {
    // SonyTrackerLinux uses the Android v1 custom-sensor collection with report IDs 1 and 2.
    let mut descriptor = [0; hidapi::MAX_REPORT_DESCRIPTOR_SIZE];
    let size = hid
        .get_report_descriptor(&mut descriptor)
        .map_err(|e| format!("Cannot read {name} descriptor: {e}"))?;
    if !descriptor[..size].starts_with(&[0x05, 0x20, 0x09, 0xe1]) {
        return Err(format!(
            "{name} does not expose the Sony head-tracker HID collection."
        ));
    }
    let period = report_period(&descriptor[..size])
        .ok_or_else(|| format!("{name} uses an unsupported head-tracker report interval."))?;
    let mut feature = [0; 64];
    feature[0] = 2;
    let size = hid
        .get_feature_report(&mut feature)
        .map_err(|e| format!("Cannot identify {name} head tracker: {e}"))?;
    if !feature[..size].starts_with(MARKER) {
        return Err(format!(
            "{name} does not advertise Android Head Tracker v1."
        ));
    }
    hid.send_feature_report(&[1, 3])
        .map_err(|e| format!("Cannot enable {name} head tracking: {e}"))?;
    Ok(Tracker { hid, name, period })
}

fn report_period(descriptor: &[u8]) -> Option<f64> {
    descriptor.windows(22).find_map(|field| {
        // The enable report sets the six-bit interval field to logical zero.
        let [
            0x0a,
            0x0e,
            0x03,
            0x15,
            0,
            0x25,
            0x3f,
            0x35,
            minimum,
            0x45,
            _,
            0x75,
            6,
            0x95,
            1,
            0x66,
            1,
            0x10,
            0x55,
            exponent,
            0xb1,
            2,
        ] = *field
        else {
            return None;
        };
        let exponent = ((exponent as i8) << 4) >> 4;
        let period = f64::from(minimum as i8) * 10_f64.powi(i32::from(exponent));
        (period > 0.0 && period < MAX_GAP).then_some(period)
    })
}

fn stream(
    Tracker { hid, name, period }: Tracker,
    started: Instant,
    requests: &Receiver<()>,
    send: &impl Fn(Event) -> bool,
) -> Result<bool, String> {
    if !send(Event::Connected(name.clone())) {
        return Ok(false);
    }
    let mut decoder = Decoder::new(period);
    let mut last_packet = Instant::now();
    loop {
        match requests.try_recv() {
            Ok(()) => return Ok(true),
            Err(mpsc::TryRecvError::Disconnected) => return Ok(false),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if let Some(packet) = read(&hid)? {
            last_packet = Instant::now();
            match decoder.sample(packet, started.elapsed().as_secs_f64()) {
                Some(Some(sample)) if !send(Event::Sample(sample)) => return Ok(false),
                None if !send(Event::Break) => return Ok(false),
                _ => {}
            }
        } else if last_packet.elapsed() >= Duration::from_secs(1) {
            return Err(format!(
                "No head-tracker reports from {name}. Reconnect the headset."
            ));
        }
    }
}

fn read(hid: &HidDevice) -> Result<Option<Packet>, String> {
    let mut bytes = [0; 64];
    let len = hid
        .read_timeout(&mut bytes, 100)
        .map_err(|e| format!("Head tracker disconnected: {e}"))?;
    Ok(Packet::decode(&bytes[..len]))
}

#[derive(Clone, Copy)]
struct Packet {
    q: [f64; 4],
    gyro: [i16; 3],
    discontinuity: u8,
}

impl Packet {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let [
            1,
            x0,
            x1,
            y0,
            y1,
            z0,
            z1,
            gx0,
            gx1,
            gy0,
            gy1,
            gz0,
            gz1,
            discontinuity,
            ..,
        ] = *bytes
        else {
            return None;
        };
        let v = [[x0, x1], [y0, y1], [z0, z1]].map(|b| {
            f64::from(i16::from_le_bytes(b).max(-32767)) * (std::f64::consts::PI / 32767.0)
        });
        let a = norm(v) / 2.0;
        let k = if a > 0.0 { a.sin() / (2.0 * a) } else { 0.5 };
        let gyro = [[gx0, gx1], [gy0, gy1], [gz0, gz1]].map(i16::from_le_bytes);
        Some(Self {
            q: [a.cos(), v[0] * k, v[1] * k, v[2] * k],
            gyro,
            discontinuity,
        })
    }
}

struct Decoder {
    period: f64,
    previous: Option<(Packet, f64, f64)>,
}

impl Decoder {
    fn new(period: f64) -> Self {
        Self {
            period,
            previous: None,
        }
    }

    fn sample(&mut self, current: Packet, arrival: f64) -> Option<Option<Sample>> {
        let Some((prior, old_arrival, old_time)) =
            self.previous.replace((current, arrival, arrival))
        else {
            return Some(None);
        };
        let expected = old_time + self.period;
        let skew = arrival - expected;
        if current.discontinuity != prior.discontinuity
            || arrival - old_arrival > MAX_GAP
            || skew.abs() > MAX_GAP
        {
            return None;
        }
        // Hidraw can return several queued reports at once; only use arrival to correct clock drift.
        let time = expected + 0.02 * skew.clamp(-self.period, self.period);
        self.previous = Some((current, arrival, time));
        // Both rotations map the reference to the headset. Their quotient cancels the reference.
        let [w, x, y, z] = current.q;
        let [a, b, c, d] = prior.q;
        let scalar = w * a + x * b + y * c + z * d;
        let axis = [
            x * a - w * b - y * d + z * c,
            y * a - w * c - z * b + x * d,
            z * a - w * d - x * c + y * b,
        ];
        let length = norm(axis);
        let sign = if scalar < 0.0 { -1.0 } else { 1.0 };
        let scale = if length > 0.0 {
            sign * 2.0 * length.atan2(scalar.abs()) / (length * self.period)
        } else {
            0.0
        };
        Some(Some(Sample {
            time,
            rate: axis.map(|value| value * scale),
        }))
    }
}

fn norm(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(x: i16, counter: u8) -> [u8; 14] {
        let mut report = [0; 14];
        report[0] = 1;
        report[1..3].copy_from_slice(&x.to_le_bytes());
        report[13] = counter;
        report
    }

    #[test]
    fn zero_gyro_sony_reports_yield_signed_rotation_without_pi_spike() {
        let mut decoder = Decoder::new(0.02);
        let near_pi = Packet::decode(&report(32760, 0)).unwrap();
        let past_pi = Packet::decode(&report(-32760, 0)).unwrap();
        assert!(decoder.sample(near_pi, 0.0).unwrap().is_none());
        let [x, y, z] = decoder.sample(past_pi, 0.02).unwrap().unwrap().rate;
        assert!((x - 14.0 * std::f64::consts::PI / 32767.0 / 0.02).abs() < 1e-9);
        assert_eq!([y, z], [0.0; 2]);
    }

    #[test]
    fn invalid_reports_reference_changes_and_stream_gaps_do_not_produce_samples() {
        assert!(Packet::decode(&report(0, 0)[..13]).is_none());
        let mut wrong_id = report(0, 0);
        wrong_id[0] = 2;
        assert!(Packet::decode(&wrong_id).is_none());
        let mut decoder = Decoder::new(0.02);
        let packet = Packet::decode(&report(0, 255)).unwrap();
        decoder.sample(packet, 0.0);
        let reset = Packet::decode(&report(999, 0)).unwrap();
        assert!(decoder.sample(reset, 0.02).is_none());
        assert!(decoder.sample(reset, 0.30).is_none());
        assert_eq!(decoder.sample(reset, 0.32).unwrap().unwrap().rate, [0.0; 3]);
    }

    #[test]
    fn batched_xm6_reports_use_the_advertised_interval() {
        let field = [
            0x0a, 0x0e, 0x03, 0x15, 0x00, 0x25, 0x3f, 0x35, 0x28, 0x45, 0x29, 0x75, 0x06, 0x95,
            0x01, 0x66, 0x01, 0x10, 0x55, 0x0d, 0xb1, 0x02,
        ];
        let period = report_period(&field).unwrap();
        assert!((period - 0.040).abs() < 1e-9);
        let mut decoder = Decoder::new(period);
        let decode = |x| Packet::decode(&report(x, 0)).unwrap();
        decoder.sample(decode(0), 0.0);
        let a = decoder.sample(decode(256), 0.08).unwrap().unwrap();
        let b = decoder.sample(decode(512), 0.08).unwrap().unwrap();
        let rate = 256.0 * std::f64::consts::PI / 32767.0 / 0.040;
        assert!((a.rate[0] - rate).abs() < 1e-9);
        assert!((b.rate[0] - rate).abs() < 1e-9);
        assert!((b.time - a.time - period).abs() < 0.001);
    }
}
