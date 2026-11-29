use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use crossbeam_channel::Sender;

use crate::device::{find_saved_input, SavedInput};
use crate::error::AudioError;
use crate::types::{AudioConfig, AudioFrame};

/// Mono input samples before the transcription resampler.
pub struct RecordingFrame {
    pub samples: Vec<i16>,
    pub sample_rate: u32,
    pub ended_at_ms: u64,
}

/// Called from the audio thread when the input device goes away mid-stream.
pub type StreamErrorHandler = Arc<dyn Fn(String) + Send + Sync>;

/// Hands microphone frames to the recording writer without blocking capture.
///
/// A full queue drops that one frame and counts it. Later frames are sent as
/// soon as the writer has room again, so one slow moment never ends the
/// recording. The writer reads the counter to mark where audio was missed.
#[derive(Clone)]
pub struct RecordingSink {
    sender: Sender<RecordingFrame>,
    dropped: Arc<AtomicU64>,
}

impl RecordingSink {
    pub fn new(sender: Sender<RecordingFrame>, dropped: Arc<AtomicU64>) -> Self {
        Self { sender, dropped }
    }

    fn send(&self, samples: &[i16], sample_rate: u32, ended_at_ms: u64) {
        if self
            .sender
            .try_send(RecordingFrame {
                samples: samples.to_vec(),
                sample_rate,
                ended_at_ms,
            })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Release);
        }
    }
}

/// Holds a live audio capture stream.
/// Dropping this struct (or calling `stop`) will end the capture.
pub struct AudioCapture {
    stream: Stream,
}

impl std::fmt::Debug for AudioCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioCapture").finish_non_exhaustive()
    }
}

impl AudioCapture {
    /// Stop the audio capture, consuming the struct.
    pub fn stop(self) {
        drop(self.stream);
    }
}

