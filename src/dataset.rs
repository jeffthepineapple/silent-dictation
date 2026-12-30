use crate::{
    classifier::{Label, Model, Prediction, Trace},
    motion::Sample,
};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;
pub(crate) type Result<T, E = Box<dyn std::error::Error + Send + Sync>> = std::result::Result<T, E>;
pub(crate) const PAIR_GOAL: usize = 5;
pub(crate) const CONTROLS: [Control; 4] =
    [Control::Idle, Control::Head, Control::Idle, Control::Head];
const DEFAULT_PHRASES: [&str; 6] = [
    "Go ahead",
    "Stand by",
    "Say again",
    "All clear",
    "Copy that",
    "On my way",
];

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Phrase {
    pub id: Uuid,
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Control {
    Idle,
    Head,
}

impl Control {
    pub fn title(self) -> &'static str {
        match self {
            Self::Idle => "Stay still",
            Self::Head => "Move your head normally",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Phase {
    Spoken,
    Silent,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pair {
    pub phrase: Uuid,
    pub index: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Target {
    Pair(Pair, Phase),
    Control(usize),
    Practice,
    Trial { evaluation: Uuid, index: usize },
}

impl Target {
    pub fn spoken(self) -> bool {
        matches!(self, Self::Pair(_, Phase::Spoken))
    }

    fn training_label(self) -> Option<Label> {
        match self {
            Self::Pair(pair, phase) => Some(Label::Phrase {
                id: pair.phrase,
                pair: pair.index,
                silent: phase == Phase::Silent,
            }),
            Self::Control(index) => CONTROLS.get(index).copied().map(Label::Control),
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Transcript {
    Pending,
    Text(String),
    Failed(String),
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Take {
    pub id: Uuid,
    pub target: Target,
    pub title: String,
    pub device: String,
    pub recorded_at_unix: u64,
    pub duration: f64,
    pub sample_count: usize,
    pub hz: f64,
    pub audio_start_offset: Option<f64>,
    pub transcript: Option<Transcript>,
    pub superseded_by: Option<Uuid>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Trial {
    Phrase(Phrase),
    Control(Control),
}

impl Trial {
    pub fn title(&self) -> &str {
        match self {
            Self::Phrase(phrase) => &phrase.text,
            Self::Control(kind) => kind.title(),
        }
    }

    pub fn expected(&self) -> Option<Uuid> {
        match self {
            Self::Phrase(phrase) => Some(phrase.id),
            Self::Control(_) => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelSpec {
    pub training: Vec<Uuid>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct TrialResult {
    pub take: Uuid,
    pub spoken: Prediction,
    pub combined: Prediction,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Evaluation {
    pub id: Uuid,
    pub model: ModelSpec,
    pub trials: Vec<Trial>,
    pub results: Vec<TrialResult>,
}

impl Evaluation {
    pub fn next(&self) -> Option<&Trial> {
        self.trials.get(self.results.len())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Dataset {
    version: u8,
    pub phrases: Vec<Phrase>,
    pub takes: Vec<Take>,
    pub evaluations: Vec<Evaluation>,
    pub model: Option<ModelSpec>,
    #[serde(default)]
    pub microphone: Option<String>,
}

impl Default for Dataset {
    fn default() -> Self {
        Self {
            version: 1,
            phrases: DEFAULT_PHRASES
                .map(|text| Phrase {
                    id: Uuid::new_v4(),
                    text: text.into(),
                })
                .to_vec(),
            takes: Vec::new(),
            evaluations: Vec::new(),
            model: None,
            microphone: None,
        }
    }
}

impl Dataset {
    pub fn take(&self, target: Target) -> Option<&Take> {
        self.takes
            .iter()
            .rev()
            .find(|t| t.superseded_by.is_none() && t.target == target)
    }

    pub fn latest_spoken_pair(&self) -> Option<Pair> {
        self.takes.iter().rev().find_map(|take| match take.target {
            Target::Pair(pair, Phase::Spoken)
                if take.superseded_by.is_none()
                    && self.phrases.iter().any(|phrase| phrase.id == pair.phrase) =>
            {
                Some(pair)
            }
            _ => None,
        })
    }

    pub fn complete(&self, pair: Pair) -> bool {
        self.take(Target::Pair(pair, Phase::Spoken)).is_some()
            && self.take(Target::Pair(pair, Phase::Silent)).is_some()
    }

    pub fn pair_count(&self, phrase: Uuid) -> usize {
        (1..=PAIR_GOAL)
            .filter(|&index| self.complete(Pair { phrase, index }))
            .count()
    }

    pub fn paired_phrases(&self) -> usize {
        self.phrases
            .iter()
            .filter(|p| self.pair_count(p.id) > 0)
            .count()
    }

    pub fn next_pair(&self, phrase: Uuid) -> Option<Pair> {
        (1..=PAIR_GOAL)
            .map(|index| Pair { phrase, index })
            .find(|&p| !self.complete(p))
    }

    pub fn next_phase(&self, pair: Pair) -> Phase {
        if self.take(Target::Pair(pair, Phase::Spoken)).is_some() {
            Phase::Silent
        } else {
            Phase::Spoken
        }
    }

    pub fn next_collection(&self) -> Option<Target> {
        self.phrases
            .iter()
            .find_map(|p| self.next_pair(p.id))
            .map(|p| Target::Pair(p, self.next_phase(p)))
            .or_else(|| {
                (0..CONTROLS.len())
                    .map(Target::Control)
                    .find(|&t| self.take(t).is_none())
            })
    }

    pub fn edit_phrases(&mut self, inputs: &[String]) -> Result<()> {
        let values: Vec<_> = inputs.iter().map(|s| s.trim()).collect();
        if values.len() != DEFAULT_PHRASES.len()
            || values
                .iter()
                .any(|s| s.is_empty() || s.chars().count() > 80)
        {
            return Err("Enter six distinct phrases of 1 to 80 characters.".into());
        }
        let mut keys: Vec<_> = values.iter().map(|s| s.to_lowercase()).collect();
        keys.sort_unstable();
        keys.dedup();
        if keys.len() != values.len() {
            return Err("Enter six distinct phrases.".into());
        }
        for (phrase, text) in self.phrases.iter_mut().zip(values) {
            if phrase.text != text {
                *phrase = Phrase {
                    id: Uuid::new_v4(),
                    text: text.to_owned(),
                };
            }
        }
        Ok(())
    }

    pub fn training(&self) -> ModelSpec {
        let mut training = Vec::new();
        for phrase in &self.phrases {
            for index in 1..=PAIR_GOAL {
                let pair = Pair {
                    phrase: phrase.id,
                    index,
                };
                if let (Some(a), Some(b)) = (
                    self.take(Target::Pair(pair, Phase::Spoken)),
                    self.take(Target::Pair(pair, Phase::Silent)),
                ) {
                    training.extend([a.id, b.id]);
                }
            }
        }
        training.extend(
            (0..CONTROLS.len()).filter_map(|i| self.take(Target::Control(i)).map(|t| t.id)),
        );
        ModelSpec { training }
    }

    pub fn active_evaluation(&self) -> Option<&Evaluation> {
        self.evaluations
            .last()
            .filter(|round| round.next().is_some())
    }

    pub fn begin_evaluation(&mut self, model: ModelSpec) {
        let mut trials: Vec<_> = self
            .phrases
            .iter()
            .flat_map(|p| [Trial::Phrase(p.clone()), Trial::Phrase(p.clone())])
            .chain(CONTROLS.map(Trial::Control))
            .collect();
        trials.shuffle(&mut rand::rng());
        self.evaluations.push(Evaluation {
            id: Uuid::new_v4(),
            model,
            trials,
            results: Vec::new(),
        });
    }
}

pub(crate) struct Store {
    pub root: PathBuf,
    _lock: File,
}

impl Store {
    pub fn open(root: PathBuf) -> Result<(Self, Dataset)> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join("recordings"))?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join("session.lock"))?;
        lock.try_lock().map_err(|e| {
            format!(
                "Cannot lock {}. Close any other Silent Dictation window. {e}",
                root.display()
            )
        })?;
        let store = Self { root, _lock: lock };
        let data: Dataset = match File::open(store.root.join("dataset.json")) {
            Ok(file) => serde_json::from_reader(BufReader::new(file))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let dataset = Dataset::default();
                store.save(&dataset)?;
                dataset
            }
            Err(e) => return Err(e.into()),
        };
        if data.version != 1 || data.phrases.len() != DEFAULT_PHRASES.len() {
            return Err(
                "This dataset is not a supported Sony dataset. Choose a separate directory.".into(),
            );
        }
        Ok((store, data))
    }

    pub fn save(&self, dataset: &Dataset) -> Result<()> {
        save_json(&self.root.join("dataset.json"), dataset)
    }

    pub fn recordings(&self) -> PathBuf {
        self.root.join("recordings")
    }

    pub fn audio_path(&self, id: Uuid) -> PathBuf {
        self.recordings().join(format!("{id}.wav"))
    }

    fn motion_path(&self, id: Uuid) -> PathBuf {
        self.recordings().join(format!("{id}.motion.json"))
    }

    pub fn write_motion(&self, id: Uuid, samples: &[Sample]) -> Result<()> {
        save_json(&self.motion_path(id), samples)
    }

    pub fn remove_take_files(&self, id: Uuid) {
        let _ = fs::remove_file(self.motion_path(id));
        let _ = fs::remove_file(self.audio_path(id));
    }

    pub fn model_input(&self, dataset: &Dataset, spec: &ModelSpec) -> Result<Vec<(Uuid, Label)>> {
        spec.training
            .iter()
            .map(|&id| {
                let label = dataset
                    .takes
                    .iter()
                    .find(|take| take.id == id)
                    .and_then(|take| take.target.training_label())
                    .ok_or("A saved model refers to a missing training take.")?;
                Ok((id, label))
            })
            .collect()
    }

    pub fn model(&self, dataset: &Dataset, spec: &ModelSpec) -> Result<Model> {
        build_model(&self.recordings(), &self.model_input(dataset, spec)?)
    }
}

pub(crate) fn build_model(recordings: &Path, input: &[(Uuid, Label)]) -> Result<Model> {
    let examples = input
        .iter()
        .map(|(id, label)| {
            let samples: Vec<Sample> = read_json(&recordings.join(format!("{id}.motion.json")))?;
            let trace = Trace::from_samples(&samples).ok_or_else(|| {
                format!("Training take {id} has incomplete motion. Record it again.")
            })?;
            Ok((*label, trace))
        })
        .collect::<Result<Vec<_>>>()?;
    Model::train(examples)
        .ok_or_else(|| "Finish a pair for at least two phrases before training.".into())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
}

fn save_json(path: &Path, value: &(impl Serialize + ?Sized)) -> Result<()> {
    let parent = path.parent().expect("dataset file has a parent directory");
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    let mut writer = BufWriter::new(file.as_file_mut());
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    drop(writer);
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
