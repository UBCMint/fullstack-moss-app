//! Runs a compiled [`ProcessingPlan`] over the live stream, one window at a time. Returns the
//! data at every point of the chain so the ML node can read from the middle while the client
//! gets the end.

use std::collections::VecDeque;

use chrono::{DateTime, Utc};

use crate::channels::ChannelLayout;

use crate::pipeline::{PipelineError, ProcessingPlan, StageKind};
use crate::signal_processing::dsp::{Resampler, StreamFilter};

// signals is channel-major: signals[c][i] lines up with timestamps[i]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Block {
    pub timestamps: Vec<DateTime<Utc>>,
    pub signals: Vec<Vec<f64>>,
}

impl Block {
    pub fn empty(n_channels: usize) -> Self {
        Self {
            timestamps: Vec::new(),
            signals: vec![Vec::new(); n_channels],
        }
    }

    pub fn len(&self) -> usize {
        self.timestamps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.timestamps.is_empty()
    }

    fn concat(&self, other: &Block) -> Block {
        let mut out = self.clone();
        out.timestamps.extend_from_slice(&other.timestamps);
        for (ch, extra) in out.signals.iter_mut().zip(&other.signals) {
            ch.extend_from_slice(extra);
        }
        out
    }

    fn tail(&self, n: usize) -> Block {
        let start = self.len().saturating_sub(n);
        Block {
            timestamps: self.timestamps[start..].to_vec(),
            signals: self.signals.iter().map(|ch| ch[start..].to_vec()).collect(),
        }
    }
}

enum RuntimeStage {
    Filter {
        // one per EEG channel; the channels after them (EMG) are not filtered
        filters: Vec<StreamFilter>,
        // The EMG channels skip the filter, but they are held back by the same delay so every
        // channel still lines up with the shared (shifted) timestamps
        bypass: Vec<VecDeque<f64>>,
        // how much later than its input the output lines up (FIR group delay), so the
        // output's timestamps can be moved back to when the signal actually happened
        delay_ns: i64,
    },
    Resample {
        resampler: Resampler,
        origin: Option<i64>,
    },
    Passthrough,
}

impl RuntimeStage {
    fn run(&mut self, block: Block) -> Block {
        match self {
            RuntimeStage::Passthrough => block,
            RuntimeStage::Filter {
                filters,
                bypass,
                delay_ns,
            } => {
                let mut signals: Vec<Vec<f64>> = filters
                    .iter_mut()
                    .zip(&block.signals)
                    .map(|(f, ch)| f.process(ch))
                    .collect();
                for (line, ch) in bypass
                    .iter_mut()
                    .zip(block.signals.iter().skip(filters.len()))
                {
                    signals.push(
                        ch.iter()
                            .map(|&x| {
                                line.push_back(x);
                                line.pop_front().unwrap_or(x)
                            })
                            .collect(),
                    );
                }
                // output sample i reflects the input from `delay` samples earlier
                let timestamps = block
                    .timestamps
                    .into_iter()
                    .map(|t| t - chrono::Duration::nanoseconds(*delay_ns))
                    .collect();
                Block {
                    signals,
                    timestamps,
                }
            }
            RuntimeStage::Resample { resampler, origin } => {
                // nanoseconds since the stage's first sample; the origin has to stay fixed
                // because the resampler carries the previous batch's last timestamp
                let Some(first) = block.timestamps.first() else {
                    return block;
                };
                let base = *origin.get_or_insert(first.timestamp_nanos_opt().unwrap_or(0));
                let times: Vec<f64> = block
                    .timestamps
                    .iter()
                    .map(|t| (t.timestamp_nanos_opt().unwrap_or(base) - base) as f64)
                    .collect();
                let (out_times, signals) = resampler.process(&times, &block.signals);
                Block {
                    timestamps: out_times
                        .into_iter()
                        .map(|t| DateTime::from_timestamp_nanos(base + t.round() as i64))
                        .collect(),
                    signals,
                }
            }
        }
    }
}

pub struct ProcessingChain {
    stages: Vec<RuntimeStage>,
    // per point in the chain (index 0 is the raw window)
    overlaps: Vec<usize>,
    tails: Vec<Block>,
    rates: Vec<f64>,
}

