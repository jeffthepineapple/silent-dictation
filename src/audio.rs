use crate::dataset::Result;
use std::{
    env,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) struct Microphone {
    child: ManagedChild,
    wav: tempfile::NamedTempFile,
    log: File,
}

impl Microphone {
    pub fn start(recordings: &Path) -> Result<Self> {
        let wav = tempfile::Builder::new()
            .suffix(".wav")
            .tempfile_in(recordings)?;
        let log = tempfile::tempfile()?;
        let child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "pulse",
                "-i",
                "default",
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
        })
    }

    pub fn finish(self, output: &Path) -> Result<()> {
        let Self {
            mut child,
            wav,
            log,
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
            return Err("The default microphone did not save usable 16 kHz audio. Check the input and redo the spoken take.".into());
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
