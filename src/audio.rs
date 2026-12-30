use crate::dataset::Result;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
struct PulseSource {
    name: String,
    description: String,
    properties: BTreeMap<String, String>,
}

impl PulseSource {
    fn local_microphone(&self) -> bool {
        self.properties
            .get("device.api")
            .is_some_and(|api| api == "alsa")
            && !self.name.ends_with(".monitor")
            && self
                .properties
                .get("device.class")
                .is_none_or(|class| class != "monitor")
    }

    fn priority(&self) -> u32 {
        self.properties
            .get("priority.session")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }
}

fn select_microphone<'a>(
    sources: &'a [PulseSource],
    preferred: Option<&str>,
    default: &str,
) -> Result<&'a PulseSource> {
    let local = || sources.iter().filter(|source| source.local_microphone());
    if let Some(name) = preferred {
        return local().find(|source| source.name == name).ok_or_else(|| {
            format!("Microphone {name} is not an available built-in or USB input. Open Microphone to choose a connected input.").into()
        });
    }
    local().find(|source| source.name == default).or_else(|| local().max_by_key(|source| source.priority()))
        .ok_or_else(|| "No built-in or USB microphone found. Connect one for spoken takes. The Bluetooth microphone stays off during motion tracking.".into())
}

fn pactl(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("pactl")
        .args(args)
        .output()
        .map_err(|e| format!("Cannot list microphones with pactl: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot query the PulseAudio microphone list: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(output.stdout)
}

fn pulse_sources() -> Result<Vec<PulseSource>> {
    Ok(serde_json::from_slice(&pactl(&[
        "-f", "json", "list", "sources",
    ])?)?)
}

pub(crate) struct MicrophoneInput {
    pub name: String,
    pub description: String,
}

pub(crate) fn microphone_inputs() -> Result<Vec<MicrophoneInput>> {
    let mut inputs: Vec<_> = pulse_sources()?
        .into_iter()
        .filter(PulseSource::local_microphone)
        .map(|source| MicrophoneInput {
            name: source.name,
            description: source.description,
        })
        .collect();
    inputs.sort_unstable_by(|left, right| {
        left.description
            .cmp(&right.description)
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(inputs)
}

pub(crate) struct Microphone {
    child: ManagedChild,
    wav: tempfile::NamedTempFile,
    log: File,
    source: String,
}

impl Microphone {
    pub fn start(recordings: &Path, selection: Option<&str>) -> Result<Self> {
        let sources = pulse_sources()?;
        let configured = env::var("SILENT_DICTATION_MICROPHONE").ok();
        let preferred = selection.or(configured.as_deref());
        let default = if preferred.is_none() {
            String::from_utf8(pactl(&["get-default-source"])?)?
        } else {
            String::new()
        };
        let source = select_microphone(&sources, preferred, default.trim())?;
        let wav = tempfile::Builder::new()
            .suffix(".wav")
            .tempfile_in(recordings)?;
        let log = tempfile::tempfile()?;
        let child = Command::new("ffmpeg")
            .env("PULSE_PROP", "node.dont-fallback=true node.dont-move=true")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "pulse",
                "-stream_name",
                "Silent Dictation",
                "-i",
                &source.name,
                "-ac",
                "1",
                "-ar",
                "16000",
                "-c:a",
                "pcm_s16le",
                "-f",
                "wav",
            ])
            .arg(wav.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log.try_clone()?)
            .spawn()
            .map_err(|e| format!("Cannot start FFmpeg microphone capture: {e}"))?;
        Ok(Self {
            child: ManagedChild(child),
            wav,
            log,
            source: source.description.clone(),
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn finish(self, output: &Path) -> Result<()> {
        let Self {
            mut child,
            wav,
            log,
            source,
        } = self;
        if let Some(mut input) = child.0.stdin.take() {
            let _ = input.write_all(b"q\n");
        }
        match wait_for(&mut child.0, Duration::from_secs(4)) {
            Ok(true) => {}
            Ok(false) => return Err(format!("Microphone capture failed. {}", detail(&log)?).into()),
            Err(e) => return Err(format!("Microphone did not close the recording: {e}").into()),
        }
        let reader = hound::WavReader::open(wav.path())?;
        let spec = reader.spec();
        if reader.duration() < 1600
            || spec.channels != 1
            || spec.sample_rate != 16_000
            || spec.bits_per_sample != 16
            || spec.sample_format != hound::SampleFormat::Int
        {
            return Err(format!("The microphone ({source}) did not save usable 16 kHz audio. Check the input and redo the spoken take.").into());
        }
        wav.as_file().sync_all()?;
        wav.persist_noclobber(output)?;
        Ok(())
    }
}

struct ManagedChild(Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        stop(&mut self.0);
    }
}

pub(crate) struct Playback {
    cancel: Option<Sender<()>>,
    complete: Receiver<Result<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Playback {
    pub fn start(path: &Path, wake: cpui::Waker) -> Result<Self> {
        let log = tempfile::tempfile()?;
        let mut child = ManagedChild(
            Command::new("paplay")
                .arg("--stream-name=Silent Dictation playback")
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log.try_clone()?)
                .spawn()
                .map_err(|e| format!("Cannot play the take with paplay: {e}"))?,
        );
        let (cancel, stop) = mpsc::channel();
        let (finished, complete) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = (|| {
                loop {
                    if let Some(status) = child.0.try_wait()? {
                        return if status.success() {
                            Ok(())
                        } else {
                            Err(format!("Could not play the take. {}", detail(&log)?).into())
                        };
                    }
                    if stop.recv_timeout(Duration::from_millis(25))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        return Ok(());
                    }
                }
            })();
            drop(child);
            let _ = finished.send(result);
            wake.wake();
        });
        Ok(Self {
            cancel: Some(cancel),
            complete,
            worker: Some(worker),
        })
    }

    pub fn result(&self) -> Option<Result<()>> {
        match self.complete.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("Playback stopped unexpectedly.".into()))
            }
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.cancel.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Whistle {
    python: PathBuf,
    weights: PathBuf,
}

impl Whistle {
    pub fn installed() -> Option<Self> {
        let home = env::var_os("HOME").map(PathBuf::from);
        let find = |key, relative| {
            env::var_os(key).map(PathBuf::from).or_else(|| {
                home.as_ref()
                    .map(|path| path.join("dev/memo-agent/state").join(relative))
            })
        };
        let python = find(
            "SILENT_DICTATION_WHISTLE_PYTHON",
            "cactus-runtime/bin/python",
        )?;
        let weights = find(
            "SILENT_DICTATION_WHISTLE_WEIGHTS",
            "models/whistle/whistle.cact",
        )?;
        (python.is_file() && weights.is_file()).then_some(Self { python, weights })
    }

    pub fn transcribe(&self, path: &Path) -> Result<String> {
        let output = tempfile::tempfile()?;
        let errors = tempfile::tempfile()?;
        let mut child = Command::new(&self.python)
            .args(["-c", include_str!("../Resources/whistle.py")])
            .args([self.weights.as_path(), path])
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(errors.try_clone()?)
            .spawn()?;
        let success = wait_for(&mut child, Duration::from_secs(25));
        if success.is_err() {
            stop(&mut child);
        }
        if !success? {
            return Err(format!("Whistle failed. {}", detail(&errors)?).into());
        }
        let text = detail(&output)?
            .lines()
            .rev()
            .find_map(|line| {
                let data: serde_json::Value = serde_json::from_str(line).ok()?;
                Some(data.get("text")?.as_str()?.trim().to_owned())
            })
            .ok_or("Whistle returned no transcript field.")?;
        Ok(text)
    }
}

fn detail(file: &File) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = file;
    let start = file.metadata()?.len().saturating_sub(16 * 1024);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(16 * 1024).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn wait_for(child: &mut Child, limit: Duration) -> std::io::Result<bool> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if start.elapsed() >= limit {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn stop(child: &mut Child) {
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_default_and_monitors_do_not_route_audio_to_the_headset() {
        let sources: Vec<PulseSource> = serde_json::from_str(r#"[
            {"name":"bluez_input.xm6","description":"XM6","properties":{"device.api":"bluez5","priority.session":"4000"}},
            {"name":"alsa_output.local.monitor","description":"Monitor","properties":{"device.api":"alsa","device.class":"monitor","priority.session":"3000"}},
            {"name":"alsa_input.pci","description":"Laptop","properties":{"device.api":"alsa","priority.session":"1000"}},
            {"name":"alsa_input.usb","description":"USB","properties":{"device.api":"alsa","priority.session":"2000"}}
        ]"#).unwrap();
        let choose = |preferred, default| {
            select_microphone(&sources, preferred, default).map(|source| source.name.as_str())
        };
        assert_eq!(choose(None, "bluez_input.xm6").unwrap(), "alsa_input.usb");
        assert_eq!(choose(None, "alsa_input.pci").unwrap(), "alsa_input.pci");
        assert_eq!(
            choose(Some("alsa_input.pci"), "bluez_input.xm6").unwrap(),
            "alsa_input.pci"
        );
        assert!(choose(Some("bluez_input.xm6"), "alsa_input.pci").is_err());
        assert!(select_microphone(&sources[..2], None, "bluez_input.xm6").is_err());
    }
}
