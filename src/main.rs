mod audio;
mod classifier;
mod dataset;
mod motion;
mod session;

use classifier::Prediction;
use cpui::{App, Color, Key, Options, Sizing, Tone, Ui};
use dataset::{CONTROLS, Dataset, PAIR_GOAL, Pair, Phase, Target, Transcript};
use session::Session;
use std::{
    env,
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::{Command, ExitCode},
};

const MICROPHONE_DIALOG: &str = "microphone-input";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Silent Dictation: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> dataset::Result<()> {
    let mut args = env::args_os().skip(1);
    let mut device = None;
    let mut directory = None;
    let mut probe = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!(
                    "Usage: silent-dictation [--device /dev/hidrawN] [--data-dir PATH] [--probe]\n\n--probe  Read headset motion for five seconds without opening the UI or microphone."
                );
                return Ok(());
            }
            Some("--device") => {
                device = Some(CString::new(
                    args.next()
                        .ok_or("--device needs a hidraw path")?
                        .as_bytes(),
                )?)
            }
            Some("--data-dir") => {
                directory = Some(PathBuf::from(args.next().ok_or("--data-dir needs a path")?))
            }
            Some("--probe") => probe = true,
            _ => {
                return Err(
                    format!("Unknown argument {}. Use --help.", arg.to_string_lossy()).into(),
                );
            }
        }
    }
    if probe {
        return motion::probe(device.as_deref()).map_err(Into::into);
    }
    let root = directory
        .or_else(|| {
            env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| {
                    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
                })
                .map(|p| p.join("silent-dictation"))
        })
        .ok_or("Set HOME or pass --data-dir.")?;
    let session = Session::open(root)?;
    cpui::run(
        Options::new("Silent Dictation")
            .size(1040, 760)
            .min_size(660, 560),
        Desktop {
            session,
            device,
            page: Page::Collect,
            edits: None,
            review: None,
            focus_record: false,
            show_motion: true,
        },
    )
    .map_err(|e| e.to_string().into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Collect,
    Practice,
    Evaluate,
}

struct Desktop {
    session: Session,
    device: Option<CString>,
    page: Page,
    edits: Option<Vec<String>>,
    review: Option<Pair>,
    focus_record: bool,
    show_motion: bool,
}

impl App for Desktop {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let wake = ui.waker();
        self.session.start_feed(self.device.take(), wake.clone());
        self.session.update(wake.clone());
        ui.column().fill().gap(12).p(22).children(|ui| {
            self.header(ui);
            let split = self.show_motion && ui.window_size().0 >= 910.0;
            let target = self.target();
            if split {
                ui.row().fill().gap(18).items_start().children(|ui| {
                    ui.scroll()
                        .fill()
                        .gap(14)
                        .children(|ui| self.workspace(ui, target));
                    ui.column()
                        .w(380)
                        .children(|ui| live_motion(ui, &self.session));
                });
            } else {
                ui.scroll().fill().gap(14).children(|ui| {
                    if self.show_motion {
                        live_motion(ui, &self.session);
                    }
                    self.workspace(ui, target);
                });
            }
        });
        self.microphone_dialog(ui);
        if ui.is_dialog_open(MICROPHONE_DIALOG) {
            return;
        }
        if ui.key_pressed(Key::Escape) {
            if self.edits.is_some() {
                self.edits = None;
            } else if self.session.recording() {
                self.session.cancel();
            }
        } else if ui.action(DesktopAction::Reconnect) {
            self.session.reconnect();
            self.focus_record = true;
        } else {
            let target = self.target();
            let can_record = target.is_some()
                && self.session.live_hz().is_some()
                && !self.session.saving()
                && self.edits.is_none();
            if can_record && (ui.action(DesktopAction::Record) || ui.key_pressed(Key::Space)) {
                self.session.press_record(target, wake);
            }
        }
    }
}

impl Desktop {
    fn target(&self) -> Option<Target> {
        match self.page {
            Page::Collect => self.session.collection,
            Page::Practice => self.session.model_ready().then_some(Target::Practice),
            Page::Evaluate => self.session.evaluation_target(),
        }
    }

