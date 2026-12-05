//! Talks to the self-hosted Goldcrest server: uploads each finished meeting, then waits for its notes.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::unversioned::multipart::{Form, Part};

use crate::audio::TrackKind;
use crate::notepad::{self, TypedNotes};
use crate::transcribe::{self, TimedText};
use crate::{Meeting, app_folder, meetings, model_path};

const CONNECTION_FILE: &str = "connection.json";
/// The server's settings from its last sync, so a recording that ends offline still knows whether to transcribe here.
const SETTINGS_FILE: &str = "server_settings.json";
/// The templates the account can use, from the last sync, for the picker beside the notepad.
const TEMPLATES_FILE: &str = "templates.json";
/// The events on the account's Google Calendar, which the server reads when the person has connected it there.
const GOOGLE_EVENTS_FILE: &str = "google_events.json";
/// How long the Google Calendar events are kept before the sync asks the server again.
const GOOGLE_EVENTS_AGE: f64 = 300.0;
/// Saved in each meeting's folder once it has been uploaded.
pub const NOTES_FILE: &str = "notes.json";
/// The server's limit on the desktop app's draft transcript.
const DRAFT_TRANSCRIPT_LENGTH: usize = 500_000;
const RESPONSE_LIMIT: u64 = 20 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// What the person typed during the meeting.
    #[serde(default)]
    pub notes: Option<String>,
    /// The notes the server wrote around what was typed.
    #[serde(default)]
    pub enhanced_notes: Vec<NoteBlock>,
}

/// One heading, point or paragraph of the enhanced notes.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteBlock {
    /// `heading`, `point` or `paragraph`.
    pub style: String,
    #[serde(default)]
    pub depth: u8,
    pub text: String,
    /// Whether the words are the person's own, rather than the server's.
    #[serde(default)]
    pub from_notes: bool,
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
    #[serde(default)]
    pub speaker_label: Option<String>,
    pub starts_at_ms: u64,
    pub text: String,
}

#[derive(Deserialize)]
pub struct Brief {
    pub meetings: Vec<BriefMeeting>,
}

#[derive(Deserialize)]
pub struct BriefMeeting {
    pub id: u64,
    pub title: String,
    pub held_at: String,
    pub summary: String,
    pub open_actions: Vec<ActionItem>,
}

/// How the server wants meetings sent, from `GET /api/v1/settings`, which an admin sets on its Settings page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// `server` to upload the audio for the server to transcribe, or `desktop` to transcribe on this Mac.
    pub transcription_location: String,
    /// Whether to upload the audio. Always true when the server transcribes.
    pub desktop_uploads_audio: bool,
}

/// The templates the account can write notes with, from `GET /api/v1/templates`, and the one meetings use unless the
/// person picks another.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Templates {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub templates: Vec<Template>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Template {
    pub key: String,
    pub name: String,
}

impl Templates {
    pub fn load() -> Option<Self> {
        serde_json::from_slice(&fs::read(app_folder()?.join(TEMPLATES_FILE)).ok()?).ok()
    }

    fn save(&self) {
        if let (Some(folder), Ok(json)) = (app_folder(), serde_json::to_vec_pretty(self)) {
            let _ = write_private(&folder.join(TEMPLATES_FILE), &json);
        }
    }

    fn forget() {
        if let Some(folder) = app_folder() {
            let _ = fs::remove_file(folder.join(TEMPLATES_FILE));
        }
    }
}

/// The server's answer about the account's Google Calendar, from the last time the sync asked.
#[derive(Default, Deserialize, Serialize)]
pub struct GoogleEvents {
    /// False when the person hasn't connected Google Calendar on the server, or the server can't do it.
    pub connected: bool,
    #[serde(default)]
    pub events: Vec<GoogleEvent>,
    /// When the sync asked, in seconds since 1970.
    #[serde(default)]
    pub fetched_at: f64,
}

