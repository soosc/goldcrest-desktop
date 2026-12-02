use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

pub const SAMPLE_RATE: u32 = 16_000;

#[derive(Clone, Copy)]
pub enum TrackKind {
    Microphone,
    Meeting,
}

impl TrackKind {
    pub const ALL: [Self; 2] = [Self::Microphone, Self::Meeting];

    pub fn file(self) -> &'static str {
        match self {
            Self::Microphone => "microphone.wav",
            Self::Meeting => "meeting.wav",
        }
    }

    pub fn label(self, meeting: &'static str) -> &'static str {
        match self {
            Self::Microphone => "You",
            Self::Meeting => meeting,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Microphone => 0,
            Self::Meeting => 1,
        }
    }
}

pub struct Recording {
    pub folder: PathBuf,
    origin: Option<f64>,
    tracks: [Track; 2],
}

impl Recording {
    pub fn new(folder: &Path) -> Result<Self, String> {
        Ok(Self {
            folder: folder.into(),
            origin: None,
            tracks: [
                Track::new(&folder.join(TrackKind::Microphone.file()))?,
                Track::new(&folder.join(TrackKind::Meeting.file()))?,
            ],
        })
    }

    pub fn append(
        &mut self,
        kind: TrackKind,
        timestamp: f64,
        rate: u32,
        samples: &[f32],
    ) -> Result<(), String> {
        if !timestamp.is_finite() || rate == 0 || samples.is_empty() {
            return Ok(());
        }
        let origin = *self.origin.get_or_insert(timestamp);
        let offset = ((timestamp - origin).max(0.0) * f64::from(SAMPLE_RATE)).round() as u64;
        self.tracks[kind.index()].append(offset, rate, samples)
    }

    pub fn finish(self) -> Result<PathBuf, String> {
        let [mic, meeting] = self.tracks;
        let samples = mic.written.max(meeting.written);
        let mic_result = mic.writer.finalize();
        let meeting_result = meeting.writer.finalize();
        mic_result
            .and(meeting_result)
            .map_err(|error| error.to_string())?;
        if samples == 0 {
            return Err(
                "No audio was captured. Check the macOS audio permissions and try again.".into(),
            );
        }
        Ok(self.folder)
    }
}

struct Track {
    writer: hound::WavWriter<BufWriter<File>>,
    written: u64,
    rate: u32,
    remaining: u32,
    sum: f64,
}

impl Track {
    fn new(path: &Path) -> Result<Self, String> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let writer = hound::WavWriter::create(path, spec).map_err(|error| error.to_string())?;
        Ok(Self {
            writer,
            written: 0,
            rate: 0,
            remaining: 0,
            sum: 0.0,
        })
    }

    fn append(&mut self, offset: u64, rate: u32, samples: &[f32]) -> Result<(), String> {
        // A dropped buffer leaves a gap in this track. Preserve that time for speaker alignment.
        if offset > self.written + u64::from(SAMPLE_RATE / 40) {
            if offset - self.written > u64::from(SAMPLE_RATE) * 60 * 60 * 8 {
                return Err("The audio timestamps changed unexpectedly.".into());
            }
            while self.written < offset {
                self.write(0)?;
            }
            self.rate = 0;
        }
        if self.rate != rate {
            self.rate = rate;
            self.remaining = rate;
            self.sum = 0.0;
        }

        // Integrate across each output frame. This also smooths samples when downsampling.
        for &sample in samples {
            let mut input = SAMPLE_RATE;
            while input > 0 {
                let weight = input.min(self.remaining);
                self.sum += f64::from(sample) * f64::from(weight);
                input -= weight;
                self.remaining -= weight;
                if self.remaining == 0 {
                    let average = self.sum / f64::from(rate);
                    self.write((average.clamp(-1.0, 1.0) * f64::from(i16::MAX)) as i16)?;
                    self.remaining = rate;
                    self.sum = 0.0;
                }
            }
        }
        Ok(())
    }

    fn write(&mut self, sample: i16) -> Result<(), String> {
        if self.written >= u64::from((u32::MAX - 64) / 2) {
            return Err("The recording has reached the WAV size limit.".into());
        }
        self.writer
            .write_sample(sample)
            .map_err(|error| error.to_string())?;
        self.written += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_resampling_preserves_relative_start_times() {
        let folder =
            std::env::temp_dir().join(format!("goldcrest-audio-test-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let mut recording = Recording::new(&folder).unwrap();
        recording
            .append(TrackKind::Microphone, 1.0, 48_000, &[0.5; 480])
            .unwrap();
        recording
            .append(TrackKind::Meeting, 1.05, 44_100, &[0.25; 441])
            .unwrap();
        recording.finish().unwrap();

        let read = |kind: TrackKind| {
            hound::WavReader::open(folder.join(kind.file()))
                .unwrap()
                .into_samples::<i16>()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let microphone = read(TrackKind::Microphone);
        let meeting = read(TrackKind::Meeting);
        std::fs::remove_dir_all(folder).unwrap();

        assert_eq!(microphone, vec![16_383; 160]);
        assert_eq!(meeting[..800], [0; 800]);
        assert_eq!(meeting[800..], [8_191; 160]);
    }
}