/// Start capturing audio from the given device (or default) and send frames
/// through the provided crossbeam sender.
///
/// Audio is converted to mono 16-bit PCM at 16 kHz, with the specified gain
/// applied.
#[expect(
    clippy::too_many_lines,
    reason = "audio setup is inherently sequential with many format branches"
)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "config fields are read and sender is cloned into closures"
)]
pub fn start(
    config: AudioConfig,
    sender: Sender<AudioFrame>,
    recording: Option<RecordingSink>,
    on_error: Option<StreamErrorHandler>,
) -> Result<AudioCapture, AudioError> {
    let host = cpal::default_host();

    // Select the device
    log::info!("[AUDIO] Requested device_id: {:?}", config.device_id);

    let device = match &config.device_id {
        Some(id) if !id.is_empty() => {
            let input_devices = host.input_devices().map_err(|e| {
                AudioError::StreamError(format!("Failed to enumerate devices: {e}"))
            })?;
            let candidates = input_devices.map(|device| {
                let device_id = device.id().ok().map(|id| id.to_string());
                let name = device
                    .description()
                    .map(|description| description.name().to_owned())
                    .unwrap_or_default();
                (device_id, name, device)
            });
            // Never record from a different input than the operator chose.
            match find_saved_input(id, candidates) {
                SavedInput::Found(device) => {
                    log::info!("[AUDIO] Using requested device: '{id}'");
                    device
                }
                SavedInput::Missing => {
                    return Err(AudioError::DeviceNotFound(
                        "The selected microphone is not connected. Reconnect it, or choose another input in Settings > Audio.".into(),
                    ));
                }
                SavedInput::Ambiguous => {
                    return Err(AudioError::DeviceNotFound(
                        "More than one microphone has the saved name. Choose the input again in Settings > Audio.".into(),
                    ));
                }
            }
        }
        _ => {
            let d = host
                .default_input_device()
                .ok_or(AudioError::NoInputDevices)?;
            log::info!(
                "[AUDIO] Using default device: '{}'",
                d.description().map_or_else(
                    |_| String::new(),
                    |description| description.name().to_owned()
                )
            );
            d
        }
    };

    let supported_config = device
        .default_input_config()
        .map_err(|e| AudioError::StreamError(format!("Failed to get default input config: {e}")))?;

    let source_sample_rate = supported_config.sample_rate();
    let source_channels = supported_config.channels() as usize;
    let sample_format = supported_config.sample_format();

    let target_sample_rate: u32 = 16_000;
    let gain = config.gain;

    let stream_config: StreamConfig = supported_config.into();
    log::info!(
        "[AUDIO] Input config: sample_rate={source_sample_rate}, channels={source_channels}, format={sample_format:?}, target_sample_rate={target_sample_rate}, gain={gain}"
    );

    let make_err_fn = || {
        let on_error = on_error.clone();
        move |err: cpal::Error| {
            log::error!("Audio stream error: {err}");
            if err.kind() == cpal::ErrorKind::DeviceNotAvailable {
                if let Some(on_error) = &on_error {
                    on_error(
                        "The microphone was disconnected, so no audio is being captured or recorded. Reconnect it, or choose another input in Settings > Audio, then stop and start listening again."
                            .into(),
                    );
                }
            }
        }
    };

    let stream = match sample_format {
        SampleFormat::I16 => {
            let sender = sender.clone();
            let recording = recording.clone();
            device.build_input_stream(
                stream_config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    process_and_send(
                        data,
                        source_channels,
                        source_sample_rate,
                        target_sample_rate,
                        gain,
                        &sender,
                        recording.as_ref(),
                    );
                },
                make_err_fn(),
                None,
            )
        }
        SampleFormat::F32 => {
            let sender = sender.clone();
            let recording = recording.clone();
            device.build_input_stream(
                stream_config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    // Convert f32 -> i16
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "clamped f32 to i16 range is intentional for audio conversion"
                    )]
                    let i16_data: Vec<i16> = data
                        .iter()
                        .map(|&s| {
                            let clamped = s.clamp(-1.0, 1.0);
                            (clamped * f32::from(i16::MAX)) as i16
                        })
                        .collect();
                    process_and_send(
                        &i16_data,
                        source_channels,
                        source_sample_rate,
                        target_sample_rate,
                        gain,
                        &sender,
                        recording.as_ref(),
                    );
                },
                make_err_fn(),
                None,
            )
        }
        SampleFormat::U16 => {
            let sender = sender.clone();
            let recording = recording.clone();
            device.build_input_stream(
                stream_config,
                move |data: &[u16], _: &cpal::InputCallbackInfo| {
                    // Convert u16 -> i16 (u16 midpoint is 32768)
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "u16-to-i16 offset conversion is intentional for audio"
                    )]
                    let i16_data: Vec<i16> = data
                        .iter()
                        .map(|&s| (i32::from(s) - 32768) as i16)
                        .collect();
                    process_and_send(
                        &i16_data,
                        source_channels,
                        source_sample_rate,
                        target_sample_rate,
                        gain,
                        &sender,
                        recording.as_ref(),
                    );
                },
                make_err_fn(),
                None,
            )
        }
        _ => {
            return Err(AudioError::StreamError(format!(
                "Unsupported sample format: {sample_format:?}"
            )));
        }
    }
    .map_err(|e| AudioError::StreamError(format!("Failed to build input stream: {e}")))?;

    stream
        .play()
        .map_err(|e| AudioError::StreamError(format!("Failed to start stream: {e}")))?;

    Ok(AudioCapture { stream })
}