#[derive(Deserialize, Serialize)]
pub struct GoogleEvent {
    pub title: String,
    pub starts_at: f64,
    pub ends_at: f64,
    pub agenda: Option<String>,
    #[serde(default)]
    pub attendees: Vec<crate::calendar::Attendee>,
}

impl GoogleEvents {
    pub fn load() -> Option<Self> {
        serde_json::from_slice(&fs::read(app_folder()?.join(GOOGLE_EVENTS_FILE)).ok()?).ok()
    }

    fn save(&self) {
        if let (Some(folder), Ok(json)) = (app_folder(), serde_json::to_vec(self)) {
            let _ = write_private(&folder.join(GOOGLE_EVENTS_FILE), &json);
        }
    }

    fn forget() {
        if let Some(folder) = app_folder() {
            let _ = fs::remove_file(folder.join(GOOGLE_EVENTS_FILE));
        }
    }

    fn fresh(&self, now: f64) -> bool {
        (now - self.fetched_at).abs() < GOOGLE_EVENTS_AGE
    }
}

impl Settings {
    pub fn load() -> Option<Self> {
        serde_json::from_slice(&fs::read(app_folder()?.join(SETTINGS_FILE)).ok()?).ok()
    }

    fn save(&self) {
        if let (Some(folder), Ok(json)) = (app_folder(), serde_json::to_vec_pretty(self)) {
            let _ = write_private(&folder.join(SETTINGS_FILE), &json);
        }
    }

    fn forget() {
        if let Some(folder) = app_folder() {
            let _ = fs::remove_file(folder.join(SETTINGS_FILE));
        }
    }

    pub fn on_desktop(&self) -> bool {
        self.transcription_location == "desktop"
    }
}

