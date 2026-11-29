use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use super::detection::{FTS5_CONFIDENCE_DECAY, FTS5_MIN_CONFIDENCE, FTS5_RANK0_CONFIDENCE};
use super::local_speech_models::{installed_provider, LocalSpeechModel};
use super::whisper_models::WhisperModel;
use crate::events::{
    AudioLevelPayload, TranscriptPayload, EVENT_AUDIO_LEVEL, EVENT_TRANSCRIPT_FINAL,
    EVENT_TRANSCRIPT_PARTIAL,
};
use crate::state::{AppState, SttSession};

#[derive(serde::Serialize, Clone)]
struct TranslationSwitch {
    abbreviation: String,
    translation_id: i64,
    verse: Option<fellowshow_bible::Verse>,
    source: &'static str,
}

fn emit_translation_switch(
    app: &AppHandle,
    translation_id: i64,
    abbreviation: String,
    source: &'static str,
) {
    let verse = refresh_reading_translation(app, translation_id);
    let _ = app.emit(
        "translation_command",
        TranslationSwitch {
            abbreviation,
            translation_id,
            verse,
            source,
        },
    );
}

struct SttSessionGuard {
    app: AppHandle,
    session_id: u64,
    finished: Arc<tokio::sync::Notify>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for SttSessionGuard {
    fn drop(&mut self) {
        // Provider failures must stop capture and transcript consumption too.
        self.cancelled.store(true, Ordering::SeqCst);
        finish_transcription_session(&self.app, self.session_id, &self.finished);
    }
}

struct CancelCaptureOnDrop(Arc<AtomicBool>);

impl Drop for CancelCaptureOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn finish_transcription_session(app: &AppHandle, session_id: u64, finished: &tokio::sync::Notify) {
    let state: State<'_, Mutex<AppState>> = app.state();
    let is_current_session = state.lock().is_ok_and(|mut app_state| {
        if app_state.stt_session.as_ref().map(|session| session.id) != Some(session_id) {
            return false;
        }

        app_state.stt_session = None;
        app_state.stt_active.store(false, Ordering::SeqCst);
        app_state.audio_active.store(false, Ordering::SeqCst);
        true
    });

    finished.notify_waiters();
    if is_current_session {
        let _ = app.emit("stt_stopped", session_id);
    }
}

/// Truncate a string to at most `max_bytes`, snapping to a valid UTF-8 char boundary.
/// Transcript excerpts appear in logs only inside an operator-started window
/// that ends on its own. The value is the Unix time in ms when it ends.
static TRANSCRIPT_DIAGNOSTICS_UNTIL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
const MAX_TRANSCRIPT_DIAGNOSTICS_MINUTES: u64 = 60;

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// A log-safe description of spoken text: its length, plus an excerpt only
/// while transcript diagnostics are on.
fn transcript_for_log(transcript: &str, max_bytes: usize) -> String {
    if unix_ms() < TRANSCRIPT_DIAGNOSTICS_UNTIL.load(Ordering::Relaxed) {
        format!(
            "{:?} ({} chars)",
            truncate_safe(transcript, max_bytes),
            transcript.len()
        )
    } else {
        format!("{} chars", transcript.len())
    }
}

/// Turns transcript excerpts in logs on for up to an hour, or off with 0.
/// Returns when the window ends, in Unix ms, or 0 when it is off.
#[tauri::command]
#[expect(
    clippy::unnecessary_wraps,
    reason = "Tauri commands return Result at the IPC boundary"
)]
pub fn set_transcript_diagnostics(minutes: u64) -> Result<u64, String> {
    let until = if minutes == 0 {
        0
    } else {
        unix_ms() + minutes.min(MAX_TRANSCRIPT_DIAGNOSTICS_MINUTES) * 60_000
    };
    TRANSCRIPT_DIAGNOSTICS_UNTIL.store(until, Ordering::Relaxed);
    log::info!(
        "[DIAG] Transcript diagnostics {}",
        if until == 0 { "off" } else { "on" }
    );
    Ok(until)
}