impl ProcessingChain {
    pub fn new(
        plan: &ProcessingPlan,
        input_rate: f64,
        layout: &ChannelLayout,
    ) -> Result<Self, PipelineError> {
        let n_channels = layout.total();
        let mut rates = vec![input_rate];
        let mut stages = Vec::with_capacity(plan.stages.len());
        for stage in &plan.stages {
            let rate = *rates.last().expect("starts non-empty");
            let (runtime, out_rate) = match &stage.kind {
                StageKind::Filter(config) if config.apply_bandpass => {
                    // only the EEG channels are filtered
                    let filters = (0..layout.eeg())
                        .map(|_| {
                            StreamFilter::new(
                                config.l_freq.map(f64::from),
                                config.h_freq.map(f64::from),
                                config.use_iir,
                                rate,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| PipelineError::at(&stage.node_id, e))?;
                    let delay_samples = filters.first().map_or(0, |f| f.group_delay_samples());
                    let delay_ns = (delay_samples as f64 / rate * 1e9).round() as i64;
                    let bypass = (0..layout.emg())
                        .map(|_| VecDeque::from(vec![0.0; delay_samples]))
                        .collect();
                    (
                        RuntimeStage::Filter {
                            filters,
                            bypass,
                            delay_ns,
                        },
                        rate,
                    )
                }
                StageKind::Filter(_) | StageKind::Quality(_) | StageKind::Passthrough(_) => {
                    (RuntimeStage::Passthrough, rate)
                }
                StageKind::Resample(config) => match config.target_hz {
                    Some(target) if (target - rate).abs() > 1e-9 => {
                        let resampler = Resampler::new(rate, target, n_channels)
                            .map_err(|e| PipelineError::at(&stage.node_id, e))?;
                        (
                            RuntimeStage::Resample {
                                resampler,
                                origin: None,
                            },
                            target,
                        )
                    }
                    _ => (RuntimeStage::Passthrough, rate),
                },
            };
            stages.push(runtime);
            rates.push(out_rate);
        }

        let overlap = plan.window.overlap_size as f64;
        let overlaps = rates
            .iter()
            .map(|r| (overlap * r / input_rate).round() as usize)
            .collect::<Vec<_>>();
        Ok(Self {
            tails: vec![Block::empty(n_channels); rates.len()],
            stages,
            overlaps,
            rates,
        })
    }

    pub fn rate_after(&self, stage: usize) -> f64 {
        self.rates[stage]
    }

    /// Returns `stages + 1` blocks: index `i` is the data after `i` stages, with the previous
    /// window's overlap (real samples and timestamps) in front.
    pub fn process(&mut self, new_samples: Block) -> Vec<Block> {
        let mut fresh = Vec::with_capacity(self.stages.len() + 1);
        fresh.push(new_samples);
        for stage in &mut self.stages {
            let input = fresh.last().expect("starts non-empty").clone();
            fresh.push(stage.run(input));
        }

        fresh
            .into_iter()
            .enumerate()
            .map(|(i, new)| {
                let out = self.tails[i].concat(&new);
                self.tails[i] = out.tail(self.overlaps[i]);
                out
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{PreprocessingConfig, ResampleConfig, Stage, WindowConfig};

    fn block(start: usize, n: usize, fs: f64) -> Block {
        let timestamps = (start..start + n)
            .map(|i| DateTime::from_timestamp_nanos((i as f64 / fs * 1e9) as i64))
            .collect();
        let signals = (0..2)
            .map(|c| {
                (start..start + n)
                    .map(|i| (i as f64 * 0.3 + c as f64).sin())
                    .collect()
            })
            .collect();
        Block {
            timestamps,
            signals,
        }
    }

    fn plan(stages: Vec<StageKind>, overlap: usize) -> ProcessingPlan {
        ProcessingPlan {
            window: WindowConfig {
                chunk_size: 64,
                overlap_size: overlap,
            },
            stages: stages
                .into_iter()
                .enumerate()
                .map(|(i, kind)| Stage {
                    node_id: format!("n{i}"),
                    kind,
                })
                .collect(),
            ml: None,
        }
    }

    #[test]
    fn empty_chain_returns_raw_window_with_real_overlap() {
        let mut chain =
            ProcessingChain::new(&plan(vec![], 16), 256.0, &ChannelLayout::new(2, 0).unwrap())
                .unwrap();
        let first = chain.process(block(0, 64, 256.0));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0], block(0, 64, 256.0));
        let second = chain.process(block(64, 64, 256.0));
        assert_eq!(
            second[0],
            block(48, 80, 256.0),
            "overlap keeps real samples and times"
        );
    }

    // A pulse through a linear-phase FIR comes out `delay` samples later. The stage moves the
    // timestamps back by that much, so the filtered pulse is stamped when it really happened.
    #[test]
    fn fir_output_is_stamped_when_the_signal_happened() {
        let fs = 256.0;
        let pulse_at = 600;
        let stages = vec![StageKind::Filter(PreprocessingConfig {
            l_freq: None,
            h_freq: Some(20.0),
            use_iir: false,
            ..Default::default()
        })];
        let mut chain =
            ProcessingChain::new(&plan(stages, 0), fs, &ChannelLayout::new(2, 0).unwrap()).unwrap();

        let (mut times, mut values) = (Vec::new(), Vec::new());
        for start in (0..2048).step_by(64) {
            let mut b = block(start, 64, fs);
            for ch in &mut b.signals {
                for (i, v) in ch.iter_mut().enumerate() {
                    *v = if start + i == pulse_at { 1.0 } else { 0.0 };
                }
            }
            let out = chain.process(b).pop().unwrap();
            times.extend(out.timestamps);
            values.extend(out.signals[0].clone());
        }

        let peak = values
            .iter()
            .enumerate()
            .fold(
                (0, 0.0f64),
                |a, (i, v)| if v.abs() > a.1 { (i, v.abs()) } else { a },
            )
            .0;
        let pulse_time = block(pulse_at, 1, fs).timestamps[0];
        let off_by = (times[peak] - pulse_time).num_nanoseconds().unwrap().abs();
        assert!(
            off_by < 1_000_000_000 / fs as i64,
            "filtered pulse is stamped {off_by} ns away from where it happened"
        );
        // without the compensation the peak would sit (taps - 1) / 2 samples late
        assert!(peak > pulse_at, "the FIR does delay its output");
    }

    // EMG channels skip the filter (the EEG bandpass would destroy them), but they are held
    // back by the same delay, so a pulse in an EMG channel is still stamped when it happened.
    #[test]
    fn emg_channels_skip_the_filter_but_stay_aligned() {
        let fs = 256.0;
        let pulse_at = 600;
        let stages = vec![StageKind::Filter(PreprocessingConfig {
            l_freq: None,
            h_freq: Some(20.0),
            use_iir: false,
            ..Default::default()
        })];
        // channel 0 is EEG (filtered), channel 1 is EMG (not)
        let layout = ChannelLayout::new(1, 1).unwrap();
        let mut chain = ProcessingChain::new(&plan(stages, 0), fs, &layout).unwrap();

        let (mut times, mut eeg, mut emg) = (Vec::new(), Vec::new(), Vec::new());
        for start in (0..2048).step_by(64) {
            let mut b = block(start, 64, fs);
            b.signals.truncate(2);
            for ch in &mut b.signals {
                for (i, v) in ch.iter_mut().enumerate() {
                    *v = if start + i == pulse_at { 1.0 } else { 0.0 };
                }
            }
            let out = chain.process(b).pop().unwrap();
            assert_eq!(out.signals.len(), 2, "no channel is dropped");
            times.extend(out.timestamps);
            eeg.extend(out.signals[0].clone());
            emg.extend(out.signals[1].clone());
        }

        // the EEG pulse is smeared by the lowpass; the EMG pulse comes through untouched
        assert!(eeg.iter().all(|v| v.abs() < 0.99));
        let emg_peak = emg
            .iter()
            .position(|v| *v == 1.0)
            .expect("EMG pulse survives");
        assert_eq!(emg.iter().filter(|v| **v != 0.0).count(), 1);
        let pulse_time = block(pulse_at, 1, fs).timestamps[0];
        let off_by = (times[emg_peak] - pulse_time)
            .num_nanoseconds()
            .unwrap()
            .abs();
        assert!(
            off_by < 1_000_000_000 / fs as i64,
            "EMG pulse is stamped {off_by} ns away from where it happened"
        );
    }

    #[test]
    fn iir_filter_leaves_timestamps_alone() {
        let stages = vec![StageKind::Filter(PreprocessingConfig {
            l_freq: None,
            h_freq: Some(20.0),
            use_iir: true,
            ..Default::default()
        })];
        let mut chain =
            ProcessingChain::new(&plan(stages, 0), 256.0, &ChannelLayout::new(2, 0).unwrap())
                .unwrap();
        let out = chain.process(block(0, 64, 256.0)).pop().unwrap();
        assert_eq!(out.timestamps, block(0, 64, 256.0).timestamps);
    }

    #[test]
    fn filter_and_resample_change_the_output() {
        let stages = vec![
            StageKind::Filter(PreprocessingConfig {
                l_freq: None,
                h_freq: Some(10.0),
                use_iir: true,
                ..Default::default()
            }),
            StageKind::Resample(ResampleConfig {
                target_hz: Some(128.0),
            }),
        ];
        let mut chain =
            ProcessingChain::new(&plan(stages, 16), 256.0, &ChannelLayout::new(2, 0).unwrap())
                .unwrap();
        assert_eq!(chain.rate_after(2), 128.0);
        chain.process(block(0, 64, 256.0));
        let out = chain.process(block(64, 64, 256.0));
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].len(), 80);
        assert_eq!(out[1].len(), 80);
        assert_ne!(out[1].signals, out[0].signals, "filter changed the data");
        assert_eq!(out[2].len(), 32 + 8, "half the samples, half the overlap");
        assert!(out[2]
            .timestamps
            .windows(2)
            .all(|w| w[1] > w[0] && (w[1] - w[0]).num_microseconds() == Some(7812)));
    }

    #[test]
    fn disabled_filter_and_same_rate_resample_pass_through() {
        let stages = vec![
            StageKind::Filter(PreprocessingConfig {
                apply_bandpass: false,
                ..Default::default()
            }),
            StageKind::Resample(ResampleConfig {
                target_hz: Some(256.0),
            }),
            StageKind::Resample(ResampleConfig { target_hz: None }),
        ];
        let mut chain =
            ProcessingChain::new(&plan(stages, 0), 256.0, &ChannelLayout::new(2, 0).unwrap())
                .unwrap();
        let out = chain.process(block(0, 64, 256.0));
        assert!(out.iter().all(|b| *b == block(0, 64, 256.0)));
    }

    #[test]
    fn cutoff_above_resampled_nyquist_names_the_filter() {
        let stages = vec![
            StageKind::Resample(ResampleConfig {
                target_hz: Some(64.0),
            }),
            StageKind::Filter(PreprocessingConfig::default()), // 1-50 Hz, but Nyquist is now 32
        ];
        let err = ProcessingChain::new(&plan(stages, 0), 256.0, &ChannelLayout::new(2, 0).unwrap())
            .err()
            .expect("50 Hz doesn't fit a 64 Hz stream");
        assert_eq!(err.node_id.as_deref(), Some("n1"));
    }

    #[test]
    fn canvas_settings_change_streamed_output() {
        use crate::pipeline::Pipeline;
        use serde_json::json;

        let stream = |chunk: usize, h_freq: f64, target_hz: Option<f64>, n: usize| {
            let p: Pipeline = serde_json::from_value(json!({
                "nodes": [
                    {"id": "s", "type": "source", "config": {}},
                    {"id": "w", "type": "window", "config": {"chunk_size": chunk}},
                    {"id": "f", "type": "preprocessing", "config": {"l_freq": null, "h_freq": h_freq, "use_iir": true}},
                    {"id": "r", "type": "resample", "config": {"target_hz": target_hz}},
                    {"id": "g", "type": "signal_graph", "config": {}}
                ],
                "edges": [
                    {"source": "s", "target": "w"}, {"source": "w", "target": "f"},
                    {"source": "f", "target": "r"}, {"source": "r", "target": "g"}
                ]
            }))
            .unwrap();
            let plan = p.compile().unwrap();
            let mut chain =
                ProcessingChain::new(&plan, 256.0, &ChannelLayout::new(2, 0).unwrap()).unwrap();
            (0..n)
                .map(|i| chain.process(block(i * chunk, chunk, 256.0)).pop().unwrap())
                .collect::<Vec<_>>()
        };

        let base = stream(64, 40.0, None, 4);
        assert!(base.iter().all(|b| b.len() == 64));
        assert_ne!(stream(64, 10.0, None, 4), base, "cutoff changes the data");
        assert!(
            stream(128, 40.0, None, 2).iter().all(|b| b.len() == 128),
            "window size"
        );
        let resampled = stream(64, 40.0, Some(128.0), 4);
        assert_eq!(
            resampled.iter().map(Block::len).sum::<usize>(),
            128,
            "half the samples at 128 Hz"
        );
    }
}