/// Whether a meeting that just ended should be transcribed on this Mac. Only skipped when the Mac is connected to a
/// server that transcribes for itself; with no server, or one that wants the Mac's transcript, it's done here.
pub fn transcribes_here(connection: Option<&Connection>, settings: Option<&Settings>) -> bool {
    !matches!((connection, settings), (Some(_), Some(settings)) if !settings.on_desktop())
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
        let url = server_url(url)?;
        let token = token.trim();
        if token.is_empty() {
            return Err("Paste an API token from the server’s API tokens page.".into());
        }
        Ok(Self {
            url,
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
        // Another account's calendar mustn't show until this one's has been read.
        GoogleEvents::forget();
        write_private(&folder.join(CONNECTION_FILE), &json)
            .map_err(|error| format!("Couldn’t save the server settings: {error}"))
    }

    pub fn forget() {
        if let Some(folder) = app_folder() {
            let _ = fs::remove_file(folder.join(CONNECTION_FILE));
        }
        Settings::forget();
        Templates::forget();
        GoogleEvents::forget();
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

    /// The server's settings. `None` from a server too old to have them, which transcribes for itself.
    pub fn settings(&self) -> Result<Option<Settings>, Failure> {
        let request = agent().get(format!("{}/api/v1/settings", self.url));
        match self.authorize(request).call() {
            Ok(response) if response.status() == 404 => Ok(None),
            result => self.read::<Settings>(result).map(Some),
        }
    }

    /// The account's templates. `None` from a server too old to have them.
    pub fn templates(&self) -> Result<Option<Templates>, Failure> {
        let request = agent().get(format!("{}/api/v1/templates", self.url));
        match self.authorize(request).call() {
            Ok(response) if response.status() == 404 => Ok(None),
            result => self.read::<Templates>(result).map(Some),
        }
    }

    /// Sends a finished meeting the way the server's settings ask: the audio for the server to transcribe, or this
    /// Mac's transcript, with the audio only if the server takes it.
    pub fn upload(
        &self,
        meeting: &Meeting,
        settings: Option<&Settings>,
    ) -> Result<Remote, Failure> {
        let started_at = iso8601(meeting.started);
        let mut draft = meeting.transcript().unwrap_or_default();
        if let Some((cut, _)) = draft.char_indices().nth(DRAFT_TRANSCRIPT_LENGTH) {
            draft.truncate(cut);
        }
        let segments = match settings {
            Some(settings) if settings.on_desktop() => {
                let segments = transcribe::saved_segments(&meeting.folder).ok_or_else(|| {
                    Failure::Rejected("This meeting wasn’t transcribed on this Mac.".into())
                })?;
                Some(segments_json(&segments))
            }
            _ => None,
        };
        let send_audio = settings
            .is_none_or(|settings| !settings.on_desktop() || settings.desktop_uploads_audio);
        let mut form = Form::new()
            .text("started_at", &started_at)
            .text("draft_transcript", &draft);
        let attendees;
        if let Some(calendar) = &meeting.calendar {
            attendees = serde_json::to_string(&calendar.attendees)
                .map_err(|error| Failure::Rejected(error.to_string()))?;
            form = form
                .text("title", &calendar.title)
                .text("calendar_attendees", &attendees);
        }
        if let Some(segments) = &segments {
            form = form.text("transcript_segments", segments);
        }
        let template = notepad::template_for(&meeting.folder, &self.url);
        if let Some(template) = &template {
            form = form.text("template", template);
        }
        let typed = TypedNotes::load(&meeting.folder).and_then(|notes| notes.for_upload());
        if let Some((notes, typed_at)) = &typed {
            form = form
                .text("notes", notes)
                .text("notes_typed_at_ms", typed_at);
        }
        for track in TrackKind::ALL {
            if !send_audio {
                break;
            }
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

    pub fn meeting_brief(&self, details: &crate::calendar::Details) -> Result<Brief, Failure> {
        let names: Vec<_> = details
            .attendees
            .iter()
            .filter(|person| !person.current_user)
            .filter_map(|person| person.name.as_deref())
            .collect();
        let request = agent().post(format!("{}/api/v1/meeting_brief", self.url));
        let body = serde_json::json!({
            "title": details.title, "attendee_names": names,
        })
        .to_string();
        let response = self
            .authorize(request)
            .header("Content-Type", "application/json")
            .send(body.as_bytes());
        match response {
            Ok(response) if response.status() == 404 => Err(Failure::Rejected(
                "Update your Goldcrest server to include previous meetings in the brief.".into(),
            )),
            result => self.read(result),
        }
    }

    /// The events on the account's Google Calendar between two times. Not connected, from a server too old to read it.
    pub fn google_events(&self, from: f64, until: f64) -> Result<GoogleEvents, Failure> {
        let request = agent().get(format!(
            "{}/api/v1/calendar_events?from={}&until={}",
            self.url, from as i64, until as i64
        ));
        match self.authorize(request).call() {
            Ok(response) if response.status() == 404 => Ok(GoogleEvents::default()),
            result => self.read(result),
        }
    }

    pub fn retry(&self, id: u64) -> Result<Remote, Failure> {
        let request = agent().post(format!("{}/api/v1/recordings/{id}/processing", self.url));
        self.read::<Envelope>(self.authorize(request).send_empty())
            .map(|envelope| envelope.recording)
    }

    /// Asks the server to start a browser sign-in for this Mac. Needs no token.
    fn start_sign_in(&self) -> Result<SignInStart, Failure> {
        let request = agent()
            .post(format!("{}/api/v1/device_authorizations", self.url))
            .header("Accept", "application/json");
        self.read(request.send_form([("client_name", client_name().as_str())]))
    }

    /// Checks whether the browser sign-in was approved, and collects the token once it is.
    fn finish_sign_in(&self, device_code: &str) -> Result<SignInReply, Failure> {
        let request = agent()
            .post(format!("{}/api/v1/device_token", self.url))
            .header("Accept", "application/json");
        self.read(request.send_form([("device_code", device_code)]))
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

#[derive(Deserialize)]
struct SignInStart {
    device_code: String,
    user_code: String,
    verification_url_complete: String,
    expires_in: u64,
    interval: u64,
}

/// `202` while the sign-in waits for approval, then `201` with the token.
#[derive(Deserialize)]
struct SignInReply {
    #[serde(default)]
    api_token: Option<String>,
    #[serde(default)]
    email_address: Option<String>,
}

/// Checks an address the person typed or the organization set, and tidies it to `https://host` form.
pub fn server_url(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.contains(char::is_whitespace)
    {
        return Err("Enter the server’s address, starting with https:// or http://.".into());
    }
    Ok(url.into())
}

/// The transcript in the shape the server's `transcript_segments` field takes.
fn segments_json(segments: &[TimedText]) -> String {
    serde_json::to_string(segments).unwrap_or_else(|_| "[]".into())
}

/// What the server calls this Mac's token on its API tokens page, so the person can tell their Macs apart.
#[expect(
    deprecated,
    reason = "NSHost is the only Foundation API for the computer's name"
)]
fn client_name() -> String {
    let computer = objc2_foundation::NSHost::currentHost()
        .localizedName()
        .map(|name| name.to_string())
        .filter(|name| !name.trim().is_empty());
    match computer {
        Some(computer) => format!("Goldcrest on {computer}"),
        None => "Goldcrest desktop app".into(),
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
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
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

/// Reads the account's Google Calendar events from the server every few minutes, for matching recordings to meetings.
/// A failure keeps the last ones.
fn refresh_google_events(connection: &Connection) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    if GoogleEvents::load().is_some_and(|cached| cached.fresh(now)) {
        return;
    }
    if let Ok(mut events) = connection.google_events(now - 12.0 * 3600.0, now + 24.0 * 3600.0) {
        events.fetched_at = now;
        events.save();
    }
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
    /// Sign in to the server at this address through the browser.
    SignIn(String),
    CancelSignIn,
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
    /// The browser sign-in started: show this code, and open this page.
    SignInCode {
        code: String,
        url: String,
    },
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
    // Dropping the sender stops the sign-in that's waiting for approval.
    let mut sign_in_cancel: Option<Sender<()>> = None;
    loop {
        match commands.recv_timeout(wait) {
            Ok(Command::SignIn(url)) => {
                let (cancel, cancelled) = mpsc::channel();
                // Replacing an earlier sign-in's sender stops it.
                drop(sign_in_cancel.replace(cancel));
                let updates = updates.clone();
                let _ = std::thread::Builder::new()
                    .name("sign-in".into())
                    .spawn(move || sign_in(url, &cancelled, &updates));
                continue;
            }
            Ok(Command::CancelSignIn) => {
                drop(sign_in_cancel.take());
                continue;
            }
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
            Ok(Command::Disconnect) => {
                drop(sign_in_cancel.take());
                Connection::forget();
            }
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

/// Signs in through the browser: the server gives a code to show and a page to open, then the person approves this
/// Mac there while this checks back every few seconds.
fn sign_in(url: String, cancelled: &Receiver<()>, updates: &Sender<Update>) {
    let anonymous = Connection {
        url,
        token: String::new(),
    };
    let result = (|| {
        let start = anonymous.start_sign_in().map_err(Failure::message)?;
        let _ = updates.send(Update::SignInCode {
            code: start.user_code,
            url: start.verification_url_complete,
        });
        let deadline = Instant::now() + Duration::from_secs(start.expires_in);
        let mut interval = Duration::from_secs(start.interval.clamp(1, 60));
        loop {
            match cancelled.recv_timeout(interval) {
                Err(RecvTimeoutError::Timeout) => {}
                // Cancelled: the window already moved on, so there's nothing to report.
                _ => return Ok(None),
            }
            if Instant::now() > deadline {
                return Err("The sign-in expired before it was approved. Try again.".to_owned());
            }
            match anonymous.finish_sign_in(&start.device_code) {
                Ok(SignInReply {
                    api_token: Some(token),
                    email_address,
                }) => {
                    if matches!(cancelled.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        return Ok(None);
                    }
                    let connection = Connection {
                        url: anonymous.url.clone(),
                        token,
                    };
                    connection.save()?;
                    return Ok(Some((connection, email_address.unwrap_or_default())));
                }
                Ok(_) => {}
                // A dropped connection or a busy server: wait longer and keep checking until it expires.
                Err(Failure::Unavailable(_)) => {
                    interval = (interval * 2).min(Duration::from_secs(30))
                }
                Err(Failure::Rejected(message)) => return Err(message),
            }
        }
    })();
    match result {
        Ok(Some(connected)) => {
            let _ = updates.send(Update::Connected(Ok(connected)));
        }
        Ok(None) => {}
        Err(message) => {
            let _ = updates.send(Update::Connected(Err(message)));
        }
    }
}

/// Uploads finished meetings and refreshes ones the server is still working on. Returns whether any are in progress.
fn sync(updates: &Sender<Update>) -> Result<bool, ()> {
    let Some(connection) = Connection::load() else {
        let _ = updates.send(Update::Problem(None));
        return Ok(false);
    };
    let settings = match connection.settings() {
        Ok(settings) => {
            match &settings {
                Some(settings) => settings.save(),
                None => Settings::forget(),
            }
            settings
        }
        Err(failure) => {
            let _ = updates.send(Update::Problem(Some(failure.message())));
            return Err(());
        }
    };
    // Templates only fill the picker, so failing to read them doesn't hold up uploads.
    match connection.templates() {
        Ok(Some(templates)) => templates.save(),
        Ok(None) => Templates::forget(),
        Err(_) => {}
    }
    refresh_google_events(&connection);
    let mut busy = false;
    for meeting in meetings() {
        if !meeting.finished() {
            continue;
        }
        let result = match &meeting.notes {
            None => {
                let _ = updates.send(Update::Uploading(Some(meeting.folder.clone())));
                let result = transcribe_if_needed(&meeting, settings.as_ref())
                    .and_then(|()| connection.upload(&meeting, settings.as_ref()));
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

/// A server that wants this Mac's transcript gets one even for a meeting left for the server to transcribe before an
/// admin changed the setting.
fn transcribe_if_needed(meeting: &Meeting, settings: Option<&Settings>) -> Result<(), Failure> {
    if settings.is_some_and(Settings::on_desktop)
        && transcribe::saved_segments(&meeting.folder).is_none()
    {
        transcribe::meeting(&model_path(), &meeting.folder, "Others").map_err(Failure::Rejected)?;
    }
    Ok(())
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
    fn reads_the_servers_google_calendar_answer() {
        let answer: GoogleEvents = serde_json::from_str(
            r#"{"connected":true,"events":[{"id":"x","title":"Planning","starts_at":1796137200.0,"ends_at":1796139000.0,
                "agenda":null,"attendees":[{"name":"Sam","current_user":true},{"name":null,"current_user":false}]}]}"#,
        )
        .unwrap();
        assert!(answer.connected);
        assert_eq!(answer.events[0].title, "Planning");
        assert_eq!(answer.events[0].attendees.len(), 2);
        let revoked: GoogleEvents =
            serde_json::from_str(r#"{"connected":false,"events":[],"error":"Connect it again."}"#)
                .unwrap();
        assert!(!revoked.connected);
        assert!(!revoked.fresh(1_000.0));
        assert!(
            GoogleEvents {
                fetched_at: 900.0,
                ..revoked
            }
            .fresh(1_000.0)
        );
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
    fn transcribes_on_this_mac_unless_a_connected_server_does_it() {
        let connection = Connection::new("https://notes.example.com", "goldcrest_x").ok();
        let server = Settings {
            transcription_location: "server".into(),
            desktop_uploads_audio: true,
        };
        let desktop = Settings {
            transcription_location: "desktop".into(),
            desktop_uploads_audio: false,
        };
        assert!(transcribes_here(None, None));
        assert!(transcribes_here(None, Some(&server)));
        assert!(transcribes_here(connection.as_ref(), None));
        assert!(transcribes_here(connection.as_ref(), Some(&desktop)));
        assert!(!transcribes_here(connection.as_ref(), Some(&server)));
    }

    #[test]
    fn tidies_a_server_address() {
        assert_eq!(
            server_url(" https://notes.example.com/ ").ok().as_deref(),
            Some("https://notes.example.com")
        );
        assert!(server_url("notes.example.com").is_err());
        assert!(server_url("https://notes example.com").is_err());
    }

    #[test]
    fn reads_the_servers_settings_and_sign_in_replies() {
        let settings: Settings = serde_json::from_str(
            r#"{"transcription_location":"desktop","desktop_uploads_audio":false}"#,
        )
        .ok()
        .unwrap();
        assert!(settings.on_desktop());
        assert!(!settings.desktop_uploads_audio);

        let start: SignInStart = serde_json::from_str(
            r#"{"device_code":"d","user_code":"BCDF-GHJK","verification_url":"https://x/device",
            "verification_url_complete":"https://x/device?code=BCDFGHJK","expires_in":600,"interval":5}"#,
        )
        .ok()
        .unwrap();
        assert_eq!((start.user_code.as_str(), start.interval), ("BCDF-GHJK", 5));

        let pending: SignInReply = serde_json::from_str(r#"{"status":"pending","interval":5}"#)
            .ok()
            .unwrap();
        assert!(pending.api_token.is_none());
        let approved: SignInReply =
            serde_json::from_str(r#"{"api_token":"goldcrest_x","email_address":"a@example.com"}"#)
                .ok()
                .unwrap();
        assert_eq!(approved.api_token.as_deref(), Some("goldcrest_x"));
    }

    #[test]
    fn reads_the_servers_templates() {
        let templates: Templates = serde_json::from_str(
            r#"{"default":"standup","templates":[{"key":"standup","name":"Standup","kind":"built_in",
            "sections":[{"heading":"Done","guidance":null}]},{"key":"12","name":"Retro","kind":"personal","sections":[]}]}"#,
        )
        .ok()
        .unwrap();
        assert_eq!(templates.default.as_deref(), Some("standup"));
        assert_eq!(
            templates
                .templates
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["Standup", "Retro"]
        );
    }

    #[test]
    fn sends_segments_in_the_servers_shape() {
        let json = segments_json(&[TimedText {
            speaker: "You".into(),
            starts_at_ms: 0,
            ends_at_ms: 1500,
            text: "Hello".into(),
        }]);
        assert_eq!(
            json,
            r#"[{"speaker":"You","starts_at_ms":0,"ends_at_ms":1500,"text":"Hello"}]"#
        );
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
        assert!(remote.enhanced_notes.is_empty());

        let json = r#"{"recording":{"id":8,"title":"Pricing","status":"ready","notes":"pricing",
            "enhanced_notes":[{"style":"heading","depth":0,"text":"Pricing","from_notes":true,"transcript_at_ms":[]},
            {"style":"point","depth":1,"text":"Too high for SMB","from_notes":false,"transcript_at_ms":[61000]}]}}"#;
        let remote = serde_json::from_str::<Envelope>(json)
            .ok()
            .unwrap()
            .recording;
        assert_eq!(remote.notes.as_deref(), Some("pricing"));
        assert_eq!(
            remote
                .enhanced_notes
                .iter()
                .map(|block| (block.style.as_str(), block.depth, block.from_notes))
                .collect::<Vec<_>>(),
            [("heading", 0, true), ("point", 1, false)]
        );
    }
}
