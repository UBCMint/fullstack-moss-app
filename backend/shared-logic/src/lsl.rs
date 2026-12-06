//! EEG acquisition loop: LSL samples in, processed [`SessionBatch`]es out.
//!
//! [`receive_eeg`] takes a compiled [`ProcessingPlan`] and, on a blocking thread:
//!
//! - loads the Python manager named by `PIPELINE_MANAGER_SCRIPT` (default:
//!   `moss/mock_manager.py`), only if the plan has an ML node,
//! - connects to the first LSL stream of type `EEG`, giving up after
//!   [`SOURCE_TIMEOUT_SECS`], and reads its nominal sample rate and channel count. The
//!   channel count gives the session's [`ChannelLayout`] (EEG channels first, then EMG), which
//!   is reported on a `oneshot` before any batch is published,
//! - builds the [`ProcessingChain`] for that rate and layout (cutoffs that don't fit the rate
//!   are reported here),
//! - collects samples shaped by the layout (shorter samples: dropped; extra trailing
//!   channels: ignored), converts LSL clock time to UTC, and every `chunk_size` samples runs
//!   the chain, rates the signal reaching each Signal Quality node, runs ML on the EEG
//!   channels the models were trained on, and publishes a
//!   [`SessionBatch`],
//! - on cancellation, publishes whatever samples are left as a final, shorter batch.
//!
//! Setup failures come back as a [`ClientError`] for the caller to send to the client.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use log::{error, info, warn};
use lsl::{resolve_bypred, Pullable, StreamInlet};
use tokio::sync::broadcast::Sender;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::channels::ChannelLayout;
use crate::pipeline::{ProcessingPlan, StageKind};
use crate::protocol::{ClientError, ErrorCode};
use crate::signal_processing::chain::{Block, ProcessingChain};
use crate::signal_processing::pipeline_gateway::{MlChannelSelection, MlRequest, PipelineGateway};
use crate::signal_processing::quality::{self, QualityLevel, QualityReport, SignalKind};

// Re-exported so `crate::lsl::EEGDataPacket` keeps working.
pub use crate::packet::EEGDataPacket;

pub const SOURCE_TIMEOUT_SECS: u64 = 10;

// muse 2 rate, used if the stream doesn't declare one
const FALLBACK_SAMPLE_RATE: f64 = 256.0;

// raw (no overlap) goes to the db, processed goes to the client
#[derive(Debug, Clone)]
pub struct SessionBatch {
    pub raw: EEGDataPacket,
    pub processed: EEGDataPacket,
}

struct QualityTap {
    node_id: String,
    signal: SignalKind,
    // the stream channels this node rates (EEG or EMG, per the session's layout)
    channels: std::ops::Range<usize>,
    // the node rates outputs[stage]: what reaches it
    stage: usize,
    sfreq: f64,
    last_level: Option<QualityLevel>,
}

impl QualityTap {
    fn assess(&mut self, outputs: &[Block]) -> Option<QualityReport> {
        let input = &outputs[self.stage];
        let report = quality::assess(
            &self.node_id,
            self.signal,
            &input.signals,
            self.channels.clone(),
            self.sfreq,
        )?;
        // log changes, not every window, so failures can be counted without flooding the log
        if self.last_level != Some(report.level) {
            let failing: Vec<_> = report
                .failing_channels()
                .map(|c| format!("ch{} {:?}", c.channel, c.issues))
                .collect();
            if report.level == QualityLevel::Strong {
                info!(
                    "{:?} quality ({}): {:?}",
                    self.signal, self.node_id, report.level
                );
            } else {
                warn!(
                    "{:?} quality ({}): {:?} {:?}",
                    self.signal, self.node_id, report.level, failing
                );
            }
            self.last_level = Some(report.level);
        }
        Some(report)
    }
}

// What each window runs through: the processing chain, the quality ratings, and the ML node.
struct Processing {
    chain: ProcessingChain,
    quality_taps: Vec<QualityTap>,
    ml: Option<MlRunner>,
}

struct MlRunner {
    gateway: PipelineGateway,
    request: MlRequest,
    after_stage: usize,
}

