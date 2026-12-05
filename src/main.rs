mod audio;
mod calendar;
mod capture;
mod managed;
mod notepad;
mod preview;
mod rich;
mod server;
mod transcribe;
mod ui;

use std::env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MODEL: &str = "ggml-base-q5_1.bin";
/// Written in a recording's folder once the recorder is done with it: the audio is complete, and it was transcribed
/// on this Mac or left for the server to transcribe.
pub const RECORDED_FILE: &str = "recorded";

fn main() {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    if let [command, audio] = arguments.as_slice()
        && command == "--transcribe-wav"
    {
        match transcribe::file(&model_path(), Path::new(audio)) {
            Ok(transcript) => print!("{transcript}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return;
    }
    objc2::rc::autoreleasepool(|_| ui::run());
}

fn model_path() -> PathBuf {
    if let Some(path) = env::var_os("GOLDCREST_WHISPER_MODEL") {
        return path.into();
    }
    env::current_exe()
        .ok()
        .and_then(|path| Some(path.parent()?.parent()?.join("Resources").join(MODEL)))
        .unwrap_or_else(|| PathBuf::from(MODEL))
}

fn app_folder() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support/Goldcrest"))
}

fn recordings_folder() -> Option<PathBuf> {
    app_folder().map(|folder| folder.join("Recordings"))
}

fn new_recording_folder(source: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;

    let root = recordings_folder().ok_or("macOS did not return a home folder.")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    let folder = root.join(format!("{:020}-{}", now.as_nanos(), source));
    let mut directory = std::fs::DirBuilder::new();
    directory.mode(0o700);
    directory
        .recursive(true)
        .create(root)
        .and_then(|()| directory.recursive(false).create(&folder))
        .map_err(|error| format!("Couldn’t create the recording folder: {error}"))?;
    Ok(folder)
}

/// A recording folder, named `{nanoseconds since 1970:020}-{source}` by `new_recording_folder`.
pub struct Meeting {
    pub folder: PathBuf,
    pub started: f64,
    pub source: String,
    pub duration: Option<u64>,
    pub notes: Option<server::Notes>,
    pub calendar: Option<calendar::Details>,
}

impl Meeting {
    /// The transcript is written last, so a meeting without one is still recording, still transcribing, failed, or
    /// was left for the server to transcribe.
    pub fn has_transcript(&self) -> bool {
        self.folder.join("transcript.txt").is_file()
    }

    /// Whether the recorder is done with this meeting, so it can be uploaded. Meetings recorded before the marker
    /// existed count as done once they have a transcript.
    pub fn finished(&self) -> bool {
        self.folder.join(RECORDED_FILE).is_file() || self.has_transcript()
    }

    pub fn transcript(&self) -> Option<String> {
        std::fs::read_to_string(self.folder.join("transcript.txt")).ok()
    }
}

/// Every recording, newest first.
fn meetings() -> Vec<Meeting> {
    let Some(entries) = recordings_folder().and_then(|root| std::fs::read_dir(root).ok()) else {
        return Vec::new();
    };
    let mut meetings: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let folder = entry.path();
            let (nanos, source) = folder.file_name()?.to_str()?.split_once('-')?;
            let nanos: u128 = nanos.parse().ok()?;
            if !folder.is_dir() {
                return None;
            }
            Some(Meeting {
                started: nanos as f64 / 1e9,
                source: source.to_owned(),
                duration: duration(&folder),
                notes: server::Notes::load(&folder),
                calendar: calendar::Details::load(&folder),
                folder,
            })
        })
        .collect();
    // The folder names start with zero-padded timestamps, so they sort by time.
    meetings.sort_unstable_by(|a, b| b.folder.cmp(&a.folder));
    meetings
}

/// Seconds of audio in the longest track, from its size (16 kHz, mono, 16-bit, 44-byte header).
fn duration(folder: &Path) -> Option<u64> {
    audio::TrackKind::ALL
        .iter()
        .filter_map(|track| std::fs::metadata(folder.join(track.file())).ok())
        .map(|metadata| metadata.len().saturating_sub(44) / (u64::from(audio::SAMPLE_RATE) * 2))
        .max()
}
