use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::audio::PreviewChunk;
use crate::transcribe::{self, TimedText};

pub struct Worker {
    pub input: SyncSender<PreviewChunk>,
    cancelled: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Worker {
    pub fn start(
        model: PathBuf,
        publish: impl Fn(Result<Vec<TimedText>, String>) + Send + 'static,
    ) -> Result<Self, String> {
        let (input, audio) = mpsc::sync_channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let thread = thread::Builder::new()
            .name("live-transcript".into())
            .spawn(move || {
                let run = || {
                    let engine = transcribe::load(&model)?;
                    let mut state = engine.create_state().map_err(|error| error.to_string())?;
                    while !stop.load(Ordering::Relaxed) {
                        match audio.recv_timeout(Duration::from_millis(100)) {
                            Ok(chunk) => {
                                let segments = transcribe::live(&mut state, chunk)?;
                                if !segments.is_empty() && !stop.load(Ordering::Relaxed) {
                                    publish(Ok(segments));
                                }
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                            Err(RecvTimeoutError::Timeout) => {}
                        }
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    publish(Err(error));
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            input,
            cancelled,
            thread,
        })
    }

    pub fn stop(self) {
        self.cancelled.store(true, Ordering::Relaxed);
        drop(self.input);
        let _ = self.thread.join();
    }
}