    fn header(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().gap(12).children(|ui| {
            ui.column().gap(3).children(|ui| {
                ui.title("Silent Dictation");
                ui.text("Sony headset motion on Linux").muted();
            });
            ui.spacer();
            if ui
                .button(if self.show_motion {
                    "Hide live motion"
                } else {
                    "Show live motion"
                })
                .outline()
                .clicked()
            {
                self.show_motion = !self.show_motion;
            }
            if ui
                .button("Microphone")
                .outline()
                .disabled(self.session.busy())
                .clicked()
            {
                self.session.refresh_microphones(ui.waker());
                ui.open_dialog(MICROPHONE_DIALOG);
            }
            if ui.button("Local recordings").ghost().clicked() {
                match Command::new("xdg-open")
                    .arg(self.session.store.recordings())
                    .spawn()
                {
                    Ok(mut opener) => {
                        std::thread::spawn(move || {
                            let _ = opener.wait();
                        });
                    }
                    Err(e) => {
                        self.session.notice = Some(format!(
                            "Could not open recordings: {e}. {}",
                            self.session.store.recordings().display()
                        ))
                    }
                }
            }
        });
        ui.row().w_fill().gap(12).children(|ui| {
            if ui
                .tabs(
                    &mut self.page,
                    &[
                        (Page::Collect, "Collect"),
                        (Page::Practice, "Try it"),
                        (Page::Evaluate, "Evaluate"),
                    ],
                )
                .disabled(self.session.busy() || self.edits.is_some())
                .changed()
            {
                self.session.stop_playback();
            }
            ui.spacer();
            if let Some(hz) = self.session.live_hz() {
                ui.badge(format_args!("Streaming · {hz:.1} Hz"))
                    .tone(Tone::Success);
            } else {
                ui.badge("No motion stream");
            }
        });
        ui.separator();
    }

