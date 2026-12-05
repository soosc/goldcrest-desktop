use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of};
use std::path::Path;
use std::ptr::{NonNull, null_mut};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeAudio};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use objc2_foundation::{NSArray, NSError, NSObject};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType,
};

use crate::audio::{PreviewChunk, Recording, TrackKind};

pub enum Stop {
    User,
    Interrupted(String),
}

pub struct Captured {
    pub warning: Option<String>,
}

pub fn record(
    filter: CaptureFilter,
    folder: &Path,
    stop: Receiver<Stop>,
    controls: Sender<Stop>,
    preview: Option<SyncSender<PreviewChunk>>,
    started: impl FnOnce(),
) -> Result<Captured, String> {
    microphone_access()?;
    let recording = Recording::new(folder, preview)?;
    let handler: Retained<AudioOutput> = unsafe {
        msg_send![
            super(AudioOutput::alloc().set_ivars(OutputState {
                recording: Mutex::new(Some(recording)),
                controls,
            })),
            init
        ]
    };
    let output = ProtocolObject::from_ref(&*handler);
    let queue = DispatchQueue::new("org.goldcrest.capture", None);

    let stream = unsafe {
        let configuration = SCStreamConfiguration::new();
        configuration.setCapturesAudio(true);
        configuration.setCaptureMicrophone(true);
        configuration.setExcludesCurrentProcessAudio(true);
        configuration.setChannelCount(1);
        configuration.setSampleRate(48_000);
        // A display filter also captures video, which this app ignores, so keep it tiny and rare.
        configuration.setWidth(2);
        configuration.setHeight(2);
        configuration.setMinimumFrameInterval(CMTime::new(1, 1));
        configuration.setShowsCursor(false);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter.0,
            &configuration,
            Some(ProtocolObject::from_ref(&*handler)),
        );
        for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Microphone] {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(output, kind, Some(&queue))
                .map_err(|error| error.localizedDescription().to_string())?;
        }
        stream
    };

    let result = stream_operation(|completion| unsafe {
        stream.startCaptureWithCompletionHandler(Some(completion));
    });
    if let Err(error) = result {
        let _ = stream_operation(|completion| unsafe {
            stream.stopCaptureWithCompletionHandler(Some(completion));
        });
        return Err(format!("Couldn’t start audio capture: {error}"));
    }
    started();

    let mut warning = match stop.recv() {
        Ok(Stop::Interrupted(message)) => Some(message),
        _ => None,
    };
    if let Err(error) = stream_operation(|completion| unsafe {
        stream.stopCaptureWithCompletionHandler(Some(completion));
    }) && warning.is_none()
    {
        warning = Some(format!("Audio capture stopped early: {error}"));
    }
    queue.exec_sync(|| {});
    if warning.is_none()
        && let Ok(Stop::Interrupted(message)) = stop.try_recv()
    {
        warning = Some(message);
    }
    let recording = handler
        .ivars()
        .recording
        .lock()
        .map_err(|error| error.to_string())?
        .take()
        .ok_or("The recording has already closed.")?;
    if let Err(error) = recording.finish() {
        return Err(warning.unwrap_or(error));
    }
    Ok(Captured { warning })
}

fn microphone_access() -> Result<(), String> {
    let (send, receive) = mpsc::channel();
    let completion = RcBlock::new(move |allowed: Bool| {
        let _ = send.send(allowed.as_bool());
    });
    unsafe {
        let audio = AVMediaTypeAudio.ok_or("macOS could not find an audio capture device type.")?;
        AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &completion);
    }
    if receive
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err("Allow Microphone access for Goldcrest in System Settings, then try again.".into())
    }
}

// ScreenCaptureKit delivers a finished, read-only filter on the callback queue.
// The capture thread uses the retained reference to create its stream.
pub struct CaptureFilter(Retained<SCContentFilter>);
unsafe impl Send for CaptureFilter {}

pub struct Capture {
    pub filter: CaptureFilter,
    /// The meeting app that seems to be in use, to name the recording until the server titles it.
    pub app: &'static str,
}

// Apps that are only open during a call, then apps that are open all day. Browser meetings are found by window title.
const MEETING_APPS: [(&str, &str); 5] = [
    ("us.zoom.xos", "Zoom"),
    ("com.cisco.webexmeetingsapp", "Webex"),
    ("com.apple.FaceTime", "FaceTime"),
    ("com.microsoft.teams2", "Teams"),
    ("com.microsoft.teams", "Teams"),
];
const MEETING_WINDOWS: [(&str, &str); 3] = [
    ("Google Meet", "Google Meet"),
    ("Meet - ", "Google Meet"),
    ("Microsoft Teams", "Teams"),
];

