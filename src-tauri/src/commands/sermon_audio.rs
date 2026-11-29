use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fellowshow_audio::capture::{resample, RecordingFrame, RecordingSink};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_fs::FsExt as _;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const SAMPLE_RATE: u32 = 48_000;
const WAV_HEADER_LEN: u64 = 44;
const EMPTY_WAV_HEADER: [u8; 44] = [0; 44];
const DIRECTORY: &str = "sermon-recordings";
const PARTIAL_EXTENSION: &str = "partial";
const GAP_WARNING_INTERVAL: Duration = Duration::from_secs(30);
const GAP_POLL_INTERVAL: Duration = Duration::from_secs(1);

fn directory(app: &AppHandle, sermon_id: &str) -> Result<PathBuf, String> {
    if sermon_id.is_empty()
        || sermon_id.len() > 128
        || !sermon_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("Invalid sermon ID.".into());
    }
    Ok(recording_root(app)?.join(sermon_id))
}

pub(super) fn start(
    app: &AppHandle,
    sermon_id: &str,
) -> Result<(RecordingSink, JoinHandle<()>), String> {
    let path = directory(app, sermon_id)?;
    let (sender, receiver) = crossbeam_channel::bounded(128);
    let dropped = Arc::new(AtomicU64::new(0));
    let sink = RecordingSink::new(sender, Arc::clone(&dropped));
    let finished = Arc::new(AtomicBool::new(false));
    spawn_gap_monitor(app.clone(), Arc::clone(&dropped), Arc::clone(&finished))?;
    let monitor_done = Arc::clone(&finished);
    let app = app.clone();
    let worker = thread::Builder::new()
        .name("sermon-audio-writer".into())
        .spawn(move || {
            // The monitor warns the operator; the writer only splits parts.
            let result = write_recording(&path, &receiver, &dropped, || {});
            finished.store(true, Ordering::Release);
            if let Err(error) = result {
                let _ = app.emit(
                    "sermon_audio_error",
                    format!("Could not save sermon audio: {error}"),
                );
            }
        })
        .map_err(|error| {
            monitor_done.store(true, Ordering::Release);
            error.to_string()
        })?;
    Ok((sink, worker))
}

