//! Local Whisper STT provider using whisper.cpp via whisper-rs.
//!
//! Processes audio through the app's VAD to detect speech boundaries,
//! then runs Whisper inference on each speech segment. Emits the same
//! [`TranscriptEvent`] types as the Deepgram provider.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;
use tokio::sync::mpsc;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

use crate::error::SttError;
use crate::provider::SttProvider;
use crate::types::{TranscriptEvent, Word};

/// Maximum audio buffer before force-flushing to inference (10 seconds at 16 kHz).
const MAX_BUFFER_SAMPLES: usize = 16_000 * 10;

/// Minimum audio buffer for inference (1.0 seconds).
/// Whisper warns "input is too short" below 1s.
const MIN_BUFFER_SAMPLES: usize = 16_000;
const MIN_PREVIEW_INTERVAL: usize = 2 * 16_000;

enum InferenceKind {
    Preview,
    Final,
}

fn whisper_vad_config() -> fellowshow_audio::VadConfig {
    fellowshow_audio::VadConfig {
        silence_threshold: 0.01,
        frame_threshold: 0.005,
        min_voice_frames: 6,
        // Keep the frames used to confirm speech so the first word is retained.
        pre_buffer_frames: 6,
        ..fellowshow_audio::VadConfig::default()
    }
}

/// Convert i16 PCM samples to f32 in [-1.0, 1.0] range.
fn i16_to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| f32::from(s) / 32768.0).collect()
}

/// Extract transcript text, words, and average confidence from Whisper state.
#[expect(
    clippy::cast_precision_loss,
    reason = "timestamps and word counts are small enough"
)]
fn extract_segments(state: &WhisperState) -> (String, Vec<Word>, f64) {
    let n_segments = state.full_n_segments();
    let mut full_text = String::new();
    let mut words = Vec::new();
    let mut total_confidence: f64 = 0.0;

    for i in 0..n_segments {
        let Some(segment) = state.get_segment(i) else {
            continue;
        };
        let text = segment.to_str_lossy().unwrap_or_default().to_string();
        let start_ts = segment.start_timestamp();
        let end_ts = segment.end_timestamp();

        let start_sec = start_ts as f64 / 100.0;
        let end_sec = end_ts as f64 / 100.0;
        let confidence = 0.9;

        let n_words = text.split_whitespace().count();
        if n_words > 0 {
            let duration_per_word = (end_sec - start_sec) / n_words as f64;
            for (j, word_text) in text.split_whitespace().enumerate() {
                let w_start = start_sec + (j as f64 * duration_per_word);
                let w_end = w_start + duration_per_word;
                words.push(Word {
                    text: word_text.to_lowercase(),
                    start: w_start,
                    end: w_end,
                    confidence,
                    punctuated_word: Some(word_text.to_string()),
                });
            }
        }

        full_text.push_str(&text);
        total_confidence += confidence;
    }

    let avg_confidence = if n_segments > 0 {
        total_confidence / f64::from(n_segments)
    } else {
        0.0
    };

    (full_text.trim().to_string(), words, avg_confidence)
}

/// Local Whisper STT provider.
pub struct WhisperProvider {
    model_path: PathBuf,
    language: Option<String>,
    n_threads: i32,
    cancelled: Arc<AtomicBool>,
}

impl WhisperProvider {
    /// Create a new Whisper provider.
    ///
    /// - `model_path`: path to a GGML model file
    /// - `language`: ISO language code (e.g. "en") or `None` for auto-detect
    /// - `n_threads`: number of CPU threads for inference
    pub fn new(model_path: PathBuf, language: Option<String>, n_threads: i32) -> Self {
        Self {
            model_path,
            language,
            n_threads: n_threads.max(1),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl std::fmt::Debug for WhisperProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhisperProvider")
            .field("model_path", &self.model_path)
            .field("language", &self.language)
            .field("n_threads", &self.n_threads)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl SttProvider for WhisperProvider {
    #[expect(
        clippy::too_many_lines,
        reason = "spawns two blocking tasks with setup; splitting would obscure the pipeline flow"
    )]
    async fn start(
        &self,
        audio_rx: Receiver<Vec<i16>>,
        event_tx: mpsc::Sender<TranscriptEvent>,
    ) -> Result<(), SttError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Ok(());
        }
        if !self.model_path.exists() {
            return Err(SttError::ModelNotFound(format!(
                "Whisper model not found: {}",
                self.model_path.display()
            )));
        }

        let model_path = self.model_path.clone();
        let language = self.language.clone();
        let n_threads = self.n_threads;
        let cancelled = self.cancelled.clone();

        let (inference_tx, mut inference_rx) = mpsc::channel::<(u64, Vec<i16>, InferenceKind)>(4);
        let preview_interval = Arc::new(AtomicUsize::new(MIN_PREVIEW_INTERVAL));
        let preview_pending = Arc::new(AtomicBool::new(false));