fn truncate_safe(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
use fellowshow_audio::{AudioConfig, AudioFrame};
use fellowshow_stt::{
    DeepgramClient, OpenAiCompatibleConfig, OpenAiCompatibleSttProvider, OpenAiRealtimeSttProvider,
    SttConfig, SttProvider, TranscriptEvent, OPENAI_LIVE_MODEL, OPENAI_LIVE_SAMPLE_RATE,
};

#[derive(Serialize)]
pub struct DeepgramConnectionTest {
    pub ok: bool,
    pub message: String,
}

#[tauri::command]
pub async fn test_deepgram_connection(api_key: String) -> Result<DeepgramConnectionTest, String> {
    let resolved_api_key = if api_key.trim().is_empty() {
        std::env::var("DEEPGRAM_API_KEY").unwrap_or_default()
    } else {
        api_key.trim().to_string()
    };

    if resolved_api_key.is_empty() {
        return Ok(DeepgramConnectionTest {
            ok: false,
            message: "No Deepgram API key provided.".to_string(),
        });
    }

    let response = reqwest::Client::new()
        .get("https://api.deepgram.com/v1/projects")
        .timeout(Duration::from_secs(15))
        .header("Authorization", format!("Token {resolved_api_key}"))
        .send()
        .await
        .map_err(|e| format!("Could not reach Deepgram: {e}"))?;

    if response.status().is_success() {
        return Ok(DeepgramConnectionTest {
            ok: true,
            message: "Deepgram connection verified.".to_string(),
        });
    }

    let status = response.status();
    let message = match status.as_u16() {
        401 | 403 => "Deepgram rejected this API key.".to_string(),
        429 => "Deepgram rate limited the connection test. Try again shortly.".to_string(),
        _ => format!("Deepgram returned HTTP {status}."),
    };

    Ok(DeepgramConnectionTest { ok: false, message })
}

#[tauri::command]
pub async fn test_openai_connection(api_key: String) -> Result<DeepgramConnectionTest, String> {
    test_bearer_connection(
        "https://api.openai.com/v1/models",
        api_key,
        "OPENAI_API_KEY",
        "OpenAI",
    )
    .await
}

#[tauri::command]
pub async fn test_groq_connection(api_key: String) -> Result<DeepgramConnectionTest, String> {
    test_bearer_connection(
        "https://api.groq.com/openai/v1/models",
        api_key,
        "GROQ_API_KEY",
        "Groq",
    )
    .await
}

async fn test_bearer_connection(
    url: &str,
    api_key: String,
    env_var: &str,
    provider_name: &str,
) -> Result<DeepgramConnectionTest, String> {
    let resolved_api_key = if api_key.trim().is_empty() {
        std::env::var(env_var).unwrap_or_default()
    } else {
        api_key.trim().to_string()
    };

    if resolved_api_key.is_empty() {
        return Ok(DeepgramConnectionTest {
            ok: false,
            message: format!("No {provider_name} API key provided."),
        });
    }

    let response = reqwest::Client::new()
        .get(url)
        .timeout(Duration::from_secs(15))
        .bearer_auth(resolved_api_key)
        .send()
        .await
        .map_err(|e| format!("Could not reach {provider_name}: {e}"))?;

    if response.status().is_success() {
        return Ok(DeepgramConnectionTest {
            ok: true,
            message: format!("{provider_name} connection verified."),
        });
    }

    let status = response.status();
    let message = match status.as_u16() {
        401 | 403 => format!("{provider_name} rejected this API key."),
        429 => format!("{provider_name} rate limited the connection test. Try again shortly."),
        _ => format!("{provider_name} returned HTTP {status}."),
    };

    Ok(DeepgramConnectionTest { ok: false, message })
}

/// Start the full audio-capture-to-transcription pipeline.
///
/// 1. Opens the microphone via cpal (on a dedicated thread so the non-Send
///    `AudioCapture` never crosses thread boundaries).
/// 2. Connects to the selected STT provider (Deepgram cloud or Whisper local).
/// 3. Fans audio out to both the level meter (emits `audio_level` events) and STT.
/// 4. Receives transcripts and emits `transcript_partial` / `transcript_final` events.
/// 5. On final transcripts, runs the detection pipeline and emits `verse_detected` events.
#[expect(
    clippy::too_many_lines,
    reason = "pipeline setup is inherently complex"
)]
#[expect(clippy::too_many_arguments, reason = "Tauri command arguments")]
#[tauri::command]
pub async fn start_transcription(
    app: AppHandle,
    state: State<'_, Mutex<AppState>>,
    api_key: String,
    device_id: Option<String>,
    gain: Option<f32>,
    provider: Option<String>,
    sermon_id: Option<String>,
    cloud_model: Option<String>,
    whisper_model: Option<WhisperModel>,
    local_speech_model: Option<LocalSpeechModel>,
) -> Result<u64, String> {
    let provider_name = provider.as_deref().unwrap_or("deepgram");
    let cloud_model = match provider_name {
        "openai" | "groq" => Some(super::cloud_speech_models::resolve_model(
            provider_name,
            cloud_model.as_deref(),
        )?),
        _ => cloud_model.as_deref(),
    };
    let capture_sample_rate = if provider_name == "openai" && cloud_model == Some(OPENAI_LIVE_MODEL)
    {
        OPENAI_LIVE_SAMPLE_RATE
    } else {
        16_000
    };
    #[cfg(not(feature = "whisper"))]
    let _ = whisper_model;

    let (stt_provider, session_id, cancelled, finished, stt_active, audio_active) = {
        let mut app_state = state.lock().map_err(|e| e.to_string())?;
        if app_state.stt_session.is_some() {
            return Err("Transcription is already running or stopping".into());
        }

        // ── 2. Build the STT provider ───────────────────────────────────────
        let stt_provider: Box<dyn SttProvider> = match (provider_name, local_speech_model) {
            ("whisper", Some(model)) => Box::new(installed_provider(&app, model)?),
            #[cfg(feature = "whisper")]
            ("whisper", None) => {
                let model_path = super::whisper_models::installed_model_path(
                    &app,
                    whisper_model.unwrap_or_default(),
                )
                .ok_or("Download a Whisper model in Settings → Speech before starting.")?;

                let parallelism = std::thread::available_parallelism().map_or(4, usize::from);
                let n_threads = i32::try_from(parallelism / 2).unwrap_or(2).max(1);

                log::info!(
                "Starting Whisper transcription: model={}, threads={n_threads}, device_id={device_id:?}",
                model_path.display()
            );

                Box::new(fellowshow_stt::WhisperProvider::new(
                    model_path, None, n_threads,
                ))
            }
            #[cfg(not(feature = "whisper"))]
            ("whisper", None) => {
                return Err("Whisper support not compiled. Rebuild with --features whisper".into());
            }
            ("openai" | "groq", _) => {
                let env_var = if provider_name == "openai" {
                    "OPENAI_API_KEY"
                } else {
                    "GROQ_API_KEY"
                };
                let resolved_api_key = if api_key.trim().is_empty() {
                    std::env::var(env_var).unwrap_or_default()
                } else {
                    api_key.trim().to_string()
                };

                if resolved_api_key.is_empty() {
                    let label = if provider_name == "openai" {
                        "OpenAI"
                    } else {
                        "Groq"
                    };
                    return Err(format!(
                        "No {label} API key provided. Set it in Settings or via {env_var} env var."
                    ));
                }

                let (endpoint, provider_label) = if provider_name == "openai" {
                    ("https://api.openai.com/v1/audio/transcriptions", "OpenAI")
                } else {
                    (
                        "https://api.groq.com/openai/v1/audio/transcriptions",
                        "Groq",
                    )
                };

                let model = cloud_model.ok_or("No transcription model is configured.")?;
                log::info!(
                    "Starting {provider_label} transcription: model={model}, device_id={device_id:?}, gain={gain:?}"
                );

                if model == OPENAI_LIVE_MODEL {
                    Box::new(OpenAiRealtimeSttProvider::new(resolved_api_key))
                } else {
                    Box::new(OpenAiCompatibleSttProvider::new(OpenAiCompatibleConfig {
                        api_key: resolved_api_key,
                        endpoint: endpoint.into(),
                        model: model.into(),
                        provider_name: provider_label,
                        sample_rate: capture_sample_rate,
                    }))
                }
            }
            _ => {
                // Deepgram (default)
                let resolved_api_key = if api_key.trim().is_empty() {
                    std::env::var("DEEPGRAM_API_KEY").unwrap_or_default()
                } else {
                    api_key.trim().to_string()
                };

                if resolved_api_key.is_empty() {
                    return Err(
                    "No Deepgram API key provided. Set it in Settings or via DEEPGRAM_API_KEY env var."
                        .into(),
                );
                }

                log::info!(
                    "Starting Deepgram transcription: device_id={device_id:?}, gain={gain:?}"
                );

                let stt_config = SttConfig {
                    api_key: resolved_api_key,
                    model: super::cloud_speech_models::resolve_model("deepgram", cloud_model)?
                        .to_owned(),
                    sample_rate: 16_000,
                    encoding: "linear16".to_string(),
                    language: None,
                };

                Box::new(DeepgramClient::new(stt_config))
            }
        };

        let session_id = app_state.next_stt_session_id;
        app_state.next_stt_session_id = app_state.next_stt_session_id.wrapping_add(1).max(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(tokio::sync::Notify::new());
        app_state.stt_session = Some(SttSession {
            id: session_id,
            cancelled: cancelled.clone(),
            finished: finished.clone(),
        });
        app_state.stt_active.store(true, Ordering::SeqCst);
        app_state.audio_active.store(true, Ordering::SeqCst);
        (
            stt_provider,
            session_id,
            cancelled,
            finished,
            app_state.stt_active.clone(),
            app_state.audio_active.clone(),
        )
    };

    // ── 3. Prepare channels ─────────────────────────────────────────────
    let (audio_send_tx, audio_send_rx) = crossbeam_channel::bounded::<Vec<i16>>(64);

    // ── 4. Spawn the audio-capture + fan-out thread ─────────────────────
    // cpal's `Stream` (inside `AudioCapture`) is !Send, so we must create
    // and drop it on the same thread. This thread:
    //   a) starts the cpal capture
    //   b) reads AudioFrames
    //   c) computes levels → emits audio_level events
    //   d) forwards samples to STT provider via crossbeam
    let gain_val = gain.unwrap_or(1.0).clamp(0.0, 2.0);
    let fan_cancelled = cancelled.clone();
    let fan_app = app.clone();
    let audio_started_at = Arc::new(AtomicU64::new(0));
    let fan_audio_started_at = audio_started_at.clone();

    let fanout_result = std::thread::Builder::new()
        .name("audio-fanout".into())
        .spawn(move || {
            let config = AudioConfig {
                device_id,
                sample_rate: capture_sample_rate,
                gain: gain_val,
            };

            let (audio_tx, audio_rx) = crossbeam_channel::bounded::<AudioFrame>(64);

            let (recording, writer) = match sermon_id {
                Some(id) => match super::sermon_audio::start(&fan_app, &id) {
                    Ok((sink, writer)) => (Some(sink), Some(writer)),
                    Err(error) => {
                        let _ = fan_app.emit("sermon_audio_error", error);
                        (None, None)
                    }
                },
                None => (None, None),
            };

            // Start capture on THIS thread — AudioCapture stays here.
            let error_app = fan_app.clone();
            let on_error: fellowshow_audio::capture::StreamErrorHandler =
                Arc::new(move |message: String| {
                    let _ = error_app.emit("stt_error", message);
                });
            let capture =
                match fellowshow_audio::capture::start(config, audio_tx, recording, Some(on_error))
                {
                    Ok(c) => c,
                    Err(e) => {
                        let message = match &e {
                            fellowshow_audio::error::AudioError::DeviceNotFound(detail) => {
                                detail.clone()
                            }
                            _ => format!("Failed to start audio capture: {e}"),
                        };
                        log::error!("{message}");
                        let _ = fan_app.emit("stt_error", message);
                        fan_cancelled.store(true, Ordering::SeqCst);
                        return;
                    }
                };

            log::info!("Audio capture started on fanout thread");

            let mut frame_count: u64 = 0;
            let mut dropped_audio_frames: u64 = 0;

            loop {
                if fan_cancelled.load(Ordering::SeqCst) {
                    break;
                }

                match audio_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(frame) => {
                        frame_count += 1;
                        if frame_count == 1 {
                            let duration_ms =
                                frame.samples.len() as u64 * 1_000 / u64::from(capture_sample_rate);
                            fan_audio_started_at.store(
                                frame.timestamp_ms.saturating_sub(duration_ms),
                                Ordering::Release,
                            );
                        }

                        // (a) Compute audio levels at ~15 Hz
                        //     At 16 kHz with ~1024-sample frames, every 4th frame is ~15 Hz.
                        if frame_count.is_multiple_of(4) {
                            let level = fellowshow_audio::meter::compute_level(&frame.samples);
                            let _ = fan_app.emit(
                                EVENT_AUDIO_LEVEL,
                                AudioLevelPayload {
                                    rms: level.rms,
                                    peak: level.peak,
                                },
                            );
                        }

                        // (b) Forward all audio to STT provider
                        if audio_send_tx.try_send(frame.samples).is_err() {
                            dropped_audio_frames += 1;
                            if dropped_audio_frames == 1 || dropped_audio_frames.is_multiple_of(100)
                            {
                                log::warn!(
                                    "Audio backpressure dropped {dropped_audio_frames} frame(s)"
                                );
                            }
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }

            // Dropping `capture` stops the cpal stream.
            capture.stop();
            if let Some(writer) = writer {
                if writer.join().is_err() {
                    let _ = fan_app.emit(
                        "sermon_audio_error",
                        "The audio writer stopped unexpectedly.",
                    );
                }
            }
            log::info!("Audio capture stopped on fanout thread");
        });

    let fanout_thread = match fanout_result {
        Ok(thread) => thread,
        Err(error) => {
            cancelled.store(true, Ordering::SeqCst);
            stt_active.store(false, Ordering::SeqCst);
            audio_active.store(false, Ordering::SeqCst);
            finish_transcription_session(&app, session_id, &finished);
            return Err(format!("Failed to spawn audio fanout thread: {error}"));
        }
    };

    // ── 5. Spawn the STT provider on the tokio runtime ──────────────────
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TranscriptEvent>(64);

    let provider_log_name = stt_provider.name().to_string();
    // Keep the session reserved until transcript delivery and detection workers finish.
    let session_guard = Arc::new(SttSessionGuard {
        app: app.clone(),
        session_id,
        finished: finished.clone(),
        cancelled: cancelled.clone(),
    });
    let provider_guard = Arc::clone(&session_guard);

    // Task A: run the STT provider (Deepgram WS+REST or Whisper local).
    tauri::async_runtime::spawn(async move {
        let _cancel_capture = CancelCaptureOnDrop(provider_guard.cancelled.clone());
        let provider_events = event_tx.clone();
        let result = run_stt_provider(
            stt_provider.as_ref(),
            audio_send_rx,
            event_tx,
            &provider_guard.cancelled,
        )
        .await;
        if let Err(e) = result {
            log::error!("[STT-{provider_log_name}] Provider failed: {e}");
            let _ = provider_events
                .send(TranscriptEvent::Error(e.to_string()))
                .await;
        }
        drop(provider_events);
        provider_guard.cancelled.store(true, Ordering::SeqCst);
        // Do not permit a replacement session until the microphone is released.
        if !matches!(
            tokio::task::spawn_blocking(move || fanout_thread.join()).await,
            Ok(Ok(()))
        ) {
            log::warn!("Audio fanout thread did not shut down cleanly");
        }
        log::info!("[STT-{provider_log_name}] Provider task exited");
    });

    // Task B: consume TranscriptEvents, emit to frontend, run detection
    let evt_cancelled = cancelled;
    let event_app = app.clone();

    // Background semantic detection channel — non-blocking, drops if busy
    let (semantic_tx, mut semantic_rx) = tokio::sync::mpsc::channel::<String>(4);

    // Background detection channel — direct + reading mode, non-blocking
    let (detect_tx, mut detect_rx) = tokio::sync::mpsc::channel::<String>(16);

    // Deepgram can split one spoken reference or quote across several finalized
    // chunks. Keep sentence-sized buffers so both direct parsing and FTS5 see
    // the complete utterance.
    let mut direct_sentence_buffer = fellowshow_detection::SentenceBuffer::new();
    let mut semantic_sentence_buffer = fellowshow_detection::SentenceBuffer::new();

    // Spawn semantic detection worker (runs ONNX inference without blocking transcript).
    // Uses spawn_blocking so ONNX doesn't starve the tokio async runtime
    // (WebSocket readers, event emitters, etc.).
    let sem_app = app.clone();
    let semantic_guard = Arc::clone(&session_guard);
    tauri::async_runtime::spawn(async move {
        while let Some(text) = semantic_rx.recv().await {
            if semantic_guard.cancelled.load(Ordering::SeqCst) {
                break;
            }
            let app_clone = sem_app.clone();
            let _ = tokio::task::spawn_blocking(move || {
                run_semantic_detection(&app_clone, &text);
            })
            .await;
        }
    });

    // Spawn detection worker (runs direct detection + reading mode without blocking
    // transcript delivery). Uses spawn_blocking so mutex locks and DB I/O don't
    // starve the tokio runtime.
    let det_app = app.clone();
    let detection_guard = Arc::clone(&session_guard);
    tauri::async_runtime::spawn(async move {
        while let Some(transcript) = detect_rx.recv().await {
            if detection_guard.cancelled.load(Ordering::SeqCst) {
                break;
            }
            let app_clone = det_app.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let direct_found = run_direct_detection(&app_clone, &transcript);
                let reading_text = if is_next_verse_request(&transcript) {
                    "next verse"
                } else {
                    &transcript
                };
                check_reading_mode(&app_clone, reading_text, direct_found);
            })
            .await;
        }
    });

    tauri::async_runtime::spawn(async move {
        let _session_guard = session_guard;
        let mut dropped_direct_jobs: u64 = 0;
        let mut dropped_semantic_jobs: u64 = 0;
        let mut last_error = None;
        let mut partial_next_handled = false;
        let mut unavailable_translation = None;
        while let Some(event) = event_rx.recv().await {
            if evt_cancelled.load(Ordering::SeqCst)
                && matches!(
                    &event,
                    TranscriptEvent::Partial { .. }
                        | TranscriptEvent::Preview(_)
                        | TranscriptEvent::SpeechStarted
                        | TranscriptEvent::Connected
                )
            {
                continue;
            }

            match event {
                TranscriptEvent::Preview(text) => {
                    let _ = event_app.emit(
                        EVENT_TRANSCRIPT_PARTIAL,
                        TranscriptPayload {
                            text,
                            is_final: false,
                            confidence: 0.0,
                            timestamp: None,
                        },
                    );
                }
                TranscriptEvent::Partial { transcript, .. } => {
                    if !transcript.is_empty() {
                        let t0 = std::time::Instant::now();
                        let _ = event_app.emit(
                            EVENT_TRANSCRIPT_PARTIAL,
                            TranscriptPayload {
                                text: transcript.clone(),
                                is_final: false,
                                confidence: 0.0,
                                timestamp: None,
                            },
                        );

                        // Check for translation commands on partials too (cheap string matching)
                        // This makes translation switching feel instant without waiting for speech_final
                        if let Some(version) = check_translation_command(&event_app, &transcript) {
                            if unavailable_translation.as_ref() != Some(&version) {
                                let _ = event_app.emit("translation_unavailable", &version);
                                unavailable_translation = Some(version);
                            }
                        }
                        if !partial_next_handled
                            && transcript.to_ascii_lowercase().contains("verse")
                            && try_advance_next_verse(&event_app, &transcript)
                        {
                            partial_next_handled = true;
                        }
                        log::debug!("[EVT] Partial processed in {:?}", t0.elapsed());
                    }
                }
                TranscriptEvent::Final {
                    transcript,
                    confidence,
                    speech_final,
                    start_offset,
                    ..
                } => {
                    if !transcript.is_empty() {
                        let t0 = std::time::Instant::now();
                        // Emit as permanent transcript segment IMMEDIATELY
                        // (never blocked by detection work)
                        let _ = event_app.emit(
                            EVENT_TRANSCRIPT_FINAL,
                            TranscriptPayload {
                                text: transcript.clone(),
                                is_final: true,
                                confidence,
                                timestamp: start_offset.and_then(|offset| {
                                    let start = audio_started_at.load(Ordering::Acquire);
                                    let offset_ms = u64::try_from(offset.as_millis()).ok()?;
                                    (start != 0).then(|| start.saturating_add(offset_ms))
                                }),
                            },
                        );

                        // Check for translation commands (cheap, <1ms, stays inline)
                        if evt_cancelled.load(Ordering::SeqCst) {
                            continue;
                        }
                        if let Some(version) = check_translation_command(&event_app, &transcript) {
                            if unavailable_translation.as_ref() != Some(&version) {
                                let _ = event_app.emit("translation_unavailable", &version);
                                unavailable_translation = Some(version);
                            }
                        }

                        // A bare "next" waits for a final fragment so a partial
                        // "next chapter" cannot accidentally advance one verse.
                        if !partial_next_handled && try_advance_next_verse(&event_app, &transcript)
                        {
                            partial_next_handled = true;
                        }

                        // Fire-and-forget: detection runs in background thread pool.
                        // Event consumer proceeds immediately to next transcript.
                        let next_already_handled =
                            partial_next_handled && is_next_verse_request(&transcript);
                        if !next_already_handled && detect_tx.try_send(transcript.clone()).is_err()
                        {
                            dropped_direct_jobs += 1;
                            if dropped_direct_jobs == 1 || dropped_direct_jobs.is_multiple_of(25) {
                                log::warn!(
                                    "Detection backpressure dropped {dropped_direct_jobs} direct job(s)"
                                );
                            }
                        }

                        // Also inspect the completed utterance. This recovers
                        // references split across chunks such as "John
                        // chapter" followed by "1:14".
                        if !next_already_handled {
                            if let Some(sentence) = direct_sentence_buffer.append(&transcript) {
                                if sentence.trim() != transcript.trim()
                                    && detect_tx.try_send(sentence).is_err()
                                {
                                    dropped_direct_jobs += 1;
                                    if dropped_direct_jobs == 1
                                        || dropped_direct_jobs.is_multiple_of(25)
                                    {
                                        log::warn!(
                                        "Detection backpressure dropped {dropped_direct_jobs} direct job(s)"
                                    );
                                    }
                                }
                            }
                        }

                        if speech_final {
                            if let Some(sentence) = direct_sentence_buffer.force_flush() {
                                if sentence.trim() != transcript.trim()
                                    && detect_tx.try_send(sentence).is_err()
                                {
                                    dropped_direct_jobs += 1;
                                    if dropped_direct_jobs == 1
                                        || dropped_direct_jobs.is_multiple_of(25)
                                    {
                                        log::warn!(
                                            "Detection backpressure dropped {dropped_direct_jobs} direct job(s)"
                                        );
                                    }
                                }
                            }
                            partial_next_handled = false;
                            unavailable_translation = None;
                        }

                        // Send every is_final fragment to FTS5 immediately so
                        // short exact quotes appear without waiting for a pause.
                        if semantic_tx.try_send(transcript.clone()).is_err() {
                            dropped_semantic_jobs += 1;
                            if dropped_semantic_jobs == 1
                                || dropped_semantic_jobs.is_multiple_of(25)
                            {
                                log::warn!(
                                    "Detection backpressure dropped {dropped_semantic_jobs} semantic job(s)"
                                );
                            }
                        }

                        // Also search the completed utterance. This recovers
                        // quotes split across multiple Deepgram final chunks.
                        if let Some(sentence) = semantic_sentence_buffer.append(&transcript) {
                            if sentence.trim() != transcript.trim()
                                && semantic_tx.try_send(sentence).is_err()
                            {
                                dropped_semantic_jobs += 1;
                                if dropped_semantic_jobs == 1
                                    || dropped_semantic_jobs.is_multiple_of(25)
                                {
                                    log::warn!(
                                        "Detection backpressure dropped {dropped_semantic_jobs} semantic job(s)"
                                    );
                                }
                            }
                        }

                        if speech_final {
                            if let Some(sentence) = semantic_sentence_buffer.force_flush() {
                                if sentence.trim() != transcript.trim()
                                    && semantic_tx.try_send(sentence).is_err()
                                {
                                    dropped_semantic_jobs += 1;
                                    if dropped_semantic_jobs == 1
                                        || dropped_semantic_jobs.is_multiple_of(25)
                                    {
                                        log::warn!(
                                            "Detection backpressure dropped {dropped_semantic_jobs} semantic job(s)"
                                        );
                                    }
                                }
                            }
                        }

                        log::debug!(
                            "[EVT] Final processed in {:?} ({} chars)",
                            t0.elapsed(),
                            transcript.len()
                        );
                    }
                }
                TranscriptEvent::UtteranceEnd => {
                    partial_next_handled = false;
                    if let Some(sentence) = direct_sentence_buffer.force_flush() {
                        if detect_tx.try_send(sentence).is_err() {
                            dropped_direct_jobs += 1;
                            if dropped_direct_jobs == 1 || dropped_direct_jobs.is_multiple_of(25) {
                                log::warn!(
                                    "Detection backpressure dropped {dropped_direct_jobs} direct job(s)"
                                );
                            }
                        }
                    }
                    if let Some(sentence) = semantic_sentence_buffer.force_flush() {
                        if semantic_tx.try_send(sentence).is_err() {
                            dropped_semantic_jobs += 1;
                            if dropped_semantic_jobs == 1
                                || dropped_semantic_jobs.is_multiple_of(25)
                            {
                                log::warn!(
                                    "Detection backpressure dropped {dropped_semantic_jobs} semantic job(s)"
                                );
                            }
                        }
                    }
                }
                TranscriptEvent::SpeechStarted => {
                    partial_next_handled = false;
                    let _ = event_app.emit("stt_speech_started", ());
                }
                TranscriptEvent::Error(msg) => {
                    log::error!("[STT] Error: {msg}");
                    if last_error.as_ref() != Some(&msg) {
                        last_error = Some(msg.clone());
                        let _ = event_app.emit("stt_error", msg);
                    }
                }
                TranscriptEvent::Connected => {
                    last_error = None;
                    log::info!("[STT] Connected");
                    let _ = event_app.emit("stt_connected", ());
                }
                TranscriptEvent::Disconnected => {
                    log::warn!("[STT] Disconnected");
                    let _ = event_app.emit("stt_disconnected", ());
                }
            }
        }

        log::info!("Transcript event consumer task exited");
    });

    Ok(session_id)
}

async fn wait_for_session_cancellation(cancelled: &AtomicBool) {
    while !cancelled.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const STT_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

async fn run_stt_provider(
    provider: &dyn SttProvider,
    audio_rx: crossbeam_channel::Receiver<Vec<i16>>,
    event_tx: tokio::sync::mpsc::Sender<TranscriptEvent>,
    cancelled: &AtomicBool,
) -> Result<(), fellowshow_stt::SttError> {
    if cancelled.load(Ordering::SeqCst) {
        return Ok(());
    }
    let run_provider = provider.start(audio_rx, event_tx);
    tokio::pin!(run_provider);
    tokio::select! {
        result = &mut run_provider => result,
        () = wait_for_session_cancellation(cancelled) => {
            // Capture observes the same flag and closes audio input. Let its
            // last captured words finish before cancelling an unresponsive provider.
            if let Ok(result) = tokio::time::timeout(STT_SHUTDOWN_GRACE, &mut run_provider).await {
                result
            } else {
                provider.stop();
                run_provider.await
            }
        }
    }
}

#[cfg(test)]
#[path = "stt_lifecycle_tests.rs"]
mod lifecycle_tests;

/// Run direct (regex/pattern) detection only. Instant, no ONNX.
/// Uses SEPARATE Mutex<DirectDetector> and Mutex<DetectionMerger> so it
/// never blocks on the semantic worker, and cooldown state persists across calls.
/// Returns true if high-confidence results were found (>= 0.90).
#[expect(
    clippy::similar_names,
    reason = "merger and merged are naturally named"
)]
fn run_direct_detection(app: &AppHandle, transcript: &str) -> bool {
    use fellowshow_detection::{DetectionMerger, DirectDetector};

    let t0 = std::time::Instant::now();
    let detector_state: State<'_, Mutex<DirectDetector>> = app.state();
    let mut detector = match detector_state.lock() {
        Ok(d) => d,
        Err(e) => {
            log::error!("Failed to lock DirectDetector: {e}");
            return false;
        }
    };
    let direct_results = detector
        .detect(transcript)
        .into_iter()
        .last()
        .into_iter()
        .collect::<Vec<_>>();
    drop(detector); // Release immediately

    if direct_results.is_empty() {
        return false;
    }

    // Merge using the managed merger (persists cooldown state across calls,
    // preventing duplicate emissions when running on both partials and finals)
    let merger_state: State<'_, Mutex<DetectionMerger>> = app.state();
    let mut merger = match merger_state.lock() {
        Ok(m) => m,
        Err(e) => {
            log::error!("Failed to lock DetectionMerger: {e}");
            return false;
        }
    };
    let merged = merger.merge(direct_results, vec![]);
    drop(merger);
    if merged.is_empty() {
        return false;
    }

    // Resolve verse info from DB (needs AppState, but only briefly for DB lookup)
    let app_managed: State<'_, Mutex<AppState>> = app.state();
    let Ok(app_state) = app_managed.lock() else {
        log::error!("[DET-DIRECT] Failed to lock AppState for verse resolution");
        return false;
    };
    let results: Vec<super::detection::DetectionResult> = merged
        .iter()
        .filter_map(|m| super::detection::to_result(&app_state, m))
        .collect();
    let has_high_confidence = results.iter().any(|result| result.confidence >= 0.90);

    for r in &results {
        log::info!(
            "[DET-DIRECT] Found: {} ({:.0}%)",
            r.verse_ref,
            r.confidence * 100.0
        );
    }
    drop(app_state);
    let _ = app.emit("verse_detections", &results);
    // Logs record timings and sizes only. Spoken words stay out of them.
    log::info!(
        "[DET-DIRECT] Detection took {:?} for {}",
        t0.elapsed(),
        transcript_for_log(transcript, 50)
    );
    has_high_confidence
}