/// Everything the Mac plays, from any app, so one button records Zoom, Teams, a browser call or anything else.
/// The stream leaves out this app's own sound, and the microphone is captured alongside.
pub fn system_audio() -> Result<Capture, String> {
    let (send, receive) = mpsc::channel();
    let completion = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = unsafe {
                if let Some(error) = error.as_ref() {
                    Err(format!(
                        "Allow Screen & System Audio Recording for Goldcrest in System Settings, then try \
                         again. ({})",
                        error.localizedDescription()
                    ))
                } else if let Some(content) = content.as_ref() {
                    match content.displays().firstObject() {
                        Some(display) => Ok(Capture {
                            filter: CaptureFilter(
                                SCContentFilter::initWithDisplay_excludingWindows(
                                    SCContentFilter::alloc(),
                                    &display,
                                    &NSArray::new(),
                                ),
                            ),
                            app: meeting_app(content),
                        }),
                        None => Err("macOS returned no active display.".into()),
                    }
                } else {
                    Err("macOS returned no audio sources.".into())
                }
            };
            let _ = send.send(result);
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&completion) };
    receive
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "macOS did not return audio sources.".to_owned())?
}

unsafe fn meeting_app(content: &SCShareableContent) -> &'static str {
    let running: Vec<String> = unsafe { content.applications() }
        .iter()
        .map(|app| unsafe { app.bundleIdentifier() }.to_string())
        .collect();
    let titles: Vec<String> = unsafe { content.windows() }
        .iter()
        .filter_map(|window| unsafe { window.title() }.map(|title| title.to_string()))
        .collect();
    MEETING_APPS[..3]
        .iter()
        .find(|(bundle, _)| running.iter().any(|id| id == bundle))
        .or_else(|| {
            MEETING_WINDOWS
                .iter()
                .find(|(needle, _)| titles.iter().any(|title| title.contains(needle)))
        })
        .or_else(|| {
            MEETING_APPS[3..]
                .iter()
                .find(|(bundle, _)| running.iter().any(|id| id == bundle))
        })
        .map_or("Meeting", |(_, name)| name)
}

fn stream_operation(
    perform: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>),
) -> Result<(), String> {
    let (send, receive) = mpsc::channel();
    let completion = RcBlock::new(move |error: *mut NSError| {
        let result = unsafe { error.as_ref() }.map_or(Ok(()), |error| {
            Err(error.localizedDescription().to_string())
        });
        let _ = send.send(result);
    });
    perform(&completion);
    receive
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "ScreenCaptureKit did not respond.".to_owned())?
}

struct OutputState {
    recording: Mutex<Option<Recording>>,
    controls: Sender<Stop>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = OutputState]
    struct AudioOutput;

    unsafe impl NSObjectProtocol for AudioOutput {}

    unsafe impl SCStreamDelegate for AudioOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            let _ = self.ivars().controls.send(Stop::Interrupted(format!(
                "Audio capture stopped early: {}",
                error.localizedDescription(),
            )));
        }
    }

    unsafe impl SCStreamOutput for AudioOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn received(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let track = match kind {
                SCStreamOutputType::Audio => TrackKind::Meeting,
                SCStreamOutputType::Microphone => TrackKind::Microphone,
                _ => return,
            };
            if let Err(error) = self.write(sample, track) {
                let detail = format!("{}: {error}", track.label("Meeting audio"));
                let _ = self.ivars().controls.send(Stop::Interrupted(detail));
            }
        }
    }
);

impl AudioOutput {
    fn write(&self, sample: &CMSampleBuffer, track: TrackKind) -> Result<(), String> {
        // ScreenCaptureKit can deliver empty or not-ready buffers during stream setup.
        if !unsafe { sample.is_valid() && sample.data_is_ready() } {
            return Ok(());
        }
        let frames = unsafe { sample.num_samples() };
        if frames <= 0 {
            return Ok(());
        }
        let (timestamp, rate, samples) = read_pcm(sample, frames as usize)?;
        let mut recording = self
            .ivars()
            .recording
            .lock()
            .map_err(|error| error.to_string())?;
        if let Some(recording) = recording.as_mut() {
            recording.append(track, timestamp, rate, &samples)?;
        }
        Ok(())
    }
}