        // ── Task 1: VAD + audio accumulation ─────────────────────────────
        let vad_cancelled = cancelled.clone();
        let vad_event_tx = event_tx.clone();
        let vad_preview_interval = preview_interval.clone();
        let vad_preview_pending = preview_pending.clone();
        let vad_handle = tokio::task::spawn_blocking(move || {
            use fellowshow_audio::{AudioFrame, Vad, VadTransition};

            // Higher thresholds than default to avoid sending near-silence
            // to Whisper (which causes hallucinations).
            let mut vad = Vad::new(whisper_vad_config());
            let mut audio_buffer: Vec<i16> = Vec::new();
            let mut buffer_start_ms = 0;
            let mut received = 0u64;
            let mut last_preview_samples = 0;

            loop {
                if vad_cancelled.load(Ordering::SeqCst) {
                    if audio_buffer.len() >= MIN_BUFFER_SAMPLES {
                        let _ = inference_tx.blocking_send((
                            buffer_start_ms,
                            std::mem::take(&mut audio_buffer),
                            InferenceKind::Final,
                        ));
                    }
                    break;
                }

                match audio_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(samples) => {
                        let frame = AudioFrame {
                            timestamp_ms: received * 1_000 / 16_000,
                            samples,
                        };
                        received += frame.samples.len() as u64;
                        let result = vad.process(&frame);

                        if let Some(transition) = result.transition {
                            match transition {
                                VadTransition::SpeechStarted => {
                                    let _ =
                                        vad_event_tx.blocking_send(TranscriptEvent::SpeechStarted);
                                }
                                VadTransition::SpeechEnded => {
                                    last_preview_samples = 0;
                                    if audio_buffer.len() >= MIN_BUFFER_SAMPLES {
                                        let _ = inference_tx.blocking_send((
                                            buffer_start_ms,
                                            std::mem::take(&mut audio_buffer),
                                            InferenceKind::Final,
                                        ));
                                    } else {
                                        audio_buffer.clear();
                                    }
                                }
                            }
                        }

                        for frame in result.frames {
                            if audio_buffer.is_empty() {
                                buffer_start_ms = frame.timestamp_ms;
                            }
                            audio_buffer.extend_from_slice(&frame.samples);
                        }

                        if audio_buffer.len() >= MAX_BUFFER_SAMPLES {
                            let _ = inference_tx.blocking_send((
                                buffer_start_ms,
                                std::mem::take(&mut audio_buffer),
                                InferenceKind::Final,
                            ));
                            last_preview_samples = 0;
                        } else if audio_buffer.len().saturating_sub(last_preview_samples)
                            >= vad_preview_interval.load(Ordering::Relaxed)
                            && inference_tx.capacity() == inference_tx.max_capacity()
                            && !vad_preview_pending.swap(true, Ordering::Relaxed)
                        {
                            if inference_tx
                                .try_send((
                                    buffer_start_ms,
                                    audio_buffer.clone(),
                                    InferenceKind::Preview,
                                ))
                                .is_ok()
                            {
                                last_preview_samples = audio_buffer.len();
                            } else {
                                vad_preview_pending.store(false, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        if audio_buffer.len() >= MIN_BUFFER_SAMPLES {
                            let _ = inference_tx.blocking_send((
                                buffer_start_ms,
                                std::mem::take(&mut audio_buffer),
                                InferenceKind::Final,
                            ));
                        }
                        break;
                    }
                }
            }
        });

        // ── Task 2: Whisper inference ────────────────────────────────────
        let inf_cancelled = cancelled.clone();
        let inf_event_tx = event_tx.clone();
        let inf_handle = tokio::task::spawn_blocking(move || -> Result<(), SttError> {
            let result = (|| {
                let ctx = match WhisperContext::new_with_params(
                    &model_path,
                    WhisperContextParameters::default(),
                ) {
                    Ok(ctx) => ctx,
                    Err(e) => {
                        log::error!("[Whisper] Failed to load model: {e}");
                        return Err(SttError::ModelNotFound(format!(
                            "Failed to load Whisper model: {e}"
                        )));
                    }
                };

                let mut state = match ctx.create_state() {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!("[Whisper] Failed to create state: {e}");
                        return Err(SttError::ParseError(format!(
                            "Failed to create Whisper state: {e}"
                        )));
                    }
                };

                log::info!("[Whisper] Model loaded, ready for inference");
                let _ = inf_event_tx.blocking_send(TranscriptEvent::Connected);

                while let Some((buffer_start_ms, audio_i16, kind)) = inference_rx.blocking_recv() {
                    let preview = matches!(kind, InferenceKind::Preview);
                    if inf_cancelled.load(Ordering::SeqCst) {
                        break;
                    }

                    let audio_f32 = i16_to_f32(&audio_i16);

                    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
                    params.set_language(Some(language.as_deref().unwrap_or("en")));
                    params.set_n_threads(n_threads);
                    params.set_print_progress(false);
                    params.set_print_special(false);
                    params.set_print_realtime(false);
                    params.set_single_segment(false);
                    params.set_token_timestamps(true);
                    params.set_no_speech_thold(0.6);
                    params.set_suppress_blank(true);
                    params.set_suppress_nst(true);
                    let abort_cancelled = Arc::clone(&inf_cancelled);
                    let abort_callback: Box<dyn FnMut() -> bool> =
                        Box::new(move || abort_cancelled.load(Ordering::SeqCst));
                    params.set_abort_callback_safe::<_, Box<dyn FnMut() -> bool>>(Some(
                        abort_callback,
                    ));

                    let start = std::time::Instant::now();
                    if let Err(e) = state.full(params, &audio_f32) {
                        if inf_cancelled.load(Ordering::SeqCst) {
                            break;
                        }
                        if preview {
                            preview_interval.store(MAX_BUFFER_SAMPLES, Ordering::Relaxed);
                            preview_pending.store(false, Ordering::Relaxed);
                            log::warn!("[Whisper] Preview inference failed: {e}");
                            continue;
                        }
                        let _ = inf_event_tx.blocking_send(TranscriptEvent::Preview(String::new()));
                        log::error!("[Whisper] Inference error: {e}");
                        let _ = inf_event_tx.blocking_send(TranscriptEvent::Error(format!(
                            "Whisper inference error: {e}"
                        )));
                        continue;
                    }
                    let elapsed = start.elapsed();

                    let (text, words, confidence) = extract_segments(&state);
                    if preview {
                        // Leave enough time for the final decode on slower devices.
                        let next = usize::try_from(elapsed.as_millis())
                            .unwrap_or(MAX_BUFFER_SAMPLES)
                            .saturating_mul(64)
                            .clamp(MIN_PREVIEW_INTERVAL, MAX_BUFFER_SAMPLES);
                        preview_interval.store(next, Ordering::Relaxed);
                        preview_pending.store(false, Ordering::Relaxed);
                        let _ = inf_event_tx.blocking_send(TranscriptEvent::Preview(text));
                        continue;
                    }

                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "audio sample count fits in f64"
                    )]
                    let audio_duration_s = audio_i16.len() as f64 / 16_000.0;
                    log::info!(
                    "[Whisper] Transcribed {audio_duration_s:.1}s audio in {elapsed:.1?} ({} chars)",
                    text.len()
                );

                    if text.is_empty() {
                        let _ = inf_event_tx.blocking_send(TranscriptEvent::Preview(String::new()));
                    } else {
                        let word_offset = words
                            .first()
                            .and_then(|word| Duration::try_from_secs_f64(word.start).ok())
                            .unwrap_or_default();
                        let start_offset =
                            Duration::from_millis(buffer_start_ms).saturating_add(word_offset);
                        let _ = inf_event_tx.blocking_send(TranscriptEvent::Final {
                            transcript: text,
                            words,
                            confidence,
                            speech_final: true,
                            start_offset: Some(start_offset),
                        });
                    }

                    let _ = inf_event_tx.blocking_send(TranscriptEvent::UtteranceEnd);
                }

                log::info!("[Whisper] Inference task exiting");
                Ok(())
            })();
            if let Err(ref error) = result {
                inf_cancelled.store(true, Ordering::SeqCst);
                let _ = inf_event_tx.blocking_send(TranscriptEvent::Error(error.to_string()));
            }
            result
        });

        let (vad_result, inference_result) = tokio::join!(vad_handle, inf_handle);
        let _ = event_tx.send(TranscriptEvent::Disconnected).await;

        vad_result.map_err(|error| {
            SttError::ConnectionFailed(format!("Whisper audio worker failed: {error}"))
        })?;
        inference_result.map_err(|error| {
            SttError::ConnectionFailed(format!("Whisper inference worker failed: {error}"))
        })?
    }

    fn stop(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn name(&self) -> &'static str {
        "whisper"
    }
}

#[cfg(test)]
mod tests {
    use super::whisper_vad_config;
    use fellowshow_audio::{AudioFrame, Vad, VadTransition};

    #[test]
    fn speech_confirmation_keeps_the_first_voiced_audio_frame() {
        let mut vad = Vad::new(whisper_vad_config());
        let mut onset = Vec::new();
        for index in 0..6_i16 {
            let result = vad.process(&AudioFrame {
                samples: vec![1000 + index; 1024],
                timestamp_ms: 0,
            });
            if result.transition == Some(VadTransition::SpeechStarted) {
                onset = result.frames;
            }
        }
        assert_eq!(onset.len(), 6);
        assert_eq!(onset[0].samples, vec![1000; 1024]);
    }
}