/// Watches the dropped-frame count on its own thread, so the operator hears
/// about missed audio within a second even while the writer is stalled on
/// the disk. Warns at most once every half minute.
fn spawn_gap_monitor(
    app: AppHandle,
    dropped: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
) -> Result<(), String> {
    thread::Builder::new()
        .name("sermon-audio-monitor".into())
        .spawn(move || {
            let mut seen = 0;
            let mut last_warning: Option<Instant> = None;
            while !finished.load(Ordering::Acquire) {
                thread::sleep(GAP_POLL_INTERVAL);
                let drops = dropped.load(Ordering::Acquire);
                if drops == seen {
                    continue;
                }
                seen = drops;
                if last_warning.is_none_or(|at| at.elapsed() >= GAP_WARNING_INTERVAL) {
                    last_warning = Some(Instant::now());
                    let _ = app.emit(
                        "sermon_audio_error",
                        "Audio capture is falling behind, so part of this recording is missing. Recording continues.",
                    );
                }
            }
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Files the writer in this process is still filling. Listing skips them;
/// any other `.partial` file was left by an interrupted run and is repaired.
fn active_parts() -> &'static Mutex<HashSet<PathBuf>> {
    static ACTIVE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn is_active_part(path: &Path) -> bool {
    active_parts()
        .lock()
        .map_or(true, |active| active.contains(path))
}

/// One continuous stretch of audio, written to `<start>-<nonce>.wav.partial`
/// and renamed to `.wav` when it closes. The writer flushes to the OS about
/// once a second, so an abrupt exit loses at most that much.
struct PartWriter {
    output: BufWriter<File>,
    partial: PathBuf,
    rate: u64,
    source_samples: u64,
    written_samples: u64,
    flushed_samples: u64,
    synced_samples: u64,
    started_at: u64,
    nonce: u128,
}

impl PartWriter {
    fn open(directory: &Path, first: &RecordingFrame) -> io::Result<Self> {
        let rate = u64::from(first.sample_rate);
        let duration_ms = first.samples.len() as u64 * 1_000 / rate;
        let started_at = first.ended_at_ms.saturating_sub(duration_ms);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        fs::create_dir_all(directory)?;
        let partial = directory.join(format!("{started_at}-{nonce}.wav.{PARTIAL_EXTENSION}"));
        // Register before creating the file, so a recovery scan never
        // mistakes a part being opened for an abandoned one.
        active_parts()
            .lock()
            .map_err(|_| io::Error::other("Recording state is unavailable"))?
            .insert(partial.clone());
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&partial)
            .inspect_err(|_| {
                if let Ok(mut active) = active_parts().lock() {
                    active.remove(&partial);
                }
            })?;
        let mut output = BufWriter::new(file);
        output.write_all(&EMPTY_WAV_HEADER)?;
        Ok(Self {
            output,
            partial,
            rate,
            source_samples: 0,
            written_samples: 0,
            flushed_samples: 0,
            synced_samples: 0,
            started_at,
            nonce,
        })
    }

    fn write(&mut self, frame: &RecordingFrame, bytes: &mut Vec<u8>) -> io::Result<()> {
        self.source_samples += frame.samples.len() as u64;
        let resampled;
        let samples = if frame.sample_rate == SAMPLE_RATE {
            &frame.samples
        } else {
            resampled = resample(&frame.samples, frame.sample_rate, SAMPLE_RATE);
            &resampled
        };
        // Keep rounding errors from accumulating across microphone callbacks.
        let target = self.source_samples * u64::from(SAMPLE_RATE) / self.rate;
        let count = usize::try_from(target - self.written_samples).map_err(io::Error::other)?;
        bytes.clear();
        bytes.extend(
            samples
                .iter()
                .take(count)
                .flat_map(|sample| sample.to_le_bytes()),
        );
        self.output.write_all(bytes)?;
        self.written_samples += (bytes.len() / 2) as u64;
        if self.written_samples - self.flushed_samples >= u64::from(SAMPLE_RATE) {
            self.output.flush()?;
            self.flushed_samples = self.written_samples;
        }
        // Force data to disk every ten seconds, so a power loss costs at most
        // that much as well.
        if self.written_samples - self.synced_samples >= u64::from(SAMPLE_RATE) * 10 {
            self.output.get_ref().sync_data()?;
            self.synced_samples = self.written_samples;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        if self.written_samples == 0 {
            self.output.flush()?;
            fs::remove_file(&self.partial)?;
            return Ok(());
        }
        finish_wav(&mut self.output, self.written_samples * 2)?;
        self.output.get_ref().sync_all()?;
        let directory = self
            .partial
            .parent()
            .ok_or_else(|| io::Error::other("Missing recording folder"))?;
        let finished = directory.join(format!("{}-{}.wav", self.started_at, self.nonce));
        if finished.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "A recording part with this name already exists",
            ));
        }
        fs::rename(&self.partial, finished)
    }
}

impl Drop for PartWriter {
    fn drop(&mut self) {
        if let Ok(mut active) = active_parts().lock() {
            active.remove(&self.partial);
        }
    }
}

fn write_recording(
    path: &Path,
    receiver: &crossbeam_channel::Receiver<RecordingFrame>,
    dropped: &AtomicU64,
    mut on_gap: impl FnMut(),
) -> io::Result<()> {
    let mut part: Option<PartWriter> = None;
    let mut seen_drops = 0;
    let mut bytes = Vec::new();
    for frame in receiver {
        let drops = dropped.load(Ordering::Acquire);
        let gap = drops != seen_drops;
        seen_drops = drops;
        let rate_changed = part
            .as_ref()
            .is_some_and(|current| current.rate != u64::from(frame.sample_rate));
        if gap || rate_changed {
            // Close the part at the gap. The next part carries its own start
            // time, so exports keep everything that was captured.
            if let Some(current) = part.take() {
                current.finish()?;
            }
            if gap {
                on_gap();
            }
        }
        let current = match &mut part {
            Some(current) => current,
            None => part.insert(PartWriter::open(path, &frame)?),
        };
        current.write(&frame, &mut bytes)?;
    }
    if let Some(current) = part {
        current.finish()?;
    }
    Ok(())
}

