use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

use crate::audio::{SAMPLE_RATE, TrackKind};

/// The transcript as the server takes it, saved beside the readable `transcript.txt`.
pub const SEGMENTS_FILE: &str = "segments.json";

/// One stretch of speech, timed from the start of the meeting.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct TimedText {
    pub speaker: String,
    pub starts_at_ms: u64,
    pub ends_at_ms: u64,
    pub text: String,
}

/// Transcribes each track of a meeting, then saves `segments.json` and, last, `transcript.txt`.
pub fn meeting(model: &Path, folder: &Path, remote_audio: &'static str) -> Result<String, String> {
    let engine = load(model)?;
    let mut segments = Vec::new();
    for track in TrackKind::ALL {
        let path = folder.join(track.file());
        if path.is_file() {
            segments.extend(wav(&engine, &path, track.label(remote_audio))?);
        }
    }
    segments.sort_by_key(|segment| segment.time);
    let timed = serde_json::to_vec(&timed(&segments)).map_err(|error| error.to_string())?;
    save(folder, SEGMENTS_FILE, &timed)?;
    let transcript = render(&segments, crate::calendar::Details::load(folder).as_ref());
    save(folder, "transcript.txt", transcript.as_bytes())?;
    Ok(transcript)
}

/// Reads the segments a meeting's transcription saved, if it has any.
pub fn saved_segments(folder: &Path) -> Option<Vec<TimedText>> {
    serde_json::from_slice(&std::fs::read(folder.join(SEGMENTS_FILE)).ok()?).ok()
}

fn save(folder: &Path, name: &str, contents: &[u8]) -> Result<(), String> {
    let staging = folder.join(format!("{name}.tmp"));
    std::fs::write(&staging, contents)
        .and_then(|()| std::fs::rename(&staging, folder.join(name)))
        .map_err(|error| format!("Couldn’t save the transcript: {error}"))
}

pub fn file(model: &Path, path: &Path) -> Result<String, String> {
    let mut segments = wav(&load(model)?, path, "Audio")?;
    segments.sort_by_key(|segment| segment.time);
    Ok(render(&segments, None))
}

pub(crate) fn load(model: &Path) -> Result<WhisperContext, String> {
    if !model.is_file() {
        return Err("The Whisper model is missing. Rebuild the app with script/build-app.".into());
    }
    WhisperContext::new_with_params(model, WhisperContextParameters::default())
        .map_err(|error| format!("Couldn’t load the Whisper model: {error}"))
}

/// Times are in Whisper's hundredths of a second.
struct Segment {
    time: u64,
    end: u64,
    source: &'static str,
    text: String,
}

fn wav(engine: &WhisperContext, path: &Path, source: &'static str) -> Result<Vec<Segment>, String> {
    let mut reader = hound::WavReader::open(path).map_err(|error| error.to_string())?;
    let spec = reader.spec();
    if spec.channels != 1
        || spec.sample_rate != SAMPLE_RATE
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        return Err("Expected 16 kHz, mono, 16-bit PCM audio.".into());
    }

    let mut output = Vec::new();
    let mut offset = 0u64;
    let mut samples = reader.samples::<i16>();
    let mut state = engine.create_state().map_err(|error| error.to_string())?;

    // Keep long meetings bounded in memory and skip chunks with only digital silence.
    loop {
        let input: Vec<f32> = samples
            .by_ref()
            .take(SAMPLE_RATE as usize * 30)
            .map(|sample| sample.map(|sample| f32::from(sample) / 32768.0))
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?;
        if input.is_empty() {
            break;
        }
        output.extend(recognize(&mut state, &input, source, offset)?);
        offset += input.len() as u64 * 100 / u64::from(SAMPLE_RATE);
    }
    Ok(output)
}

pub(crate) fn live(
    state: &mut WhisperState,
    chunk: crate::audio::PreviewChunk,
) -> Result<Vec<TimedText>, String> {
    let offset = chunk.start_sample * 100 / u64::from(SAMPLE_RATE);
    let input: Vec<_> = chunk
        .samples
        .into_iter()
        .map(|sample| f32::from(sample) / 32768.0)
        .collect();
    recognize(state, &input, chunk.track.label("Others"), offset).map(|segments| timed(&segments))
}

fn recognize(
    state: &mut WhisperState,
    input: &[f32],
    source: &'static str,
    offset: u64,
) -> Result<Vec<Segment>, String> {
    if !input.iter().any(|sample| sample.abs() > 0.001) {
        return Ok(Vec::new());
    }
    let threads = std::thread::available_parallelism().map_or(2, |count| count.get().min(6));
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(threads as i32);
    params.set_language(None);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_print_special(false);
    params.set_no_context(true);
    state
        .full(params, input)
        .map_err(|error| error.to_string())?;
    let mut output = Vec::new();
    for segment in state.as_iter() {
        let text = segment.to_str_lossy().map_err(|error| error.to_string())?;
        let text = text.trim();
        if !text.is_empty() {
            let time = offset + segment.start_timestamp().max(0) as u64;
            output.push(Segment {
                time,
                end: (offset + segment.end_timestamp().max(0) as u64).max(time),
                source,
                text: text.into(),
            });
        }
    }
    Ok(output)
}

fn timed(segments: &[Segment]) -> Vec<TimedText> {
    segments
        .iter()
        .map(|segment| TimedText {
            speaker: segment.source.to_owned(),
            starts_at_ms: segment.time * 10,
            ends_at_ms: segment.end * 10,
            text: segment.text.clone(),
        })
        .collect()
}

fn render(segments: &[Segment], calendar: Option<&crate::calendar::Details>) -> String {
    let mut output = String::new();
    let local = calendar.and_then(|details| details.speaker_label("You"));
    let guest = calendar.and_then(|details| details.speaker_label("Others"));
    for segment in segments {
        let seconds = segment.time / 100;
        let speaker = match segment.source {
            "You" => local.as_deref().unwrap_or(segment.source),
            "Others" => guest.as_deref().unwrap_or(segment.source),
            _ => segment.source,
        };
        let _ = writeln!(
            output,
            "[{:02}:{:02}:{:02}] {}\n{}\n",
            seconds / 3600,
            (seconds / 60) % 60,
            seconds % 60,
            speaker,
            segment.text
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_segments_in_milliseconds_and_renders_them() {
        let segments = [Segment {
            time: 6_150,
            end: 6_300,
            source: "Others",
            text: "Agreed.".into(),
        }];
        assert_eq!(
            timed(&segments),
            [TimedText {
                speaker: "Others".into(),
                starts_at_ms: 61_500,
                ends_at_ms: 63_000,
                text: "Agreed.".into(),
            }]
        );
        assert_eq!(render(&segments, None), "[00:01:01] Others\nAgreed.\n\n");
    }

    #[test]
    fn reads_back_saved_segments() {
        let folder =
            std::env::temp_dir().join(format!("goldcrest-segments-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        assert!(saved_segments(&folder).is_none());
        save(
            &folder,
            SEGMENTS_FILE,
            br#"[{"speaker":"You","starts_at_ms":0,"ends_at_ms":10,"text":"Hi"}]"#,
        )
        .unwrap();
        assert_eq!(saved_segments(&folder).unwrap()[0].text, "Hi");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