/// Run FTS5-only detection. ONNX/vector pipeline is skipped for speed.
/// FTS5 phrase match finds exact scripture quotes; direct detection handles
/// verse references; ONNX can be re-enabled later with parallelized vector search.
fn run_semantic_detection(app: &AppHandle, transcript: &str) {
    let t0 = std::time::Instant::now();
    log::info!(
        "[DET-SEMANTIC] Running on {}",
        transcript_for_log(transcript, 80)
    );

    // FTS5 BM25 phrase search (~5ms)
    let (database, searched_translation_id) = {
        let managed: State<'_, Mutex<AppState>> = app.state();
        let Ok(app_state) = managed.lock() else {
            log::error!("Failed to lock AppState for FTS5");
            return;
        };
        (app_state.bible_db.clone(), app_state.active_translation_id)
    };

    let Some(database) = database else {
        log::info!("[DET-SEMANTIC] No Bible database");
        return;
    };
    let Ok(fts) = database.search_verses_bm25(transcript, 10) else {
        log::info!("[DET-SEMANTIC] No FTS5 results");
        return;
    };
    if fts.is_empty() {
        log::info!("[DET-SEMANTIC] No FTS5 results");
        return;
    }

    maybe_switch_translation_from_quote(app, transcript, &fts, searched_translation_id);

    // Build results directly from FTS5 hits — no ONNX, no vector search.
    // Resolve verse text from DB for each FTS5 hit.
    let managed: State<'_, Mutex<AppState>> = app.state();
    let Ok(app_state) = managed.lock() else {
        log::error!("Failed to lock AppState for verse resolution");
        return;
    };

    let results: Vec<super::detection::DetectionResult> = fts
        .iter()
        .enumerate()
        .filter_map(|(rank, hit)| {
            #[expect(clippy::cast_precision_loss, reason = "rank is small")]
            let confidence = FTS5_RANK0_CONFIDENCE - (rank as f64 * FTS5_CONFIDENCE_DECAY);
            if confidence < FTS5_MIN_CONFIDENCE {
                return None;
            }

            // Resolve verse text from active translation
            let verse_text = app_state
                .bible_db
                .as_ref()
                .and_then(|db| {
                    db.get_verse(
                        app_state.active_translation_id,
                        hit.book_number,
                        hit.chapter,
                        hit.verse,
                    )
                    .ok()
                    .flatten()
                })
                .map(|v| v.text)
                .unwrap_or_default();

            Some(super::detection::DetectionResult {
                verse_ref: format!("{} {}:{}", hit.book_name, hit.chapter, hit.verse),
                verse_text,
                book_name: hit.book_name.clone(),
                book_number: hit.book_number,
                chapter: hit.chapter,
                verse: hit.verse,
                verse_end: None,
                verse_parts: Vec::new(),
                translation_id: app_state.active_translation_id,
                confidence,
                source: "semantic".to_string(),
                auto_queued: rank == 0 && confidence >= 0.80,
                transcript_snippet: truncate_safe(transcript, 100).to_string(),
                is_chapter_only: false,
            })
        })
        .collect();

    if results.is_empty() {
        log::info!("[DET-SEMANTIC] No detections");
        return;
    }

    for r in &results {
        log::info!(
            "[DET-SEMANTIC] Found: {} ({:.0}% {}) auto_q={}",
            r.verse_ref,
            r.confidence * 100.0,
            r.source,
            r.auto_queued
        );
    }
    drop(app_state);
    let _ = app.emit("verse_detections", &results);
    log::info!("[DET-SEMANTIC] Total: {:?}", t0.elapsed());
}