/// Downmix to mono, apply gain, resample to target rate, and send as `AudioFrame`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "audio sample conversions are intentionally truncating"
)]
fn process_and_send(
    samples: &[i16],
    source_channels: usize,
    source_rate: u32,
    target_rate: u32,
    gain: f32,
    sender: &Sender<AudioFrame>,
    recording: Option<&RecordingSink>,
) {
    if samples.is_empty() {
        return;
    }

    // Step 1: Downmix to mono. USB mixers/interfaces often expose many channels
    // with only one live program feed; averaging all channels can make that feed
    // very quiet or cancel it if paired channels are phase-inverted.
    let mono = downmix_strongest_channel(samples, source_channels);

    // Step 2: Apply gain
    let gained: Vec<i16> = mono
        .iter()
        .map(|&s| {
            let amplified = (f32::from(s) * gain) as i32;
            amplified.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        })
        .collect();

    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    if let Some(recording) = recording {
        recording.send(&gained, source_rate, timestamp_ms);
    }

    // Step 3: Resample to target rate (simple linear interpolation)
    let resampled = if source_rate == target_rate {
        gained
    } else {
        resample(&gained, source_rate, target_rate)
    };

    let frame = AudioFrame {
        samples: resampled,
        timestamp_ms,
    };

    // Best-effort send; if the receiver is gone, just drop the frame.
    let _ = sender.try_send(frame);
}

fn downmix_strongest_channel(samples: &[i16], source_channels: usize) -> Vec<i16> {
    if samples.is_empty() {
        return Vec::new();
    }

    if source_channels <= 1 {
        return samples.to_vec();
    }

    let mut sums = vec![0_i64; source_channels];
    let mut counts = vec![0_i64; source_channels];
    for frame in samples.chunks(source_channels) {
        for (channel, &sample) in frame.iter().enumerate() {
            let sample = i64::from(sample);
            sums[channel] += sample * sample;
            counts[channel] += 1;
        }
    }

    let mut strongest_channel = 0;
    let mut strongest_energy = 0;
    for (channel, (&sum, &count)) in sums.iter().zip(counts.iter()).enumerate() {
        let energy = if count > 0 { sum / count } else { 0 };
        if energy > strongest_energy {
            strongest_energy = energy;
            strongest_channel = channel;
        }
    }

    samples
        .chunks(source_channels)
        .filter_map(|frame| frame.get(strongest_channel).copied())
        .collect()
}

/// Simple linear-interpolation resampler.
#[expect(
    clippy::cast_possible_truncation,
    reason = "resampling math intentionally truncates to i16/usize"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "sample indices and rates fit comfortably in f64"
)]
#[expect(clippy::cast_sign_loss, reason = "output_len is always non-negative")]
pub fn resample(input: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if input.is_empty() {
        return Vec::new();
    }

    let ratio = f64::from(from_rate) / f64::from(to_rate);
    let output_len = ((input.len() as f64) / ratio).ceil() as usize;
    let mut output = Vec::with_capacity(output_len);

    for i in 0..output_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos as usize;
        let frac = src_pos - idx as f64;

        let sample = if idx + 1 < input.len() {
            let a = f64::from(input[idx]);
            let b = f64::from(input[idx + 1]);
            (a + (b - a) * frac) as i16
        } else {
            input[input.len() - 1]
        };

        output.push(sample);
    }

    output
}

#[cfg(test)]
mod tests {
    use super::{downmix_strongest_channel, process_and_send};

    #[test]
    fn downmix_uses_only_channel_for_multichannel_interfaces() {
        let samples = [1000, 0, 0, 0, -1000, 0, 0, 0, 500, 0, 0, 0];

        assert_eq!(
            downmix_strongest_channel(&samples, 4),
            vec![1000, -1000, 500]
        );
    }

    #[test]
    fn downmix_avoids_phase_cancellation_between_channels() {
        let samples = [1200, -1200, -900, 900, 600, -600];

        assert_eq!(
            downmix_strongest_channel(&samples, 2),
            vec![1200, -900, 600]
        );
    }

    #[test]
    fn generated_stereo_pcm_is_downmixed_resampled_and_gain_limited_for_transcription() {
        let samples: Vec<i16> = (0..48_000).flat_map(|_| [0, 20_000]).collect();
        let (sender, receiver) = crossbeam_channel::bounded(1);
        process_and_send(&samples, 2, 48_000, 16_000, 2.0, &sender, None);
        let frame = receiver.recv().expect("processed PCM frame");
        assert_eq!(frame.samples.len(), 16_000);
        assert!(frame.samples.iter().all(|sample| *sample == i16::MAX));
        assert!(frame.timestamp_ms > 0);
    }
}
