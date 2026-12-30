use crate::{
    audio::{self, Microphone, MicrophoneInput, Playback, Whistle},
    classifier::{Model, Prediction, Trace},
    dataset::{
        self, Dataset, ModelSpec, Phase, Result, Store, Take, Target, Transcript, TrialResult,
    },
    motion::{self, Event, Feed, Sample},
};
use cpui::Waker;
use std::{
    collections::VecDeque,
    ffi::CString,
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{self, Receiver},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(crate) struct Session {
    pub data: Dataset,
    pub store: Store,
    pub collection: Option<Target>,
    pub notice: Option<String>,
    pub practice: Option<Prediction>,
    pub motion: VecDeque<Sample>,
    pub headset: Option<String>,
    pub motion_status: String,
    pub microphones: Option<Result<Vec<MicrophoneInput>>>,
    microphone_scan: Option<Receiver<Result<Vec<MicrophoneInput>>>>,
    playback: Option<(Uuid, Playback)>,
    feed: Option<Feed>,
    capture: Option<Capture>,
    current_model: Option<Rc<Model>>,
    evaluation_model: Option<Rc<Model>>,
    job: Option<Receiver<Result<Done>>>,
    pub whistle: Option<Whistle>,
    pending_transcript: Option<(Uuid, Receiver<Result<String>>)>,
}

struct Capture {
    target: Target,
    title: String,
    device: String,
    started: f64,
    wall: SystemTime,
    microphone: Option<Microphone>,
    microphone_requested_at: Option<f64>,
    samples: Vec<Sample>,
}

enum Done {
    Training(ModelSpec, Model),
    Spoken(Take, Vec<Sample>),
}

impl Session {
    pub fn open(root: PathBuf) -> Result<Self> {
        let (store, data) = Store::open(root)?;
        let mut notice = None;
        let current_model = data
            .model
            .as_ref()
            .filter(|spec| **spec == data.training())
            .and_then(|spec| load_model(&store, &data, spec, &mut notice));
        let evaluation_model = data.active_evaluation().and_then(|round| {
            if data.model.as_ref() == Some(&round.model) && current_model.is_some() {
                current_model.clone()
            } else {
                load_model(&store, &data, &round.model, &mut notice)
            }
        });
        Ok(Self {
            collection: data.next_collection(),
            data,
            store,
            notice,
            practice: None,
            motion: VecDeque::new(),
            headset: None,
            motion_status: "Looking for a Sony headset…".into(),
            microphones: None,
            microphone_scan: None,
            playback: None,
            feed: None,
            capture: None,
            current_model,
            evaluation_model,
            job: None,
            whistle: Whistle::installed(),
            pending_transcript: None,
        })
    }

    pub fn start_feed(&mut self, path: Option<CString>, wake: Waker) {
        if self.feed.is_none() {
            self.feed = Some(motion::start(path, wake));
        }
    }

    pub fn reconnect(&mut self) {
        self.interrupt("Head tracker restarted. Record this take again.");
        self.headset = None;
        self.motion_status = "Looking for a Sony headset…".into();
        if let Some(feed) = &self.feed {
            for _ in feed.events.try_iter() {}
            let _ = feed.rescan.try_send(());
        }
    }

    pub fn update(&mut self, wake: Waker) {
        while let Some(event) = self
            .feed
            .as_ref()
            .and_then(|feed| feed.events.try_recv().ok())
        {
            match event {
                Event::Waiting(message) => {
                    self.interrupt("The headset disconnected. Record this take again.");
                    self.headset = None;
                    self.motion_status = message;
                }
                Event::Connected(name) => {
                    self.interrupt("Head tracker restarted. Record this take again.");
                    self.headset = Some(name);
                    self.motion_status = "Waiting for continuous motion reports…".into();
                }
                Event::Break => self.interrupt("The headset motion reference changed or samples stopped. Record this take again."),
                Event::Sample(sample) => {
                    self.motion.push_back(sample);
                    while self.motion.front().is_some_and(|s| sample.time - s.time > 3.0) { self.motion.pop_front(); }
                    if let Some(capture) = &mut self.capture && sample.time >= capture.started {
                        capture.samples.push(sample);
                        if sample.time - capture.started >= 12.0 { self.finish(wake.clone()); }
                    }
                }
            }
        }
        if let Some(result) = poll(&mut self.job) {
            let saved = match result {
                Ok(Done::Spoken(take, samples)) => self.save_take(take, &samples),
                Ok(Done::Training(spec, model)) => self.save_model(spec, model),
                Err(e) => Err(e),
            };
            if let Err(e) = saved {
                self.notice = Some(e.to_string());
            }
        }
        if let Some(result) = poll(&mut self.microphone_scan) {
            self.microphones = Some(result);
        }
        if let Some(result) = self
            .playback
            .as_ref()
            .and_then(|(_, player)| player.result())
        {
            self.playback = None;
            if let Err(e) = result {
                self.notice = Some(e.to_string());
            }
        }
        if let Some((id, rx)) = self.pending_transcript.take() {
            match rx.try_recv() {
                Ok(result) => self.save_transcript(id, result),
                Err(mpsc::TryRecvError::Empty) => self.pending_transcript = Some((id, rx)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.save_transcript(id, Err("Whistle worker stopped.".into()))
                }
            }
        }
        if self.pending_transcript.is_none()
            && let Some(runtime) = self.whistle.clone()
            && let Some(take) = self.data.takes.iter().find(|t| {
                t.superseded_by.is_none() && matches!(t.transcript, Some(Transcript::Pending))
            })
        {
            let path = self.store.audio_path(take.id);
            self.pending_transcript =
                Some((take.id, background(wake, move || runtime.transcribe(&path))));
        }
    }

    pub fn live_hz(&self) -> Option<f64> {
        self.headset.as_ref()?;
        rate(
            self.motion.len(),
            self.motion.front()?.time,
            self.motion.back()?.time,
        )
    }

    pub fn recording(&self) -> bool {
        self.capture.is_some()
    }
    pub fn saving(&self) -> bool {
        self.job.is_some()
    }
    pub fn busy(&self) -> bool {
        self.recording() || self.saving()
    }
    pub fn model_ready(&self) -> bool {
        self.current_model.is_some()
    }
    pub fn can_train(&self) -> bool {
        !self.busy() && self.data.paired_phrases() >= 2
    }
    pub fn can_evaluate(&self) -> bool {
        !self.busy() && self.model_ready() && self.data.paired_phrases() == self.data.phrases.len()
    }

    pub fn evaluation_target(&self) -> Option<Target> {
        let round = self.data.active_evaluation()?;
        self.evaluation_model.as_ref()?;
        Some(Target::Trial {
            evaluation: round.id,
            index: round.results.len(),
        })
    }

    pub fn title(&self, target: Target) -> Option<&str> {
        match target {
            Target::Pair(pair, _) => self
                .data
                .phrases
                .iter()
                .find(|p| p.id == pair.phrase)
                .map(|p| p.text.as_str()),
            Target::Control(i) => dataset::CONTROLS.get(i).map(|kind| kind.title()),
            Target::Practice => Some("Mouth one of your trained phrases"),
            Target::Trial { evaluation, index } => self
                .data
                .active_evaluation()
                .filter(|r| r.id == evaluation)?
                .trials
                .get(index)
                .map(|t| t.title()),
        }
    }

    pub fn edit_phrases(&mut self, inputs: &[String]) -> Result<()> {
        if self.busy() {
            return Err("Stop the current take before editing phrases.".into());
        }
        let old = self.data.phrases.clone();
        self.data.edit_phrases(inputs)?;
        if let Err(e) = self.store.save(&self.data) {
            self.data.phrases = old;
            return Err(e);
        }
        self.invalidate_model();
        self.collection = self.data.next_collection();
        self.notice = Some("Phrases saved. Earlier takes stay in Local recordings.".into());
        Ok(())
    }

    pub fn press_record(&mut self, target: Option<Target>, wake: Waker) {
        if self.recording() {
            self.finish(wake);
        } else if !self.saving()
            && self.live_hz().is_some()
            && let Some(target) = target
            && let Err(e) = self.begin_take(target)
        {
            self.notice = Some(e.to_string());
        }
    }

    pub fn refresh_microphones(&mut self, wake: Waker) {
        if self.microphone_scan.is_none() {
            self.microphones = None;
            self.microphone_scan = Some(background(wake, audio::microphone_inputs));
        }
    }

    pub fn set_microphone(&mut self, selected: Option<String>) -> Result<()> {
        let old = std::mem::replace(&mut self.data.microphone, selected);
        if let Err(e) = self.store.save(&self.data) {
            self.data.microphone = old;
            return Err(e);
        }
        Ok(())
    }

    pub fn playing(&self, id: Uuid) -> bool {
        self.playback.as_ref().is_some_and(|(take, _)| *take == id)
    }

    pub fn stop_playback(&mut self) {
        self.playback = None;
    }

    pub fn toggle_playback(&mut self, id: Uuid, wake: Waker) {
        let was_playing = self.playing(id);
        self.stop_playback();
        if was_playing || self.busy() {
            return;
        }
        match Playback::start(&self.store.audio_path(id), wake) {
            Ok(player) => {
                self.notice = None;
                self.playback = Some((id, player));
            }
            Err(e) => self.notice = Some(e.to_string()),
        }
    }

    pub fn microphone_name(&self) -> Option<&str> {
        self.capture
            .as_ref()?
            .microphone
            .as_ref()
            .map(Microphone::source)
    }

    fn begin_take(&mut self, target: Target) -> Result<()> {
        self.stop_playback();
        let title = self
            .title(target)
            .ok_or("No recording prompt selected.")?
            .to_owned();
        let device = self
            .headset
            .as_ref()
            .ok_or("No head tracker connected.")?
            .clone();
        let feed = self.feed.as_ref().ok_or("No motion feed.")?;
        let wall = SystemTime::now();
        let started = feed.started.elapsed().as_secs_f64();
        let microphone = if target.spoken() {
            Some(Microphone::start(
                &self.store.recordings(),
                self.data.microphone.as_deref(),
            )?)
        } else {
            None
        };
        self.capture = Some(Capture {
            title,
            target,
            device,
            started,
            wall,
            microphone_requested_at: microphone
                .as_ref()
                .map(|_| feed.started.elapsed().as_secs_f64()),
            microphone,
            samples: Vec::new(),
        });
        self.practice = None;
        self.notice = None;
        Ok(())
    }

    pub fn cancel(&mut self) {
        if self.capture.take().is_some() {
            self.notice = Some("Take canceled. Nothing was saved.".into());
        }
    }

    fn interrupt(&mut self, message: &str) {
        self.motion.clear();
        if self.capture.take().is_some() {
            self.notice = Some(message.into());
        }
    }

    fn finish(&mut self, wake: Waker) {
        let Some(capture) = self.capture.take() else {
            return;
        };
        let samples = capture.samples;
        if Trace::from_samples(&samples).is_none() {
            self.notice = Some(
                "Not enough continuous motion. Record for at least half a second and try again."
                    .into(),
            );
            return;
        }
        let first = samples[0].time;
        let last = samples[samples.len() - 1].time;
        let take = Take {
            id: Uuid::new_v4(),
            target: capture.target,
            title: capture.title,
            device: capture.device,
            recorded_at_unix: capture
                .wall
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            duration: last - first,
            sample_count: samples.len(),
            hz: rate(samples.len(), first, last).unwrap(),
            audio_start_offset: capture.microphone_requested_at.map(|time| time - first),
            transcript: capture.target.spoken().then_some(Transcript::Pending),
            superseded_by: None,
        };
        if let Some(mic) = capture.microphone {
            let output = self.store.audio_path(take.id);
            self.job = Some(background(wake, move || {
                mic.finish(&output)?;
                Ok(Done::Spoken(take, samples))
            }));
        } else if let Err(e) = self.save_take(take, &samples) {
            self.notice = Some(e.to_string());
        }
    }

    fn save_take(&mut self, take: Take, samples: &[Sample]) -> Result<()> {
        let id = take.id;
        let result = self.commit_take(take, samples);
        if result.is_err() {
            self.store.remove_take_files(id);
        }
        result
    }

    fn commit_take(&mut self, take: Take, samples: &[Sample]) -> Result<()> {
        let target = take.target;
        let trace = Trace::from_samples(samples).ok_or("Recording has incomplete motion.")?;
        let trial_result = match target {
            Target::Trial { evaluation, index } => {
                self.data
                    .active_evaluation()
                    .filter(|r| r.id == evaluation && r.results.len() == index)
                    .ok_or("Evaluation prompt changed before the trial was saved.")?;
                let model = self
                    .evaluation_model
                    .as_ref()
                    .ok_or("Evaluation model is missing.")?;
                Some(TrialResult {
                    take: take.id,
                    spoken: model.predict(&trace, false),
                    combined: model.predict(&trace, true),
                })
            }
            _ => None,
        };
        self.store.write_motion(take.id, samples)?;
        let prior = match target {
            Target::Pair(..) | Target::Control(_) => self
                .data
                .takes
                .iter()
                .rposition(|t| t.target == target && t.superseded_by.is_none()),
            _ => None,
        };
        if let Some(prior) = prior {
            self.data.takes[prior].superseded_by = Some(take.id);
        }
        let trial = trial_result.is_some();
        if let Some(result) = trial_result {
            self.data
                .evaluations
                .last_mut()
                .unwrap()
                .results
                .push(result);
        }
        self.data.takes.push(take);
        if let Err(e) = self.store.save(&self.data) {
            self.data.takes.pop();
            if let Some(prior) = prior {
                self.data.takes[prior].superseded_by = None;
            }
            if trial {
                self.data.evaluations.last_mut().unwrap().results.pop();
            }
            return Err(e);
        }
        match target {
            Target::Pair(pair, Phase::Spoken)
                if self.data.take(Target::Pair(pair, Phase::Silent)).is_none() =>
            {
                self.collection = Some(Target::Pair(pair, Phase::Silent));
                self.invalidate_model();
            }
            Target::Pair(..) | Target::Control(_) => {
                self.collection = self.data.next_collection();
                self.invalidate_model();
            }
            Target::Practice => {
                self.practice = self.current_model.as_ref().map(|m| m.predict(&trace, true))
            }
            Target::Trial { .. } if self.data.active_evaluation().is_none() => {
                self.evaluation_model = None
            }
            _ => {}
        }
        self.notice = Some("Take saved.".into());
        Ok(())
    }

    fn invalidate_model(&mut self) {
        if self.current_model.is_some() && self.data.model.as_ref() != Some(&self.data.training()) {
            self.current_model = None;
            self.practice = None;
        }
    }

    pub fn train(&mut self, wake: Waker) -> Result<()> {
        if !self.can_train() {
            return Err("Finish a pair for at least two phrases before training.".into());
        }
        let spec = self.data.training();
        let input = self.store.model_input(&self.data, &spec)?;
        let recordings = self.store.recordings();
        self.notice = Some("Training both motion models…".into());
        self.job = Some(background(wake, move || {
            let model = dataset::build_model(&recordings, &input)?;
            Ok(Done::Training(spec, model))
        }));
        Ok(())
    }

    fn save_model(&mut self, spec: ModelSpec, model: Model) -> Result<()> {
        let old = self.data.model.replace(spec);
        if let Err(e) = self.store.save(&self.data) {
            self.data.model = old;
            return Err(e);
        }
        self.current_model = Some(Rc::new(model));
        self.practice = None;
        self.notice = Some("Spoken-only and combined models trained.".into());
        Ok(())
    }

    pub fn begin_evaluation(&mut self) -> Result<()> {
        if !self.can_evaluate() || self.data.active_evaluation().is_some() {
            return Err("Train all six phrases before starting a new evaluation.".into());
        }
        let spec = self.data.model.clone().ok_or("Train a model first.")?;
        self.data.begin_evaluation(spec);
        if let Err(e) = self.store.save(&self.data) {
            self.data.evaluations.pop();
            return Err(e);
        }
        self.evaluation_model = self.current_model.clone();
        self.notice = None;
        Ok(())
    }

    pub fn retry_transcript(&mut self, id: Uuid) {
        self.whistle = Whistle::installed();
        if self.whistle.is_some() {
            self.set_transcript(id, Transcript::Pending);
        } else {
            self.notice = Some(
                "Local Whistle runtime or weights not found. The spoken WAV is still saved.".into(),
            );
        }
    }

    fn save_transcript(&mut self, id: Uuid, result: Result<String>) {
        self.set_transcript(
            id,
            match result {
                Ok(text) => Transcript::Text(text),
                Err(e) => Transcript::Failed(e.to_string()),
            },
        );
    }

    fn set_transcript(&mut self, id: Uuid, transcript: Transcript) {
        if let Some(index) = self.data.takes.iter().position(|take| take.id == id) {
            let old = self.data.takes[index].transcript.replace(transcript);
            if let Err(e) = self.store.save(&self.data) {
                self.data.takes[index].transcript = old;
                self.whistle = None;
                self.notice = Some(format!("Could not save the Whistle transcript: {e}"));
            }
        }
    }
}

fn load_model(
    store: &Store,
    data: &Dataset,
    spec: &ModelSpec,
    notice: &mut Option<String>,
) -> Option<Rc<Model>> {
    match store.model(data, spec) {
        Ok(model) => Some(Rc::new(model)),
        Err(e) => {
            *notice = Some(format!("Could not load saved model: {e}"));
            None
        }
    }
}

fn rate(count: usize, first: f64, last: f64) -> Option<f64> {
    (count >= 2 && last > first).then(|| (count - 1) as f64 / (last - first))
}

fn background<T: Send + 'static>(
    wake: Waker,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Receiver<Result<T>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(work());
        wake.wake();
    });
    rx
}

fn poll<T>(job: &mut Option<Receiver<Result<T>>>) -> Option<Result<T>> {
    let result = match job.as_ref()?.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => Err("Background operation stopped.".into()),
    };
    *job = None;
    Some(result)
}