// Runs until cancelled. Errors are sent to the client by the caller. Once the stream is found,
// its channel layout is sent on `layout_tx`, before any batch is published.
pub async fn receive_eeg(
    tx: Sender<Arc<SessionBatch>>,
    cancel_token: CancellationToken,
    plan: ProcessingPlan,
    layout_tx: oneshot::Sender<ChannelLayout>,
) -> Result<(u32, u32), ClientError> {
    info!(
        "Starting EEG data receiver: window={:?}, {} stage(s), ml={}",
        plan.window,
        plan.stages.len(),
        plan.ml.as_ref().map_or("none", |m| m.config.model.as_str())
    );

    let result = tokio::task::spawn_blocking(move || {
        let Some((inlet, sample_rate, layout)) = setup_eeg_stream(&cancel_token)? else {
            return Ok((0, 0)); // cancelled while waiting for a stream
        };
        // The websocket side sends the client this layout before the first batch.
        let _ = layout_tx.send(layout);

        let chain = ProcessingChain::new(&plan, sample_rate, &layout)?;
        let quality_taps = plan
            .stages
            .iter()
            .enumerate()
            .filter_map(|(i, stage)| match &stage.kind {
                StageKind::Quality(config) => Some(QualityTap {
                    node_id: stage.node_id.clone(),
                    signal: config.signal,
                    // which stream channels this node rates, from the stream's layout
                    channels: config.signal.channels(&layout),
                    stage: i,
                    sfreq: chain.rate_after(i),
                    last_level: None,
                }),
                _ => None,
            })
            .collect();

        // The ML models take a fixed subset of the EEG channels; EMG is never a model input.
        let ml = match &plan.ml {
            Some(tap) => {
                let selection = MlChannelSelection::from_env(&layout).map_err(|e| {
                    error!("Invalid ML channel selection: {}", e);
                    ClientError::new(
                        ErrorCode::PipelineInitFailed,
                        format!("The ML model can't use this device's channels: {}", e),
                    )
                })?;
                info!("ML input uses EEG channels {:?}", selection.indices());
                let path = std::env::var("PIPELINE_MANAGER_SCRIPT").unwrap_or_else(|_| {
                    "/app/shared-logic/src/signal_processing/moss/mock_manager.py".to_string()
                });
                let gateway = PipelineGateway::new(&path, selection).map_err(|e| {
                    error!("Failed to initialize pipeline gateway from {}: {}", path, e);
                    ClientError::new(
                        ErrorCode::PipelineInitFailed,
                        "The ML model couldn't be loaded.",
                    )
                })?;
                Some(MlRunner {
                    gateway,
                    request: MlRequest::new(tap, chain.rate_after(tap.after_stage)),
                    after_stage: tap.after_stage,
                })
            }
            None => None,
        };

        Ok(run_eeg_collection(
            inlet,
            tx,
            cancel_token,
            plan.window.chunk_size,
            Processing {
                chain,
                quality_taps,
                ml,
            },
            layout,
        ))
    });

    match result.await {
        Ok(Ok((count, drop))) => {
            info!(
                "EEG session completed - published: {}, dropped: {}",
                count, drop
            );
            Ok((count, drop))
        }
        Ok(Err(e)) => Err(e),
        Err(e) => {
            error!("EEG receiver task panicked: {}", e);
            Err(ClientError::new(
                ErrorCode::InternalError,
                "The EEG receiver stopped unexpectedly.",
            ))
        }
    }
}

// Returns the inlet, its sample rate and the channel layout its channel count implies, or
// None if cancelled while waiting.
fn setup_eeg_stream(
    cancel_token: &CancellationToken,
) -> Result<Option<(StreamInlet, f64, ChannelLayout)>, ClientError> {
    let deadline = Instant::now() + Duration::from_secs(SOURCE_TIMEOUT_SECS);
    let no_source = || {
        ClientError::new(
            ErrorCode::NoSource,
            format!(
                "No EEG stream found within {} seconds. Is the headset streaming?",
                SOURCE_TIMEOUT_SECS
            ),
        )
    };

    // resolve in 1s slices so cancelling doesn't wait out the timeout
    let info = loop {
        if cancel_token.is_cancelled() {
            return Ok(None);
        }
        match resolve_bypred("type='EEG'", 1, 1.0) {
            Ok(mut streams) if !streams.is_empty() => break streams.swap_remove(0),
            Ok(_) => {}
            Err(e) => warn!("Could not resolve EEG stream: {}", e),
        }
        if Instant::now() >= deadline {
            error!("No EEG stream found");
            return Err(no_source());
        }
    };

    let declared = info.nominal_srate();
    let sample_rate = if declared > 0.0 {
        declared
    } else {
        warn!(
            "EEG stream has no regular sample rate; assuming {} Hz",
            FALLBACK_SAMPLE_RATE
        );
        FALLBACK_SAMPLE_RATE
    };

    let stream_channels = usize::try_from(info.channel_count()).unwrap_or(0);
    let layout = ChannelLayout::from_stream_channels(stream_channels).map_err(|e| {
        error!("Unusable EEG stream: {}", e);
        ClientError::new(
            ErrorCode::NoSource,
            format!(
                "The EEG stream reports {} channels, which can't be used: {}.",
                stream_channels, e
            ),
        )
    })?;

    info!(
        "EEG stream found ({} Hz, {} channels: {} EEG + {} EMG), creating inlet",
        sample_rate,
        stream_channels,
        layout.eeg(),
        layout.emg()
    );
    let inlet = StreamInlet::new(&info, 1000, 0, true).map_err(|e| {
        error!("Could not create StreamInlet: {}", e);
        no_source()
    })?;
    Ok(Some((inlet, sample_rate, layout)))
}