/// Repairs every part an interrupted run left in any sermon's folder. Runs at
/// startup on its own thread so the app does not wait for it.
pub fn recover_interrupted_audio(app: &AppHandle) {
    let Ok(root) = recording_root(app) else {
        return;
    };
    let spawned = thread::Builder::new()
        .name("sermon-audio-recovery".into())
        .spawn(move || {
            let Ok(entries) = fs::read_dir(&root) else {
                return;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    if let Err(error) = parts(&entry.path()) {
                        log::warn!("[sermon-audio] Recovery scan failed: {error}");
                    }
                }
            }
        });
    if let Err(error) = spawned {
        log::warn!("[sermon-audio] Could not start recovery: {error}");
    }
}

/// Repairs a part an interrupted run left behind: trims a torn sample, writes
/// a header for the bytes that reached disk, and gives it the finished name.
fn recover_partial(partial: &Path) -> io::Result<()> {
    let mut file = File::options().read(true).write(true).open(partial)?;
    let data_len = file.metadata()?.len().saturating_sub(WAV_HEADER_LEN) & !1;
    if data_len == 0 {
        drop(file);
        return fs::remove_file(partial);
    }
    file.set_len(WAV_HEADER_LEN + data_len)?;
    finish_wav(&mut file, data_len)?;
    file.sync_all()?;
    drop(file);
    fs::rename(partial, partial.with_extension(""))
}

fn finish_wav(output: &mut (impl Write + Seek), data_len: u64) -> io::Result<()> {
    output.seek(SeekFrom::Start(0))?;
    write_wav_header(output, data_len)?;
    output.flush()
}

fn write_wav_header(output: &mut impl Write, data_len: u64) -> io::Result<()> {
    let len = u32::try_from(data_len).map_err(io::Error::other)?;
    let riff_len = len
        .checked_add(36)
        .ok_or_else(|| io::Error::other("Recording exceeds WAV size limit"))?;
    output.write_all(b"RIFF")?;
    output.write_all(&riff_len.to_le_bytes())?;
    output.write_all(b"WAVEfmt ")?;
    output.write_all(&16u32.to_le_bytes())?;
    output.write_all(&1u16.to_le_bytes())?; // PCM
    output.write_all(&1u16.to_le_bytes())?; // mono
    output.write_all(&SAMPLE_RATE.to_le_bytes())?;
    output.write_all(&(SAMPLE_RATE * 2).to_le_bytes())?;
    output.write_all(&2u16.to_le_bytes())?;
    output.write_all(&16u16.to_le_bytes())?;
    output.write_all(b"data")?;
    output.write_all(&len.to_le_bytes())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioPart {
    path: PathBuf,
    started_at: u64,
    duration_ms: u64,
    #[serde(skip)]
    data_bytes: u64,
}

fn parts(path: &Path) -> io::Result<Vec<AudioPart>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let entries = entries.collect::<io::Result<Vec<_>>>()?;
    for entry in &entries {
        let partial = entry.path();
        if partial.extension().and_then(|ext| ext.to_str()) == Some(PARTIAL_EXTENSION)
            && !is_active_part(&partial)
        {
            if let Err(error) = recover_partial(&partial) {
                log::warn!(
                    "[sermon-audio] Could not recover {}: {error}",
                    partial.display()
                );
            }
        }
    }
    let mut audio = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("wav")
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let Some(started_at) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|name| name.split_once('-'))
            .and_then(|(start, _)| start.parse().ok())
        else {
            continue;
        };
        let bytes = entry.metadata()?.len().saturating_sub(WAV_HEADER_LEN);
        if bytes > 0 {
            audio.push(AudioPart {
                path,
                started_at,
                duration_ms: bytes * 1_000 / u64::from(SAMPLE_RATE * 2),
                data_bytes: bytes,
            });
        }
    }
    audio.sort_by_key(|part| part.started_at);
    Ok(audio)
}