fn maybe_switch_translation_from_quote(
    app: &AppHandle,
    transcript: &str,
    passages: &[fellowshow_bible::Bm25Result],
    searched_translation_id: i64,
) {
    // A spoken version name always wins over inference, including when both
    // occur in the same transcript fragment.
    let detector: State<'_, Mutex<fellowshow_detection::DirectDetector>> = app.state();
    let Ok(detector) = detector.try_lock() else {
        return;
    };
    if detector.detect_translation_command(transcript).is_some() {
        return;
    }
    drop(detector);

    let managed: State<'_, Mutex<AppState>> = app.state();
    let Ok(state) = managed.lock() else {
        return;
    };
    if state.active_translation_id != searched_translation_id
        || state
            .stt_session
            .as_ref()
            .is_none_or(|session| session.cancelled.load(Ordering::SeqCst))
        || state
            .translation_changed_at
            .is_some_and(|changed| changed.elapsed() < Duration::from_secs(5))
    {
        return;
    }
    let Some(database) = state.bible_db.clone() else {
        return;
    };
    let Some(session_id) = state.stt_session.as_ref().map(|session| session.id) else {
        return;
    };
    drop(state);

    // Neither matching words nor comparing installed versions holds AppState.
    let Some(translation) =
        super::translation_detection::infer_from_quote(&database, transcript, passages)
    else {
        return;
    };
    let Ok(mut state) = managed.lock() else {
        return;
    };
    if state.active_translation_id != searched_translation_id
        || state.stt_session.as_ref().is_none_or(|session| {
            session.id != session_id || session.cancelled.load(Ordering::SeqCst)
        })
        || state
            .translation_changed_at
            .is_some_and(|changed| changed.elapsed() < Duration::from_secs(5))
        || state
            .bible_db
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, &database))
    {
        return;
    }
    if translation.id == state.active_translation_id {
        return;
    }
    state.active_translation_id = translation.id;
    state.translation_changed_at = Some(std::time::Instant::now());
    drop(state);
    log::info!(
        "[BIBLE] Detected distinctive wording from {}",
        translation.abbreviation
    );
    emit_translation_switch(app, translation.id, translation.abbreviation, "quote");
}

