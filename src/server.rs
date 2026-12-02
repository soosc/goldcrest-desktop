//! Talks to the self-hosted Goldcrest server: uploads each finished meeting, then waits for its notes.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::unversioned::multipart::{Form, Part};

use crate::audio::TrackKind;
use crate::{Meeting, app_folder, meetings};

const CONNECTION_FILE: &str = "connection.json";
/// Saved in each meeting's folder once it has been uploaded.
pub const NOTES_FILE: &str = "notes.json";
/// The server's limit on the desktop app's draft transcript.
const DRAFT_TRANSCRIPT_LENGTH: usize = 500_000;
const RESPONSE_LIMIT: u64 = 20 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Connection {
    pub url: String,
    token: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Notes {
    /// The server the meeting went to, so switching servers doesn't mix them up.
    pub server: String,
    #[serde(default)]
    pub recording: Option<Remote>,
    /// Why the server refused the upload. Cleared by trying again.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Remote {
    pub id: u64,
    pub title: String,
    pub status: String,
    #[serde(default)]
    pub failure_message: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub follow_ups: Vec<String>,
    #[serde(default)]
    pub action_items: Vec<ActionItem>,
    #[serde(default)]
    pub transcript: Vec<Segment>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionItem {
    pub description: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub due_on: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub speaker: String,
    pub starts_at_ms: u64,
    pub text: String,
}

impl Remote {
    pub fn processing(&self) -> bool {
        matches!(
            self.status.as_str(),
            "uploaded" | "transcribing" | "summarizing"
        )
    }
}

pub enum Failure {
    /// The server said no. Trying again won't help until something changes.
    Rejected(String),
    /// The server couldn't be reached or is overloaded. Try again later.
    Unavailable(String),
}

impl Failure {
    pub fn message(self) -> String {
        match self {
            Self::Rejected(message) | Self::Unavailable(message) => message,
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    recording: Remote,
}

#[derive(Deserialize)]
struct Account {
    email_address: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    #[serde(default)]
    details: Vec<String>,
}

impl Connection {
    pub fn new(url: &str, token: &str) -> Result<Self, String> {
        let url = url.trim().trim_end_matches('/');
        let token = token.trim();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err("Enter the server’s address, starting with https:// or http://.".into());
        }
        if token.is_empty() {
            return Err("Paste an API token from the server’s API tokens page.".into());
        }
        Ok(Self {
            url: url.into(),
            token: token.into(),
        })
    }

    pub fn load() -> Option<Self> {
        serde_json::from_slice(&fs::read(app_folder()?.join(CONNECTION_FILE)).ok()?).ok()
    }

    /// Only this user can read the file, like the recordings beside it.
    pub fn save(&self) -> Result<(), String> {
        let folder = app_folder().ok_or("macOS did not return a home folder.")?;
        let json = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        write_private(&folder.join(CONNECTION_FILE), &json)
            .map_err(|error| format!("Couldn’t save the server settings: {error}"))
    }

    pub fn forget() {
        if let Some(folder) = app_folder() {
            let _ = fs::remove_file(folder.join(CONNECTION_FILE));
        }
    }

    pub fn host(&self) -> &str {
        self.url
            .split_once("://")
            .map_or(&self.url, |(_, host)| host)
    }

    /// Checks the token and returns the account it belongs to.
    pub fn account(&self) -> Result<String, Failure> {
        let request = agent().get(format!("{}/api/v1/account", self.url));
        self.read::<Account>(self.authorize(request).call())
            .map(|account| account.email_address)
    }

    pub fn upload(&self, meeting: &Meeting) -> Result<Remote, Failure> {
        let started_at = iso8601(meeting.started);
        let mut draft = meeting.transcript().unwrap_or_default();
        if let Some((cut, _)) = draft.char_indices().nth(DRAFT_TRANSCRIPT_LENGTH) {
            draft.truncate(cut);
        }
        let mut form = Form::new()
            .text("started_at", &started_at)
            .text("draft_transcript", &draft);
        for track in TrackKind::ALL {
            let path = meeting.folder.join(track.file());
            if !path.is_file() {
                continue;
            }
            let part = Part::file(&path)
                .and_then(|part| {
                    part.file_name(track.file())
                        .mime_str("audio/wav")
                        .map_err(std::io::Error::other)
                })
                .map_err(|error| {
                    Failure::Rejected(format!("Couldn’t read {}: {error}", track.file()))
                })?;
            form = form.part(field(track), part);
        }
        let request = agent().post(format!("{}/api/v1/recordings", self.url));
        self.read::<Envelope>(self.authorize(request).send(form))
            .map(|envelope| envelope.recording)
    }

    pub fn fetch(&self, id: u64) -> Result<Remote, Failure> {
        let request = agent().get(format!("{}/api/v1/recordings/{id}", self.url));
        self.read::<Envelope>(self.authorize(request).call())
            .map(|envelope| envelope.recording)
    }

    pub fn retry(&self, id: u64) -> Result<Remote, Failure> {
        let request = agent().post(format!("{}/api/v1/recordings/{id}/processing", self.url));
        self.read::<Envelope>(self.authorize(request).send_empty())
            .map(|envelope| envelope.recording)
    }

    fn authorize<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        request
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/json")
    }

    fn read<T: DeserializeOwned>(
        &self,
        result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<T, Failure> {
        let mut response = result.map_err(|error| {
            Failure::Unavailable(format!("Couldn’t reach {}: {error}", self.host()))
        })?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(RESPONSE_LIMIT)
            .read_to_string()
            .map_err(|error| {
                Failure::Unavailable(format!("{} stopped answering: {error}", self.host()))
            })?;
        if (200..300).contains(&status) {
            return serde_json::from_str(&body).map_err(|error| {
                Failure::Rejected(format!(
                    "{} sent a reply this app doesn’t understand ({error}). Is it a Goldcrest server?",
                    self.host()
                ))
            });
        }
        let message = serde_json::from_str::<ErrorBody>(&body).map_or_else(
            |_| format!("{} answered with error {status}.", self.host()),
            |body| {
                if body.details.is_empty() {
                    body.error
                } else {
                    format!("{} {}", body.error, body.details.join(" "))
                }
            },
        );
        Err(match status {
            401 => Failure::Rejected(
                "The server didn’t accept the API token. Connect again with a new one.".into(),
            ),
            408 | 429 | 500.. => Failure::Unavailable(message),
            _ => Failure::Rejected(message),
        })
    }
}

impl Notes {
    pub fn load(folder: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(folder.join(NOTES_FILE)).ok()?).ok()
    }

    fn save(&self, folder: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        write_private(&folder.join(NOTES_FILE), &json).map_err(|error| error.to_string())
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(120)))
        .timeout_recv_body(Some(Duration::from_secs(60)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .new_agent()
}

fn field(track: TrackKind) -> &'static str {
    match track {
        TrackKind::Microphone => "microphone_audio",
        TrackKind::Meeting => "meeting_audio",
    }
}

/// Writes through a temporary file so a crash never leaves half a file, readable only by this user.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let staging = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(staging, path)
}

/// Formats seconds since 1970 as UTC, like 2026-12-01T15:04:05Z.
fn iso8601(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as i64;
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

pub enum Command {
    /// Look for work now instead of at the next interval.
    Sync,
    Connect(Connection),
    Disconnect,
    Retry(PathBuf),
}

pub enum Update {
    Uploading(Option<PathBuf>),
    /// A meeting's saved notes changed.
    Changed,
    /// Why syncing is stuck, or None once it works again.
    Problem(Option<String>),
    Connected(Result<(Connection, String), String>),
}

/// Runs the uploads and status checks on a thread of their own, so the window never waits on the network.
pub fn start(updates: Sender<Update>) -> Sender<Command> {
    let (commands, received) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("server-sync".into())
        .spawn(move || run(&received, &updates));
    commands
}

fn run(commands: &Receiver<Command>, updates: &Sender<Update>) {
    let mut wait = Duration::ZERO;
    loop {
        match commands.recv_timeout(wait) {
            Ok(Command::Connect(connection)) => {
                let result = connection
                    .account()
                    .map_err(Failure::message)
                    .and_then(|email| connection.save().map(|()| email));
                if updates
                    .send(Update::Connected(result.map(|email| (connection, email))))
                    .is_err()
                {
                    return;
                }
            }
            Ok(Command::Disconnect) => Connection::forget(),
            Ok(Command::Retry(folder)) => retry(&folder, updates),
            Ok(Command::Sync) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        wait = match sync(updates) {
            Ok(true) => Duration::from_secs(5),
            Ok(false) => Duration::from_secs(30),
            // Back off while the server is down, up to five minutes.
            Err(()) => (wait * 2).clamp(Duration::from_secs(10), Duration::from_secs(300)),
        };
    }
}

/// Uploads finished meetings and refreshes ones the server is still working on. Returns whether any are in progress.
fn sync(updates: &Sender<Update>) -> Result<bool, ()> {
    let Some(connection) = Connection::load() else {
        let _ = updates.send(Update::Problem(None));
        return Ok(false);
    };
    let mut busy = false;
    for meeting in meetings() {
        if !meeting.has_transcript() {
            continue;
        }
        let result = match &meeting.notes {
            None => {
                let _ = updates.send(Update::Uploading(Some(meeting.folder.clone())));
                let result = connection.upload(&meeting);
                let _ = updates.send(Update::Uploading(None));
                result
            }
            Some(Notes {
                server,
                recording: Some(remote),
                ..
            }) if *server == connection.url && remote.processing() => connection.fetch(remote.id),
            _ => continue,
        };
        let notes = match result {
            Ok(remote) => {
                busy |= remote.processing();
                Notes {
                    server: connection.url.clone(),
                    recording: Some(remote),
                    error: None,
                }
            }
            Err(Failure::Rejected(message)) => Notes {
                server: connection.url.clone(),
                recording: meeting.notes.clone().and_then(|notes| notes.recording),
                error: Some(message),
            },
            Err(Failure::Unavailable(message)) => {
                let _ = updates.send(Update::Problem(Some(message)));
                return Err(());
            }
        };
        if meeting.notes.as_ref() == Some(&notes) {
            continue;
        }
        if let Err(error) = notes.save(&meeting.folder) {
            let _ = updates.send(Update::Problem(Some(format!(
                "Couldn’t save notes for a meeting: {error}"
            ))));
            return Err(());
        }
        let _ = updates.send(Update::Changed);
    }
    let _ = updates.send(Update::Problem(None));
    Ok(busy)
}

fn retry(folder: &Path, updates: &Sender<Update>) {
    let Some(notes) = Notes::load(folder) else {
        return;
    };
    match notes.recording {
        // The server already has it and failed: ask it to process the meeting again.
        Some(remote) if remote.status == "failed" => {
            let Some(connection) = Connection::load().filter(|c| c.url == notes.server) else {
                return;
            };
            let notes = match connection.retry(remote.id) {
                Ok(remote) => Notes {
                    recording: Some(remote),
                    error: None,
                    ..notes
                },
                Err(failure) => Notes {
                    recording: Some(remote),
                    error: Some(failure.message()),
                    ..notes
                },
            };
            let _ = notes.save(folder);
        }
        // The upload itself failed: forget it so the next sync uploads again.
        _ => {
            let _ = fs::remove_file(folder.join(NOTES_FILE));
        }
    }
    let _ = updates.send(Update::Changed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(iso8601(0.0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_796_144_109.9), "2026-12-01T16:55:09Z");
        assert_eq!(iso8601(951_782_400.0), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn checks_the_address_and_token() {
        assert!(Connection::new("notes.example.com", "goldcrest_x").is_err());
        assert!(Connection::new("https://notes.example.com", "  ").is_err());
        let connection = Connection::new(" https://notes.example.com/ ", " goldcrest_x ")
            .ok()
            .unwrap();
        assert_eq!(connection.url, "https://notes.example.com");
        assert_eq!(connection.host(), "notes.example.com");
    }

    #[test]
    fn reads_the_servers_recording_json() {
        let json = r#"{"recording":{"id":7,"title":"Standup","status":"ready","started_at":null,
            "failure_message":null,"url":"http://x/recordings/7","summary":"Short.","decisions":["Ship it"],
            "follow_ups":[],"action_items":[{"description":"Write tests","owner":"Priya","due_on":"2026-12-03",
            "transcript_at_ms":1000,"completed_at":null}],
            "transcript":[{"speaker":"You","starts_at_ms":0,"ends_at_ms":900,"text":"Hello"}]}}"#;
        let remote = serde_json::from_str::<Envelope>(json)
            .ok()
            .unwrap()
            .recording;
        assert_eq!(remote.action_items[0].owner.as_deref(), Some("Priya"));
        assert!(!remote.processing());
    }
}