#[tauri::command]
pub async fn list_sermon_audio(
    app: AppHandle,
    sermon_id: String,
) -> Result<Vec<AudioPart>, String> {
    let path = directory(&app, &sermon_id)?;
    tauri::async_runtime::spawn_blocking(move || parts(&path))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn delete_sermon_audio(app: AppHandle, sermon_id: String) -> Result<(), String> {
    let path = directory(&app, &sermon_id)?;
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn ffmpeg_path() -> Option<PathBuf> {
    let executable = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ])
        .map(|directory| directory.join(executable))
        .find(|candidate| candidate.is_file())
}

#[tauri::command]
pub fn sermon_audio_formats() -> Vec<&'static str> {
    let mut formats = vec!["wav"];
    if cfg!(target_os = "macos") || ffmpeg_path().is_some() {
        formats.push("m4a");
    }
    if ffmpeg_path().is_some() {
        formats.extend(["mp3", "flac", "ogg"]);
    }
    formats
}

fn combine(path: &Path, output: &mut (impl Write + Seek)) -> io::Result<()> {
    let recordings = parts(path)?;
    if recordings.is_empty() {
        return Err(io::Error::other("There is no saved audio for this sermon."));
    }
    output.write_all(&EMPTY_WAV_HEADER)?;
    let data_len = copy_recordings(&recordings, output)?;
    finish_wav(output, data_len)
}

fn copy_recordings(recordings: &[AudioPart], output: &mut impl Write) -> io::Result<u64> {
    let mut data_len = 0;
    for part in recordings {
        let mut input = BufReader::new(File::open(&part.path)?);
        input.seek(SeekFrom::Start(WAV_HEADER_LEN))?;
        data_len += io::copy(&mut input, output)?;
    }
    Ok(data_len)
}

fn export(path: &Path, destination: &Path, format: &str) -> io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::other("Missing export folder"))?;
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    if format == "wav" {
        combine(path, &mut BufWriter::new(output.as_file_mut()))?;
    } else {
        let workspace = tempfile::tempdir()?;
        let input = workspace.path().join("sermon.wav");
        combine(path, &mut BufWriter::new(File::create(&input)?))?;
        let encoded = workspace.path().join(format!("sermon.{format}"));
        let result = if cfg!(target_os = "macos") && format == "m4a" {
            std::process::Command::new("/usr/bin/afconvert")
                .args(["-f", "m4af", "-d", "aac", "-b", "128000"])
                .arg(&input)
                .arg(&encoded)
                .output()?
        } else {
            let executable =
                ffmpeg_path().ok_or_else(|| io::Error::other("FFmpeg is unavailable"))?;
            std::process::Command::new(executable)
                .args(["-nostdin", "-loglevel", "error", "-i"])
                .arg(&input)
                .arg(&encoded)
                .output()?
        };
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "Audio encoder failed: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        io::copy(
            &mut BufReader::new(File::open(encoded)?),
            output.as_file_mut(),
        )?;
    }
    output.as_file().sync_all()?;
    output.persist(destination)?;
    Ok(())
}

#[tauri::command]
pub async fn export_sermon_audio(
    app: AppHandle,
    sermon_id: String,
    destination: PathBuf,
    format: String,
) -> Result<(), String> {
    let path = directory(&app, &sermon_id)?;
    if !sermon_audio_formats().contains(&format.as_str())
        || !destination
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(&format))
        || !app.fs_scope().is_allowed(&destination)
    {
        return Err("Choose an export file with the selected audio format.".into());
    }
    let recording_root = recording_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        check_export_folder(&destination, &recording_root)?;
        export(&path, &destination, &format)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

fn recording_root(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join(DIRECTORY))
}