    fn microphone_dialog(&mut self, ui: &mut Ui<'_>) {
        let action = ui.dialog(MICROPHONE_DIALOG).title("Microphone")
            .children(|ui| {
                let current = self.session.data.microphone.as_deref();
                let mut selection = current;
                ui.column().w_fill().gap(10).children(|ui| {
                    ui.text("Choose a built-in or USB microphone for spoken takes.");
                    ui.radio(&mut selection, None, "Automatic");
                    match self.session.microphones.as_ref() {
                        Some(Ok(inputs)) => {
                            for input in inputs {
                                ui.key(&input.name, |ui| {
                                    ui.radio(&mut selection, Some(input.name.as_str()), &input.description)
                                        .tooltip(&input.name);
                                });
                            }
                            if inputs.is_empty() {
                                ui.text("No built-in or USB microphones found.").muted();
                            }
                            if current.is_some_and(|name| !inputs.iter().any(|input| input.name == name)) {
                                ui.text("The saved microphone is disconnected. Choose Automatic or a connected input.").muted();
                            }
                        }
                        Some(Err(error)) => { ui.text(error).muted(); }
                        None => { ui.text("Looking for microphones…").muted(); }
                    }
                    ui.text("The Bluetooth microphone stays off to keep Sony motion connected.").muted();
                });
                let (refresh, close) = ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    let refresh = ui.button("Refresh inputs").outline()
                        .disabled(self.session.microphones.is_none()).clicked();
                    let close = ui.button("Done").primary().clicked();
                    (refresh, close)
                });
                ((selection != current).then(|| selection.map(str::to_owned)), refresh, close)
            });
        if let Some((selected, refresh, close)) = action {
            if let Some(selected) = selected
                && let Err(error) = self.session.set_microphone(selected)
            {
                self.session.notice =
                    Some(format!("Could not save the microphone choice: {error}"));
                ui.close_dialog(MICROPHONE_DIALOG);
            }
            if refresh {
                self.session.refresh_microphones(ui.waker());
            }
            if close {
                ui.close_dialog(MICROPHONE_DIALOG);
            }
        }
    }

    fn workspace(&mut self, ui: &mut Ui<'_>, target: Option<Target>) {
        if let Some(notice) = &self.session.notice {
            ui.text(notice).muted();
        }
        if self.edits.is_some() {
            self.phrase_editor(ui);
            return;
        }
        match self.page {
            Page::Collect => {
                if self.review.is_none() {
                    self.recorder(ui, target);
                }
                self.collection(ui);
            }
            Page::Practice => {
                if self.session.model_ready() {
                    self.recorder(ui, target);
                    if let Some(result) = &self.session.practice {
                        ui.card().w_fill().children(|ui| {
                            ui.heading("Recognition result");
                            ui.title(prediction_text(&self.session.data, result));
                            if result.tentative {
                                ui.badge("Best guess");
                            }
                            if let Some(id) = result.alternative
                                && let Some(label) =
                                    self.session.data.phrases.iter().find(|p| p.id == id)
                            {
                                ui.text(format_args!("Also close: {}", label.text)).muted();
                            }
                        });
                    }
                } else {
                    ui.heading("No current motion model");
                    ui.text("Finish pairs for two or more phrases, then choose Train models in Collect.").muted();
                }
            }
            Page::Evaluate => self.evaluation(ui, target),
        }
    }

    fn recorder(&mut self, ui: &mut Ui<'_>, target: Option<Target>) {
        ui.card().w_fill().gap(10).children(|ui| {
            if let Some(target) = target {
                let (label, instruction) = match target {
                    Target::Pair(_, Phase::Spoken) => {
                        ("Spoken take", "Say the phrase once at a natural pace.")
                    }
                    Target::Pair(_, Phase::Silent) => (
                        "Silent take · motion only",
                        "Mouth the same phrase without speaking.",
                    ),
                    Target::Control(_) => (
                        "Training control · motion only",
                        "Keep your mouth relaxed during this take.",
                    ),
                    Target::Practice => (
                        "Practice · motion only",
                        "Pick one phrase and mouth it silently.",
                    ),
                    Target::Trial { .. } => (
                        "Evaluation trial · motion only",
                        "Follow the prompt silently. This take stays out of training.",
                    ),
                };
                ui.text(label).muted();
                ui.title(self.session.title(target).unwrap_or("No recording prompt"));
                ui.text(instruction);
                let replacing = self.session.data.take(target).is_some();
                if replacing {
                    ui.text("The original stays saved until the replacement is saved.")
                        .muted();
                }
                if target.spoken() {
                    if let Some(source) = self.session.microphone_name() {
                        ui.text(format_args!("Microphone: {source}")).muted();
                    } else {
                        ui.text("Built-in or USB microphone. Bluetooth microphone stays off.")
                            .muted();
                    }
                }
                let recording = self.session.recording();
                let live = self.session.live_hz().is_some();
                let pending = self.session.saving();
                ui.row().w_fill().gap(8).children(|ui| {
                    let label = if recording {
                        "Stop and save take"
                    } else if pending {
                        "Working…"
                    } else if replacing {
                        "Record replacement"
                    } else {
                        "Record take"
                    };
                    let record = ui
                        .button(label)
                        .primary()
                        .disabled(!live || pending)
                        .action(DesktopAction::Record)
                        .response();
                    if self.focus_record && live && !pending {
                        ui.focus(&record);
                        self.focus_record = false;
                    }
                    if recording {
                        if ui.button("Cancel take").outline().clicked() {
                            self.session.cancel();
                        }
                        ui.kbd("Esc");
                    } else if live {
                        ui.kbd("Space");
                    }
                });
                if !live {
                    ui.text("Connect a Sony head tracker to record.").muted();
                }
            } else {
                ui.heading("Collection complete");
                ui.text("Review a take below, or train both motion models.")
                    .muted();
            }
        });
    }

    fn collection(&mut self, ui: &mut Ui<'_>) {
        let mut selected = None;
        let mut review = None;
        let active_pair = self.review.or(match self.session.collection {
            Some(Target::Pair(pair, _)) => Some(pair),
            _ => None,
        });
        let reviewed_pair = active_pair
            .filter(|&pair| {
                self.session
                    .data
                    .take(Target::Pair(pair, Phase::Spoken))
                    .is_some()
            })
            .or_else(|| self.session.data.latest_spoken_pair());
        if let Some(pair) = reviewed_pair {
            self.review_pair(ui, pair, &mut selected);
        }
        ui.row().w_fill().gap(8).children(|ui| {
            ui.heading("Phrase pairs");
            ui.spacer();
            if ui
                .button("Edit phrases")
                .ghost()
                .disabled(self.session.busy())
                .clicked()
            {
                self.session.stop_playback();
                self.edits = Some(
                    self.session
                        .data
                        .phrases
                        .iter()
                        .map(|p| p.text.clone())
                        .collect(),
                );
            }
            if ui
                .button("Train models")
                .outline()
                .disabled(!self.session.can_train())
                .clicked()
                && let Err(e) = self.session.train(ui.waker())
            {
                self.session.notice = Some(e.to_string());
            }
        });
        let busy = self.session.busy();
        for phrase in &self.session.data.phrases {
            let count = self.session.data.pair_count(phrase.id);
            let active = active_pair.is_some_and(|pair| pair.phrase == phrase.id);
            ui.key(phrase.id, |ui| {
                ui.row().w_fill().gap(8).children(|ui| {
                    let button = ui.button(&phrase.text).disabled(busy);
                    if (if active {
                        button.outline()
                    } else {
                        button.ghost()
                    })
                    .clicked()
                    {
                        if let Some(pair) = self.session.data.next_pair(phrase.id) {
                            selected = Some(Target::Pair(pair, self.session.data.next_phase(pair)));
                        } else {
                            review = Some(Pair {
                                phrase: phrase.id,
                                index: 1,
                            });
                        }
                    }
                    ui.spacer();
                    ui.text(format_args!("{count}/{PAIR_GOAL}")).mono().muted();
                });
                if active {
                    ui.flow().gap(6).children(|ui| {
                        for index in 1..=PAIR_GOAL {
                            let pair = Pair {
                                phrase: phrase.id,
                                index,
                            };
                            let current = active_pair == Some(pair);
                            let done = self.session.data.complete(pair);
                            let label = if done {
                                format!("{index} ✓")
                            } else {
                                index.to_string()
                            };
                            let button = ui
                                .button(label)
                                .small()
                                .disabled(busy)
                                .tooltip(format!("Pair {index}"));
                            if (if current {
                                button.primary()
                            } else {
                                button.outline()
                            })
                            .clicked()
                            {
                                if done {
                                    review = Some(pair);
                                } else {
                                    selected = Some(Target::Pair(
                                        pair,
                                        self.session.data.next_phase(pair),
                                    ));
                                }
                            }
                        }
                    });
                }
            });
        }
        ui.separator();
        ui.heading("Training controls");
        ui.flow().gap(8).children(|ui| {
            for (index, kind) in CONTROLS.into_iter().enumerate() {
                let target = Target::Control(index);
                let done = self.session.data.take(target).is_some();
                let label = format!(
                    "{} · {}{}",
                    index + 1,
                    kind.title(),
                    if done { " ✓" } else { "" }
                );
                let button = ui.button(label).small().disabled(busy);
                if (if self.session.collection == Some(target) {
                    button.primary()
                } else {
                    button.outline()
                })
                .clicked()
                {
                    selected = Some(target);
                }
            }
        });
        if let Some(pair) = review {
            self.session.stop_playback();
            self.review = Some(pair);
            self.session.collection = None;
            self.session.notice = None;
        } else if let Some(target) = selected {
            self.session.stop_playback();
            self.review = None;
            self.session.collection = Some(target);
            self.session.notice = None;
            self.focus_record = true;
        }
    }

    fn review_pair(&mut self, ui: &mut Ui<'_>, pair: Pair, selected: &mut Option<Target>) {
        let spoken = self.session.data.take(Target::Pair(pair, Phase::Spoken));
        let silent = self.session.data.take(Target::Pair(pair, Phase::Silent));
        let busy = self.session.busy();
        let mut retry = None;
        let mut play = None;
        ui.card().w_fill().gap(8).children(|ui| {
            if let Some(take) = spoken {
                ui.heading(format_args!("Review: {}", take.title));
                ui.text(format_args!("Pair {} · Spoken take", pair.index))
                    .muted();
                match take.transcript.as_ref() {
                    Some(Transcript::Text(text)) if !text.is_empty() => {
                        ui.text(text);
                    }
                    Some(Transcript::Text(_)) => {
                        ui.text("Whistle returned an empty transcript.").muted();
                    }
                    Some(Transcript::Pending) if self.session.whistle.is_some() => {
                        ui.text("Waiting for local Whistle…").muted();
                    }
                    Some(Transcript::Failed(error)) => {
                        ui.text(error).muted();
                        if ui.button("Retry transcript").ghost().clicked() {
                            retry = Some(take.id);
                        }
                    }
                    _ => {}
                }
            }
            ui.flow().gap(8).children(|ui| {
                if let Some(take) = spoken {
                    let playing = self.session.playing(take.id);
                    if ui
                        .button(if playing {
                            "Stop playback"
                        } else {
                            "Play spoken take"
                        })
                        .outline()
                        .disabled(busy)
                        .clicked()
                    {
                        play = Some(take.id);
                    }
                    if ui.button("Redo spoken").ghost().disabled(busy).clicked() {
                        *selected = Some(Target::Pair(pair, Phase::Spoken));
                    }
                }
                if silent.is_some() && ui.button("Redo silent").ghost().disabled(busy).clicked() {
                    *selected = Some(Target::Pair(pair, Phase::Silent));
                }
            });
        });
        if let Some(id) = play {
            self.session.toggle_playback(id, ui.waker());
        }
        if let Some(id) = retry {
            self.session.retry_transcript(id);
        }
    }

    fn phrase_editor(&mut self, ui: &mut Ui<'_>) {
        let Some(edits) = self.edits.as_mut() else {
            return;
        };
        let mut close = false;
        ui.card().w_fill().gap(8).children(|ui| {
            ui.heading("Edit phrases");
            ui.text("A changed phrase gets new pair slots. Its earlier recordings stay on disk.")
                .muted();
            for (i, text) in edits.iter_mut().enumerate() {
                ui.field(format!("Phrase {}", i + 1)).children(|ui| {
                    ui.text_input(text);
                });
            }
            ui.row().gap(8).children(|ui| {
                if ui.button("Save phrases").primary().clicked() {
                    match self.session.edit_phrases(edits) {
                        Ok(()) => {
                            self.review = None;
                            self.focus_record = true;
                            close = true;
                        }
                        Err(e) => self.session.notice = Some(e.to_string()),
                    }
                }
                if ui.button("Cancel editing").outline().clicked() {
                    close = true;
                }
            });
        });
        if close {
            self.edits = None;
        }
    }

    fn evaluation(&mut self, ui: &mut Ui<'_>, target: Option<Target>) {
        if let Some(round) = self.session.data.evaluations.last() {
            ui.heading(format_args!(
                "Evaluation · {}/{} trials",
                round.results.len(),
                round.trials.len()
            ));
            if !round.results.is_empty() {
                let mut correct = [0; 2];
                let mut rejected = [0; 2];
                let mut phrases = 0;
                let mut controls = 0;
                for (trial, result) in round.trials.iter().zip(&round.results) {
                    let expected = trial.expected();
                    if expected.is_some() {
                        phrases += 1;
                    } else {
                        controls += 1;
                    }
                    for (i, prediction) in
                        [&result.spoken, &result.combined].into_iter().enumerate()
                    {
                        if prediction.phrase == expected {
                            if expected.is_some() {
                                correct[i] += 1;
                            } else {
                                rejected[i] += 1;
                            }
                        }
                    }
                }
                ui.text(format_args!(
                    "Spoken-only: {}/{phrases} phrases · {}/{controls} controls rejected",
                    correct[0], rejected[0]
                ));
                ui.text(format_args!(
                    "Combined: {}/{phrases} phrases · {}/{controls} controls rejected",
                    correct[1], rejected[1]
                ));
                for (trial, result) in round.trials.iter().zip(&round.results) {
                    if result.combined.phrase != trial.expected()
                        || result.spoken.phrase != trial.expected()
                    {
                        let name = |prediction: &Prediction| {
                            round
                                .trials
                                .iter()
                                .find(|t| {
                                    prediction.phrase.is_some() && t.expected() == prediction.phrase
                                })
                                .map_or("Unsure", |t| t.title())
                        };
                        ui.text(format_args!(
                            "{} → spoken: {} · combined: {}",
                            trial.title(),
                            name(&result.spoken),
                            name(&result.combined)
                        ))
                        .muted();
                    }
                }
            }
        }
        if target.is_some() {
            self.recorder(ui, target);
        } else if self.session.data.active_evaluation().is_none() {
            if ui
                .button("Start evaluation")
                .primary()
                .disabled(!self.session.can_evaluate())
                .clicked()
                && let Err(e) = self.session.begin_evaluation()
            {
                self.session.notice = Some(e.to_string());
            }
            ui.text("Train all six phrases to start a round. Each round has two silent takes per phrase and four controls.").muted();
        }
    }
}