fn read_pcm(sample: &CMSampleBuffer, frames: usize) -> Result<(f64, u32, Vec<f32>), String> {
    // The trailing AudioBuffer array is variable-length in Core Audio.
    #[repr(C)]
    struct Buffers {
        count: u32,
        data: [AudioBuffer; 8],
    }

    let description = unsafe { sample.format_description() }.ok_or("Missing audio format.")?;
    let format =
        unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref() }
            .ok_or("Missing PCM audio format.")?;
    let flags = format.mFormatFlags;
    if format.mFormatID != kAudioFormatLinearPCM || flags & kAudioFormatFlagIsBigEndian != 0 {
        return Err("macOS supplied an unsupported audio format.".into());
    }
    let convert: fn(*const c_void, usize) -> f32 = match (format.mBitsPerChannel, flags) {
        (32, flags) if flags & kAudioFormatFlagIsFloat != 0 => {
            |base, index| unsafe { base.cast::<f32>().add(index).read_unaligned() }
        }
        (16, flags) if flags & kAudioFormatFlagIsSignedInteger != 0 => |base, index| unsafe {
            f32::from(base.cast::<i16>().add(index).read_unaligned()) / 32768.0
        },
        _ => {
            return Err(format!(
                "Unsupported {}-bit PCM format (flags {flags:#x}).",
                format.mBitsPerChannel
            ));
        }
    };
    let mut buffers = MaybeUninit::<Buffers>::zeroed();
    let mut block = null_mut::<CMBlockBuffer>();
    let mut needed = 0;
    let result = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            &mut needed,
            null_mut(),
            0,
            None,
            None,
            0,
            null_mut(),
        )
    };
    if result != 0 || needed == 0 {
        return Err(format!(
            "Couldn’t size the macOS audio buffer (error {result})."
        ));
    }
    if needed > size_of::<Buffers>() {
        return Err("Too many input channels.".into());
    }
    let result = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            &mut needed,
            buffers.as_mut_ptr().cast::<AudioBufferList>(),
            needed,
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block,
        )
    };
    // The returned block owns the memory referenced by each AudioBuffer.
    let _block = NonNull::new(block).map(|block| unsafe { CFRetained::from_raw(block) });
    if result != 0 {
        return Err(format!("Couldn’t read audio from macOS (error {result})."));
    }
    let buffers = unsafe { buffers.assume_init() };
    let buffers = buffers
        .data
        .get(..buffers.count as usize)
        .ok_or("Too many input channels.")?;
    let rate = format.mSampleRate.round() as u32;
    let timestamp = unsafe { sample.presentation_time_stamp().seconds() };
    let mut mono = vec![0.0; frames];
    let mut channels = 0usize;
    for buffer in buffers {
        let count = buffer.mNumberChannels as usize;
        let samples = (buffer.mDataByteSize as usize) / (format.mBitsPerChannel as usize / 8);
        if buffer.mData.is_null() || count == 0 || samples < frames * count {
            continue;
        }
        channels += count;
        for (index, frame) in mono.iter_mut().enumerate() {
            for channel in 0..count {
                *frame += convert(buffer.mData, index * count + channel);
            }
        }
    }
    if channels == 0 && frames != 0 {
        return Err("macOS returned an incomplete audio buffer.".into());
    }
    if channels > 1 {
        mono.iter_mut()
            .for_each(|sample| *sample /= channels as f32);
    }
    Ok((timestamp, rate, mono))
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_audio_types::{AudioStreamBasicDescription, kAudioFormatFlagIsPacked};
    use objc2_core_media::{
        CMAudioFormatDescriptionCreate, CMAudioSampleBufferCreateReadyWithPacketDescriptions,
        CMTime, kCMBlockBufferAssureMemoryNowFlag,
    };
    use std::ptr::null;

    #[test]
    fn reads_interleaved_stereo_pcm_from_core_media() {
        let mut format = AudioStreamBasicDescription {
            mSampleRate: 48_000.0,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 8,
            mFramesPerPacket: 1,
            mBytesPerFrame: 8,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let data: [f32; 4] = [0.5, 0.0, -0.5, 0.5];
        let length = size_of::<[f32; 4]>();
        let (mut description, mut block, mut sample) = (null(), null_mut(), null_mut());

        // Core Media takes ownership of the allocations and copies the PCM data in this fixture.
        let sample = unsafe {
            assert_eq!(
                CMAudioFormatDescriptionCreate(
                    None,
                    NonNull::from(&mut format),
                    0,
                    null(),
                    0,
                    null(),
                    None,
                    NonNull::from(&mut description)
                ),
                0
            );
            let description = CFRetained::from_raw(NonNull::new(description.cast_mut()).unwrap());
            assert_eq!(
                CMBlockBuffer::create_with_memory_block(
                    None,
                    null_mut(),
                    length,
                    None,
                    null(),
                    0,
                    length,
                    kCMBlockBufferAssureMemoryNowFlag,
                    NonNull::from(&mut block)
                ),
                0
            );
            let block = CFRetained::from_raw(NonNull::new(block).unwrap());
            assert_eq!(
                CMBlockBuffer::replace_data_bytes(NonNull::from(&data).cast(), &block, 0, length),
                0
            );
            assert_eq!(
                CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                    None,
                    &block,
                    &description,
                    2,
                    CMTime::new(3, 1),
                    null(),
                    NonNull::from(&mut sample)
                ),
                0
            );
            CFRetained::from_raw(NonNull::new(sample).unwrap())
        };
        assert_eq!(
            read_pcm(&sample, 2).unwrap(),
            (3.0, 48_000, vec![0.25, 0.0])
        );
    }
}
