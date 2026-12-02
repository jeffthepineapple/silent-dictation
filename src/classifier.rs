use crate::{
    dataset::Control,
    motion::{MAX_GAP, Sample},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

const STEPS: usize = 40;

pub(crate) struct Trace([[f64; 3]; STEPS]);

impl Trace {
    pub fn from_samples(raw: &[Sample]) -> Option<Self> {
        let (first, last) = (raw.first()?.time, raw.last()?.time);
        if raw.len() < 8
            || last - first < 0.35
            || raw
                .windows(2)
                .any(|p| !(0.0 < p[1].time - p[0].time && p[1].time - p[0].time <= MAX_GAP))
            || raw.iter().any(|s| s.rate.iter().any(|x| !x.is_finite()))
        {
            return None;
        }
        let pad = ((last - first) * 0.06).min(0.08);
        let mut right = 1;
        let rows: [[f64; 3]; STEPS] = std::array::from_fn(|i| {
            let t = first + pad + (last - first - 2.0 * pad) * i as f64 / (STEPS - 1) as f64;
            while right + 1 < raw.len() && raw[right].time < t {
                right += 1;
            }
            let (a, b) = (raw[right - 1], raw[right]);
            let position = (t - a.time) / (b.time - a.time);
            std::array::from_fn(|ch| (a.rate[ch] + position * (b.rate[ch] - a.rate[ch])) / 0.10)
        });
        let mean: [f64; 3] =
            std::array::from_fn(|ch| rows.iter().map(|r| r[ch]).sum::<f64>() / STEPS as f64);
        Some(Self(std::array::from_fn(|i| {
            std::array::from_fn(|ch| {
                (rows[i.saturating_sub(1)][ch]
                    + 2.0 * rows[i][ch]
                    + rows[(i + 1).min(STEPS - 1)][ch])
                    / 4.0
                    - mean[ch]
            })
        })))
    }

    fn magnitude(&self) -> f64 {
        (self.0.iter().flatten().map(|x| x * x).sum::<f64>() / (STEPS * 3) as f64).sqrt()
    }

    fn shape(&self) -> Self {
        let mut shaped = Self(std::array::from_fn(|i| {
            let window = &self.0[i.saturating_sub(7)..=(i + 7).min(STEPS - 1)];
            std::array::from_fn(|ch| {
                self.0[i][ch] - window.iter().map(|r| r[ch]).sum::<f64>() / window.len() as f64
            })
        }));
        let amplitude = shaped.magnitude().max(0.025);
        for x in shaped.0.iter_mut().flatten() {
            *x /= amplitude;
        }
        shaped
    }

    fn distance(&self, other: &Self) -> f64 {
        let mut prev = [f64::INFINITY; STEPS + 1];
        prev[0] = 0.0;
        for i in 1..=STEPS {
            let mut next = [f64::INFINITY; STEPS + 1];
            for j in i.saturating_sub(9).max(1)..=(i + 9).min(STEPS) {
                let square_error = self.0[i - 1]
                    .iter()
                    .zip(other.0[j - 1])
                    .map(|(a, b)| (a - b).powi(2))
                    .sum::<f64>()
                    / 3.0;
                next[j] = square_error + prev[j - 1].min(prev[j].min(next[j - 1]) + 0.004);
            }
            prev = next;
        }
        (prev[STEPS] / STEPS as f64).sqrt()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Label {
    Phrase { id: Uuid, pair: usize, silent: bool },
    Control(Control),
}

struct Template {
    label: Label,
    magnitude: f64,
    shape: Trace,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Prediction {
    pub phrase: Option<Uuid>,
    pub tentative: bool,
    pub alternative: Option<Uuid>,
}

impl Prediction {
    fn unsure() -> Self {
        Self {
            phrase: None,
            tentative: false,
            alternative: None,
        }
    }
}

pub(crate) struct Model {
    templates: Vec<Template>,
    spoken: Scoring,
    combined: Scoring,
}

struct Scoring {
    include_silent: bool,
    typical: f64,
    minimum: Option<f64>,
    maximum: Option<f64>,
}

impl Model {
    pub fn train(examples: impl IntoIterator<Item = (Label, Trace)>) -> Option<Self> {
        let templates: Vec<_> = examples
            .into_iter()
            .map(|(label, trace)| Template {
                label,
                magnitude: trace.magnitude(),
                shape: trace.shape(),
            })
            .collect();
        let first = templates.iter().find_map(|t| match t.label {
            Label::Phrase {
                id, silent: false, ..
            } => Some(id),
            _ => None,
        })?;
        if !templates
            .iter()
            .any(|t| matches!(t.label, Label::Phrase { id, silent: false, .. } if id != first))
        {
            return None;
        }
        Some(Self {
            spoken: Scoring::fit(&templates, false),
            combined: Scoring::fit(&templates, true),
            templates,
        })
    }

    pub fn predict(&self, trace: &Trace, combined: bool) -> Prediction {
        let scoring = if combined {
            &self.combined
        } else {
            &self.spoken
        };
        let magnitude = trace.magnitude();
        if magnitude < scoring.minimum.unwrap_or(0.0)
            || magnitude > scoring.maximum.unwrap_or(f64::INFINITY)
        {
            return Prediction::unsure();
        }
        let shape = trace.shape();
        let mut nearest = BTreeMap::<Uuid, f64>::new();
        let mut control = f64::INFINITY;
        for template in &self.templates {
            match template.label {
                Label::Phrase { id, silent, .. } if scoring.include_silent || !silent => {
                    let distance =
                        shape.distance(&template.shape) * weight(scoring.include_silent, silent);
                    nearest
                        .entry(id)
                        .and_modify(|v| *v = v.min(distance))
                        .or_insert(distance);
                }
                Label::Control(kind) if !scoring.calibrates(kind) => {
                    control = control.min(shape.distance(&template.shape));
                }
                _ => {}
            }
        }
        let mut ranked: Vec<_> = nearest.into_iter().collect();
        ranked.sort_by(|a, b| a.1.total_cmp(&b.1));
        let Some(&(id, score)) = ranked.first() else {
            return Prediction::unsure();
        };
        if score >= control || score > (scoring.typical * 1.55).max(0.45) {
            return Prediction::unsure();
        }
        let alternative = ranked
            .get(1)
            .filter(|e| e.1 <= score * 1.12 + 0.002)
            .map(|e| e.0);
        Prediction {
            phrase: Some(id),
            tentative: alternative.is_some() || score > scoring.typical,
            alternative,
        }
    }
}

impl Scoring {
    fn fit(templates: &[Template], include_silent: bool) -> Self {
        let mut by_pair = Vec::new();
        let mut phrase_low = f64::INFINITY;
        let mut phrase_high: f64 = 0.0;
        let mut idle: Option<f64> = None;
        let mut head: Option<f64> = None;
        for template in templates {
            match template.label {
                Label::Phrase { id, pair, silent } if include_silent || !silent => {
                    phrase_low = phrase_low.min(template.magnitude);
                    phrase_high = phrase_high.max(template.magnitude);
                    if include_silent != silent {
                        continue;
                    }
                    let best = templates
                        .iter()
                        .filter_map(|other| match other.label {
                            Label::Phrase {
                                id: other_id,
                                pair: other_pair,
                                silent: other_silent,
                            } if id == other_id
                                && pair != other_pair
                                && (include_silent || !other_silent) =>
                            {
                                Some(
                                    template.shape.distance(&other.shape)
                                        * weight(include_silent, other_silent),
                                )
                            }
                            _ => None,
                        })
                        .reduce(f64::min);
                    by_pair.extend(best);
                }
                Label::Control(Control::Idle) => {
                    idle = Some(idle.map_or(template.magnitude, |old| old.max(template.magnitude)))
                }
                Label::Control(Control::Head) => {
                    head = Some(head.map_or(template.magnitude, |old| old.min(template.magnitude)))
                }
                _ => {}
            }
        }
        by_pair.sort_by(f64::total_cmp);
        let index = (0.85 * by_pair.len().saturating_sub(1) as f64).ceil() as usize;
        Self {
            include_silent,
            typical: by_pair.get(index).copied().unwrap_or(0.9),
            minimum: idle
                .filter(|v| *v < phrase_low)
                .map(|v| (v + phrase_low) / 2.0),
            maximum: head
                .filter(|v| *v > phrase_high)
                .map(|v| (v + phrase_high) / 2.0),
        }
    }

    fn calibrates(&self, control: Control) -> bool {
        match control {
            Control::Idle => self.minimum.is_some(),
            Control::Head => self.maximum.is_some(),
        }
    }
}

fn weight(combined: bool, silent: bool) -> f64 {
    if combined && !silent { 1.25 } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(axis: usize, duration: f64, amp: f64) -> Vec<Sample> {
        (0..=60)
            .map(|i| {
                let fraction = f64::from(i) / 60.0;
                let mut rate = [0.0; 3];
                rate[axis] = amp * (fraction * std::f64::consts::TAU * 2.0).sin();
                Sample {
                    time: fraction * duration,
                    rate,
                }
            })
            .collect()
    }

    #[test]
    fn recognizes_a_fresh_faster_take_and_rejects_idle_and_head_controls() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let trace = |axis, duration, amp| Trace::from_samples(&wave(axis, duration, amp)).unwrap();
        let model = Model::train([
            (
                Label::Phrase {
                    id: a,
                    pair: 0,
                    silent: false,
                },
                trace(0, 1.0, 0.25),
            ),
            (
                Label::Phrase {
                    id: a,
                    pair: 0,
                    silent: true,
                },
                trace(0, 1.2, 0.24),
            ),
            (
                Label::Phrase {
                    id: b,
                    pair: 0,
                    silent: false,
                },
                trace(1, 1.0, 0.26),
            ),
            (
                Label::Phrase {
                    id: b,
                    pair: 0,
                    silent: true,
                },
                trace(1, 1.2, 0.22),
            ),
            (Label::Control(Control::Idle), trace(0, 1.0, 0.002)),
            (Label::Control(Control::Head), trace(0, 1.0, 1.0)),
        ])
        .unwrap();
        for combined in [false, true] {
            assert_eq!(
                model.predict(&trace(0, 0.7, 0.25), combined).phrase,
                Some(a)
            );
            assert_eq!(
                model.predict(&trace(1, 0.8, 0.25), combined).phrase,
                Some(b)
            );
            assert_eq!(model.predict(&trace(0, 1.0, 0.002), combined).phrase, None);
            assert_eq!(model.predict(&trace(0, 1.0, 1.0), combined).phrase, None);
        }
    }

    #[test]
    fn rejects_traces_with_missing_or_reversed_time() {
        let mut raw = wave(0, 1.0, 0.25);
        raw[15].time = raw[14].time;
        assert!(Trace::from_samples(&raw).is_none());
        raw.drain(12..37);
        assert!(Trace::from_samples(&raw).is_none());
    }
}