fn check_export_folder(destination: &Path, recording_root: &Path) -> io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::other("Missing export folder"))?;
    if recording_root.canonicalize().is_ok_and(|root| {
        parent
            .canonicalize()
            .is_ok_and(|folder| folder.starts_with(root))
    }) {
        return Err(io::Error::other(
            "Choose a folder outside the app's recordings.",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SermonExportContent {
    cover_png: Vec<u8>,
    transcript: String,
    summary: String,
}

fn write_bundle(
    path: &Path,
    destination: &Path,
    content: &SermonExportContent,
) -> io::Result<bool> {
    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::other("Missing export folder"))?;
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    let recordings = parts(path)?;
    let has_audio = !recordings.is_empty();
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    {
        let mut archive = ZipWriter::new(BufWriter::new(output.as_file_mut()));
        for (name, bytes) in [
            ("cover.png", content.cover_png.as_slice()),
            ("transcript.txt", content.transcript.as_bytes()),
            ("summary.txt", content.summary.as_bytes()),
        ] {
            if !bytes.is_empty() {
                archive.start_file(name, options)?;
                archive.write_all(bytes)?;
            }
        }
        if has_audio {
            let data_len: u64 = recordings.iter().map(|part| part.data_bytes).sum();
            if data_len <= u64::from(u32::MAX - 36) {
                archive.start_file(
                    "audio.wav",
                    options.large_file(data_len + WAV_HEADER_LEN > u64::from(u32::MAX)),
                )?;
                write_wav_header(&mut archive, data_len)?;
                if copy_recordings(&recordings, &mut archive)? != data_len {
                    return Err(io::Error::other("The audio changed during export."));
                }
            } else {
                // A single WAV cannot hold a recording larger than the RIFF size limit.
                for (index, part) in recordings.iter().enumerate() {
                    archive.start_file(
                        format!("audio/part-{:04}.wav", index + 1),
                        options.large_file(true),
                    )?;
                    io::copy(&mut BufReader::new(File::open(&part.path)?), &mut archive)?;
                }
            }
        }
        archive.finish()?.flush()?;
    }
    output.as_file().sync_all()?;
    output.persist(destination)?;
    Ok(has_audio)
}

#[tauri::command]
pub async fn export_sermon_bundle(
    app: AppHandle,
    sermon_id: String,
    destination: PathBuf,
    content: SermonExportContent,
) -> Result<bool, String> {
    if !destination
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        || !app.fs_scope().is_allowed(&destination)
    {
        return Err("Choose a ZIP file for the sermon download.".into());
    }
    let path = directory(&app, &sermon_id)?;
    let recording_root = recording_root(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        check_export_folder(&destination, &recording_root)?;
        write_bundle(&path, &destination, &content)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{parts, write_recording, RecordingFrame, PARTIAL_EXTENSION, WAV_HEADER_LEN};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn frame(ended_at_ms: u64) -> RecordingFrame {
        RecordingFrame {
            samples: vec![1; 480],
            sample_rate: 48_000,
            ended_at_ms,
        }
    }

    #[test]
    fn a_dropped_frame_starts_a_new_part_and_recording_continues() {
        let directory = tempfile::tempdir().expect("temp dir");
        let (sender, receiver) = crossbeam_channel::unbounded();
        let dropped = AtomicU64::new(0);
        sender.send(frame(20_010)).expect("send");
        drop(sender);
        let mut gaps = 0;
        write_recording(directory.path(), &receiver, &dropped, || gaps += 1)
            .expect("write first part");

        // The capture side drops a frame, then later frames arrive normally.
        dropped.fetch_add(1, Ordering::Release);
        let (sender, receiver) = crossbeam_channel::unbounded();
        sender.send(frame(20_030)).expect("send");
        sender.send(frame(20_040)).expect("send");
        drop(sender);
        write_recording(directory.path(), &receiver, &dropped, || gaps += 1)
            .expect("write after the gap");

        assert_eq!(gaps, 1);
        let listed = parts(directory.path()).expect("list parts");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].data_bytes, 2 * 480 * 2);
    }

    #[test]
    fn an_interrupted_part_is_repaired_and_listed() {
        let directory = tempfile::tempdir().expect("temp dir");
        let partial = directory
            .path()
            .join(format!("5000-1.wav.{PARTIAL_EXTENSION}"));
        let mut bytes = vec![0u8; usize::try_from(WAV_HEADER_LEN).expect("len")];
        bytes.extend(std::iter::repeat_n(7u8, 9_601));
        fs::write(&partial, bytes).expect("write partial");

        let listed = parts(directory.path()).expect("list parts");

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].started_at, 5_000);
        assert_eq!(listed[0].data_bytes, 9_600);
        assert!(!partial.exists());
        let repaired = fs::read(directory.path().join("5000-1.wav")).expect("read wav");
        assert_eq!(&repaired[0..4], b"RIFF");
        assert_eq!(&repaired[40..44], &9_600u32.to_le_bytes());
    }
}