fn prediction_text<'a>(dataset: &'a Dataset, prediction: &Prediction) -> &'a str {
    dataset
        .phrases
        .iter()
        .find(|p| Some(p.id) == prediction.phrase)
        .map_or("Unsure", |p| p.text.as_str())
}

fn live_motion(ui: &mut Ui<'_>, session: &Session) {
    ui.card().w_fill().gap(12).children(|ui| {
        ui.heading("Live motion");
        if let Some(name) = &session.headset {
            ui.text(name);
        }
        if session.live_hz().is_none() {
            ui.text(&session.motion_status).muted();
        }
        ui.text("Angular rate from Sony orientation · last 3 seconds")
            .muted();
        let right = session.motion.back().map_or(0.0, |s| s.time);
        let range = session
            .motion
            .iter()
            .flat_map(|s| s.rate)
            .map(f64::abs)
            .fold(0.05, f64::max);
        for (axis, (name, color)) in [
            ("X · ear to ear", Color::hex(0x2c9b7d)),
            ("Y · back to front", Color::hex(0xd6822a)),
            ("Z · vertical", Color::hex(0x4489df)),
        ]
        .into_iter()
        .enumerate()
        {
            ui.row().w_fill().gap(8).children(|ui| {
                ui.text(name);
                ui.spacer();
                let rate = session.motion.back().map(|s| s.rate[axis]);
                if let Some(rate) = rate {
                    ui.text(format_args!("{rate:+.3} rad/s")).mono();
                } else {
                    ui.text("— rad/s").mono().muted();
                }
            });
            ui.canvas(Sizing::FILL, 50).paint(|p| {
                let (w, h) = p.size();
                let line = p.theme().border;
                for i in 0..=3 {
                    let x = (w - 1.0) * i as f32 / 3.0;
                    p.line((x, 0.0), (x, h), 1.0, line);
                }
                p.line((0.0, h / 2.0), (w, h / 2.0), 1.0, line);
                let point = |sample: &motion::Sample| {
                    let x = (1.0 - (right - sample.time) / 3.0) as f32 * (w - 1.0);
                    let y = (0.5 - 0.44 * sample.rate[axis] / range) as f32 * h;
                    (x, y)
                };
                for (a, b) in session.motion.iter().zip(session.motion.iter().skip(1)) {
                    p.line(point(a), point(b), 1.6, color);
                }
            });
        }
        ui.text(format_args!("Shared scale · ±{range:.2} rad/s"))
            .mono()
            .muted();
        ui.button("Reconnect headset")
            .outline()
            .action(DesktopAction::Reconnect);
    });
}

cpui::actions! {
    enum DesktopAction {
        Record = "record-take",
        Reconnect = "reconnect-headset",
    }
}