fn is_next_verse_request(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_matches(|ch: char| !ch.is_alphanumeric())
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "next"
            | "next please"
            | "go next"
            | "go to the next"
            | "next verse"
            | "next verse please"
            | "the next verse"
            | "go to next verse"
            | "go to the next verse"
            | "move to next verse"
            | "move to the next verse"
    )
}

fn try_advance_next_verse(app: &AppHandle, transcript: &str) -> bool {
    if !is_next_verse_request(transcript) {
        return false;
    }
    let mode = app.state::<Mutex<fellowshow_detection::ReadingMode>>();
    let advance = {
        let Ok(mut mode) = mode.try_lock() else {
            return false;
        };
        mode.check_transcript("next verse")
    };
    if let Some(advance) = advance {
        let _ = app.emit("reading_mode_verse", advance);
        true
    } else {
        false
    }
}

/// Check reading mode: if active, test transcript against expected verse.
/// If direct detection just found a new verse, start/restart reading mode.
/// Returns `true` when reading mode handled the transcript (suppresses semantic).
#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine logic is clearer in one flow"
)]
fn check_reading_mode(app: &AppHandle, transcript: &str, direct_found: bool) -> bool {
    use fellowshow_detection::ReadingMode;

    // Explicit requests reset the reading position, including same-chapter
    // corrections. Start after the last verse of a requested range.
    if direct_found {
        let verse_info = {
            let detector_state: State<'_, Mutex<fellowshow_detection::DirectDetector>> =
                app.state();
            let Ok(detector) = detector_state.lock() else {
                return false;
            };
            detector.recent_detections().front().cloned()
        };

        if let Some(recent) = verse_info {
            {
                let chapter_data = {
                    let t_db = std::time::Instant::now();
                    let app_managed: State<'_, Mutex<crate::state::AppState>> = app.state();
                    // Blocking lock is OK — we're inside spawn_blocking, not on the async runtime.
                    let Ok(app_state) = app_managed.lock() else {
                        log::error!("[READING] AppState lock poisoned");
                        return false;
                    };
                    let result = match &app_state.bible_db {
                        Some(db) => db
                            .get_chapter(
                                app_state.active_translation_id,
                                recent.book_number,
                                recent.chapter,
                            )
                            .ok(),
                        None => None,
                    };
                    log::info!("[READING] get_chapter took {:?}", t_db.elapsed());
                    result
                };

                if let Some(chapter_verses) = chapter_data {
                    let verses: Vec<(i32, String)> = chapter_verses
                        .into_iter()
                        .map(|v| (v.verse, v.text))
                        .collect();

                    let rm_managed: &Mutex<ReadingMode> = app.state::<Mutex<ReadingMode>>().inner();
                    if let Ok(mut rm) = rm_managed.lock() {
                        rm.start(
                            recent.book_number,
                            &recent.book_name,
                            recent.chapter,
                            recent
                                .verse_end
                                .filter(|end| *end - recent.verse_start < 2)
                                .unwrap_or(recent.verse_start),
                            verses,
                        );
                    }
                }
            }
        }
    }

    if direct_found {
        return true;
    }

    let rm_managed: &Mutex<ReadingMode> = app.state::<Mutex<ReadingMode>>().inner();

    // Check for chapter navigation commands (e.g., "let's go to chapter seven").
    {
        let chapter_change = {
            let Ok(mut rm) = rm_managed.lock() else {
                return false;
            };
            if !rm.is_active() && !rm.has_verses() {
                None
            } else {
                log::info!("[READING] Checking chapter command");
                rm.check_chapter_command(transcript)
            }
        };

        if let Some(change) = chapter_change {
            let chapter_data = {
                let t_db = std::time::Instant::now();
                let app_managed: State<'_, Mutex<crate::state::AppState>> = app.state();
                // Blocking lock is OK — we're inside spawn_blocking, not on the async runtime.
                let Ok(app_state) = app_managed.lock() else {
                    log::error!("[READING] AppState lock poisoned (chapter nav)");
                    return false;
                };
                let result = match &app_state.bible_db {
                    Some(db) => db
                        .get_chapter(
                            app_state.active_translation_id,
                            change.book_number,
                            change.new_chapter,
                        )
                        .ok(),
                    None => None,
                };
                log::info!("[READING] get_chapter (nav) took {:?}", t_db.elapsed());
                result
            };

            if let Some(chapter_verses) = chapter_data {
                if !chapter_verses.is_empty() {
                    let start_verse = change.start_verse.unwrap_or(1);

                    // Find the text for the starting verse
                    let start_verse_text = chapter_verses
                        .iter()
                        .find(|v| v.verse == start_verse)
                        .map_or_else(|| chapter_verses[0].text.clone(), |v| v.text.clone());

                    let verses: Vec<(i32, String)> = chapter_verses
                        .into_iter()
                        .map(|v| (v.verse, v.text))
                        .collect();

                    if let Ok(mut rm) = rm_managed.lock() {
                        rm.start(
                            change.book_number,
                            &change.book_name,
                            change.new_chapter,
                            start_verse,
                            verses,
                        );
                    }

                    // Emit the starting verse of the new chapter
                    let reference = format!(
                        "{} {}:{}",
                        change.book_name, change.new_chapter, start_verse
                    );
                    let advance = fellowshow_detection::ReadingAdvance {
                        book_number: change.book_number,
                        book_name: change.book_name.clone(),
                        chapter: change.new_chapter,
                        verse: start_verse,
                        verse_text: start_verse_text.clone(),
                        reference: reference.clone(),
                        confidence: 1.0,
                    };
                    let _ = app.emit("reading_mode_verse", &advance);

                    return true;
                }
            }
        }
    }

    // Check reading mode for verse advancement.
    // Allow check even when paused (has_verses but !active) so "verse N"
    // commands can re-activate reading mode after timeout.
    let advance = {
        let Ok(mut rm) = rm_managed.lock() else {
            return false;
        };
        if !rm.is_active() && !rm.has_verses() {
            return false;
        }
        rm.check_transcript(transcript)
    };

    if let Some(advance) = advance {
        let _ = app.emit("reading_mode_verse", &advance);
        return true;
    }

    false
}