// Main EEG data collection loop.
// Returns (published_count, dropped_count) statistics.
fn run_eeg_collection(
    inlet: StreamInlet,
    tx: Sender<Arc<SessionBatch>>,
    cancel_token: CancellationToken,
    chunk_size: usize,
    processing: Processing,
    layout: ChannelLayout,
) -> (u32, u32) {
    let Processing {
        mut chain,
        mut quality_taps,
        ml,
    } = processing;
    let mut count = 0;
    let mut drop = 0;
    let mut pending = Block::empty(layout.total());

    // Calculate the offset between LSL clock and Unix epoch
    let lsl_to_unix_offset =
        Utc::now().timestamp_nanos_opt().unwrap() as f64 / 1_000_000_000.0 - lsl::local_clock();

    let mut publish = |pending: &mut Block, count: &mut u32, drop: &mut u32| {
        let window = std::mem::replace(pending, Block::empty(layout.total()));
        match process_and_send(
            window,
            &mut chain,
            &mut quality_taps,
            ml.as_ref(),
            &tx,
            &layout,
        ) {
            Ok(()) => *count += 1,
            Err(e) => {
                error!("Process/send error: {}", e);
                *drop += 1;
            }
        }
    };

    loop {
        if cancel_token.is_cancelled() {
            info!("EEG data receiver cancelled.");
            // Send any remaining samples before exiting
            if !pending.is_empty() {
                publish(&mut pending, &mut count, &mut drop);
            }
            break;
        }

        // Pull sample with timeout of 1 sec. If it does not see data for 1s, it returns.
        match inlet.pull_sample(1.0) {
            Ok((sample, timestamp)) => {
                match accumulate_sample(
                    &sample,
                    timestamp + lsl_to_unix_offset,
                    &mut pending,
                    &layout,
                ) {
                    Ok(()) if pending.len() >= chunk_size => {
                        publish(&mut pending, &mut count, &mut drop);
                    }
                    Ok(()) => {}
                    Err(e) => {
                        if e.contains("got 0 channels") {
                            info!("Received empty sample from LSL stream (likely during shutdown) - ignoring");
                        } else {
                            drop += 1;
                            error!("Sample processing error (drop #{}): {}", drop, e);
                        }
                    }
                }
            }
            Err(e) => {
                let error_msg = e.to_string();
                // Only log non-timeout errors
                if !error_msg.contains("timeout") {
                    error!("LSL pull_sample error: {}", e);
                    drop += 1;
                }
            }
        }
    }
    (count, drop)
}

// Requires at least `layout.total()` channels in the sample; extra trailing channels are ignored.
fn accumulate_sample(
    sample: &[f32],
    timestamp: f64,
    pending: &mut Block,
    layout: &ChannelLayout,
) -> Result<(), String> {
    if sample.len() < layout.total() {
        return Err(format!(
            "Invalid sample length: got {} channels, expected at least {}",
            sample.len(),
            layout.total()
        ));
    }

    let timestamp_dt = DateTime::from_timestamp(
        timestamp as i64,
        (timestamp.fract() * 1_000_000_000.0) as u32,
    )
    .unwrap_or_else(Utc::now);

    pending.timestamps.push(timestamp_dt);
    for (ch_data, &value) in pending.signals.iter_mut().zip(sample) {
        ch_data.push(value as f64);
    }
    Ok(())
}

// runs one window through the chain and the ML node, then sends it
fn process_and_send(
    window: Block,
    chain: &mut ProcessingChain,
    quality_taps: &mut [QualityTap],
    ml: Option<&MlRunner>,
    tx: &Sender<Arc<SessionBatch>>,
    layout: &ChannelLayout,
) -> Result<(), String> {
    if window.is_empty() {
        return Err("Empty window".to_string());
    }

    let mut outputs = chain.process(window.clone());
    let quality = quality_taps
        .iter_mut()
        .filter_map(|tap| tap.assess(&outputs))
        .collect();

    let ml_result = ml.and_then(|ml| {
        let input = &outputs[ml.after_stage];
        if input.is_empty() {
            return None;
        }
        // EEG channels come first; EMG is never a model input
        let eeg = &input.signals[..layout.eeg().min(input.signals.len())];
        match ml.gateway.call_pipeline(&ml.request, eeg) {
            Ok(Some(output)) => {
                info!(
                    "ML result: task={}, label={}, confidence={:.2}",
                    output.task, output.overall_label, output.confidence
                );
                Some(output)
            }
            Ok(None) => {
                info!("Pipeline ran but returned no classifier output");
                None
            }
            Err(e) => {
                error!("Pipeline gateway error: {}", e);
                None
            }
        }
    });

    let processed = outputs
        .pop()
        .expect("chain returns at least the raw window");
    let mut processed_packet =
        EEGDataPacket::from_signals(layout, processed.timestamps, processed.signals, ml_result);
    // one report per Signal Quality node; the safety gate (40A) reads these too
    processed_packet.quality = quality;
    let batch = SessionBatch {
        raw: EEGDataPacket::from_signals(layout, window.timestamps, window.signals, None),
        processed: processed_packet,
    };

    tx.send(Arc::new(batch))
        .map_err(|_| "Send error - no receivers or channel full".to_string())?;
    Ok(())
}
