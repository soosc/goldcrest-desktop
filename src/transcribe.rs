use std::fmt::Write as _;
use std::path::Path;

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::audio::{SAMPLE_RATE, TrackKind};

pub fn meeting(model: &Path, folder: &Path, remote_audio: &'static str) -> Result<String, String> {
    let engine = load(model)?;
    let mut segments = Vec::new();
    for track in TrackKind::ALL {
        segments.extend(wav(
            &engine,
            &folder.join(track.file()),
            track.label(remote_audio),
        )?);
    }
    let transcript = render(segments);
    let staging = folder.join("transcript.tmp");
    std::fs::write(&staging, &transcript)
        .and_then(|_| std::fs::rename(&staging, folder.join("transcript.txt")))
        .map_err(|error| format!("Couldn’t save the transcript: {error}"))?;
    Ok(transcript)
}

pub fn file(model: &Path, path: &Path) -> Result<String, String> {
    Ok(render(wav(&load(model)?, path, "Audio")?))
}

fn load(model: &Path) -> Result<WhisperContext, String> {
    if !model.is_file() {
        return Err("The Whisper model is missing. Rebuild the app with script/build-app.".into());
    }
    WhisperContext::new_with_params(model, WhisperContextParameters::default())
        .map_err(|error| format!("Couldn’t load the Whisper model: {error}"))
}

struct Segment {
    time: u64,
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
    let threads = std::thread::available_parallelism().map_or(2, |count| count.get().min(6));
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
        if input.iter().any(|sample| sample.abs() > 0.001) {
            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
            params.set_n_threads(threads as i32);
            params.set_language(None);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            params.set_print_special(false);
            params.set_no_context(true);
            state
                .full(params, &input)
                .map_err(|error| error.to_string())?;
            for segment in state.as_iter() {
                let text = segment.to_str_lossy().map_err(|error| error.to_string())?;
                let text = text.trim();
                if !text.is_empty() {
                    output.push(Segment {
                        time: offset + segment.start_timestamp().max(0) as u64,
                        source,
                        text: text.into(),
                    });
                }
            }
        }
        offset += input.len() as u64 * 100 / u64::from(SAMPLE_RATE);
    }
    Ok(output)
}

fn render(mut segments: Vec<Segment>) -> String {
    segments.sort_by_key(|segment| segment.time);
    let mut output = String::new();
    for segment in segments {
        let seconds = segment.time / 100;
        let _ = writeln!(
            output,
            "[{:02}:{:02}:{:02}] {}\n{}\n",
            seconds / 3600,
            (seconds / 60) % 60,
            seconds % 60,
            segment.source,
            segment.text
        );
    }
    output
}