pub(crate) fn refresh_reading_translation(
    app: &AppHandle,
    translation_id: i64,
) -> Option<fellowshow_bible::Verse> {
    let reading = app.state::<Mutex<fellowshow_detection::ReadingMode>>();
    let position = {
        let reading = reading.lock().ok()?;
        (
            reading.current_book(),
            reading.current_book_name().to_string(),
            reading.current_chapter(),
            reading.current_verse()?,
        )
    };
    let chapter = {
        let state = app.state::<Mutex<AppState>>();
        let state = state.lock().ok()?;
        if state.active_translation_id != translation_id {
            return None;
        }
        state
            .bible_db
            .as_ref()?
            .get_chapter(translation_id, position.0, position.2)
            .ok()?
    };
    let verse = chapter
        .iter()
        .find(|item| item.verse == position.3)?
        .clone();
    let mut reading = reading.lock().ok()?;
    if reading.current_book() != position.0
        || reading.current_chapter() != position.2
        || reading.current_verse() != Some(position.3)
    {
        return None;
    }
    reading.start(
        position.0,
        &position.1,
        position.2,
        position.3,
        chapter
            .into_iter()
            .map(|item| (item.verse, item.text))
            .collect(),
    );
    Some(verse)
}

/// Returns an unavailable version name so the caller can notify once per utterance.
fn check_translation_command(app: &AppHandle, transcript: &str) -> Option<String> {
    let detector: State<'_, Mutex<fellowshow_detection::DirectDetector>> = app.state();
    let abbreviation = detector
        .lock()
        .ok()?
        .detect_translation_command(transcript)?;
    let translation_id = {
        let managed: State<'_, Mutex<AppState>> = app.state();
        let mut state = managed.try_lock().ok()?;
        // A recently spoken request takes precedence over queued quote searches,
        // even when the requested version is already selected or unavailable.
        state.translation_changed_at = Some(std::time::Instant::now());
        let translations = state.bible_db.as_ref()?.list_translations().ok()?;
        let Some(translation) = translations
            .iter()
            .find(|item| item.abbreviation == abbreviation)
        else {
            return Some(abbreviation);
        };
        if !translation.is_downloaded {
            return Some(abbreviation);
        }
        if state.active_translation_id == translation.id {
            return None;
        }
        state.active_translation_id = translation.id;
        translation.id
    };
    emit_translation_switch(app, translation_id, abbreviation, "spoken");
    None
}

/// Stop the transcription pipeline (audio capture + STT provider).
#[tauri::command]
pub async fn stop_transcription(state: State<'_, Mutex<AppState>>) -> Result<(), String> {
    let (session_id, cancelled, finished) = {
        let app_state = state.lock().map_err(|e| e.to_string())?;
        let session = app_state
            .stt_session
            .as_ref()
            .ok_or_else(|| "Transcription is not running".to_string())?;
        (
            session.id,
            session.cancelled.clone(),
            session.finished.clone(),
        )
    };

    cancelled.store(true, Ordering::SeqCst);
    log::info!("Transcription stop requested for session {session_id}");

    let mut finished_notification = Box::pin(finished.notified());
    finished_notification.as_mut().enable();
    let already_finished = {
        let app_state = state.lock().map_err(|e| e.to_string())?;
        app_state.stt_session.as_ref().map(|session| session.id) != Some(session_id)
    };
    if already_finished {
        return Ok(());
    }

    tokio::time::timeout(Duration::from_secs(10), finished_notification)
        .await
        .map_err(|_| "Timed out while stopping transcription".to_string())?;
    Ok(())
}
