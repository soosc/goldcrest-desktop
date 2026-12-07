use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAboutPanelOptionVersion, NSAlert, NSAlertFirstButtonReturn, NSAlertThirdButtonReturn,
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezelStyle,
    NSBorderType, NSBox, NSBoxType, NSButton, NSColor, NSControlSize, NSControlStateValueOff,
    NSControlStateValueOn, NSControlTextEditingDelegate, NSFont, NSFontWeightMedium,
    NSFontWeightSemibold, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeString, NSPopUpButton,
    NSScrollView, NSSecureTextField, NSSegmentSwitchTracking, NSSegmentedControl, NSTableCellView,
    NSTableColumn, NSTableColumnResizingOptions, NSTableView, NSTableViewColumnAutoresizingStyle,
    NSTableViewDataSource, NSTableViewDelegate, NSTableViewRowSizeStyle, NSTableViewStyle,
    NSTextAlignment, NSTextDelegate, NSTextField, NSTextView, NSTextViewDelegate, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindow, NSWindowDelegate, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSBundle, NSDate, NSDateFormatter, NSDateFormatterStyle, NSDictionary, NSIndexSet,
    NSInteger, NSNotification, NSObject, NSPoint, NSRange, NSRect, NSSize, NSString, NSTimer,
    NSURL, NSUserDefaults,
};

use crate::managed::{self, ManagedServer};
use crate::notepad::{self, TypedNotes};
use crate::rich::{self, Rich};
use crate::server::{self, Command, Connection, Remote, Settings, Templates, Update};
use crate::{
    Meeting, RECORDED_FILE, calendar, capture, meetings, model_path, new_recording_folder, preview,
    recordings_folder, transcribe,
};

const ROW_HEIGHT: f64 = 46.0;
const NOTES_TAB: NSInteger = 0;
/// The notepad's title and hint take this much of the top of its page.
const NOTEPAD_TOP: f64 = 98.0;
/// The live transcript's pane under the notepad.
const LIVE_PANE_HEIGHT: f64 = 220.0;
const LIVE_TRANSCRIPT_PREFERENCE: &str = "LiveTranscript";
/// The title the server gives a meeting until its notes are written.
const UNTITLED: &str = "Untitled meeting";

enum Event {
    Started(PathBuf),
    Preview(Result<Vec<transcribe::TimedText>, String>),
    Transcribing,
    Finished {
        folder: Option<PathBuf>,
        /// The transcript, or `None` when the meeting was left for the server to transcribe.
        outcome: Result<Option<String>, String>,
        warning: Option<String>,
    },
}

#[derive(Clone, Copy)]
enum Stage {
    Starting,
    Recording(Instant),
    Stopping,
    Transcribing,
}

/// The meeting being recorded right now.
struct Live {
    folder: Option<PathBuf>,
    stage: Stage,
    /// When the audio started, which the typed notes' times count from.
    started: Option<Instant>,
    preview: Option<LivePreview>,
}

#[derive(Default)]
struct LivePreview {
    segments: Vec<transcribe::TimedText>,
    error: Option<String>,
}

impl LivePreview {
    fn update(&mut self, result: Result<Vec<transcribe::TimedText>, String>) {
        match result {
            Ok(segments) => {
                self.segments.extend(segments);
                self.segments.sort_by_key(|segment| segment.starts_at_ms);
                let excess = self.segments.len().saturating_sub(500);
                self.segments.drain(..excess);
            }
            Err(error) => self.error = Some(error),
        }
    }
}

#[derive(Default)]
struct Session {
    stop: Option<Sender<capture::Stop>>,
    results: Option<Receiver<Event>>,
}

enum Selection {
    Keep,
    First,
    Folder(PathBuf),
    Nothing,
}

/// Where a meeting is on its way from this Mac to finished notes.
enum State<'a> {
    Live(Stage),
    /// The recording stopped before it was done, or wasn't transcribed with no server to send it to.
    NotTranscribed,
    Local,
    Waiting,
    Uploading,
    Problem(&'a str),
    Processing(&'a Remote),
    Ready(&'a Remote),
    Failed(&'a Remote, Option<&'a str>),
}

struct Sheet {
    panel: Retained<NSWindow>,
    help: Retained<NSTextField>,
    address: Retained<NSTextField>,
    token: Retained<NSSecureTextField>,
    message: Retained<NSTextField>,
    connect: Retained<NSButton>,
    disconnect: Retained<NSButton>,
}

struct BriefRequest {
    event: calendar::Event,
    connection: Connection,
    result: Receiver<Result<server::Brief, String>>,
}

struct WindowState {
    window: Retained<NSWindow>,
    sidebar: Retained<NSVisualEffectView>,
    divider: Retained<NSBox>,
    page: Retained<NSView>,
    record: Retained<NSButton>,
    live_transcript: Retained<NSButton>,
    calendar_button: Retained<NSButton>,
    calendar: calendar::Calendar,
    calendar_selection: RefCell<calendar::Selection>,
    calendar_permission: RefCell<Option<Receiver<bool>>>,
    brief_request: RefCell<Option<BriefRequest>>,
    /// Whether the page last showed the live transcript, so new lines follow only a reader who's already there.
    showing_live: Cell<bool>,
    status: Retained<NSTextField>,
    table: Retained<NSTableView>,
    server_label: Retained<NSTextField>,
    server_button: Retained<NSButton>,
    welcome: Retained<NSView>,
    welcome_title: Retained<NSTextField>,
    welcome_text: Retained<NSTextField>,
    welcome_record: Retained<NSButton>,
    welcome_connect: Retained<NSButton>,
    /// Where the person types notes while a meeting records.
    notepad: Retained<NSView>,
    notepad_title: Retained<NSTextField>,
    notepad_hint: Retained<NSTextField>,
    notepad_text: Retained<NSTextView>,
    live_label: Retained<NSTextField>,
    live_text: Retained<NSTextView>,
    typed: RefCell<TypedNotes>,
    template_label: Retained<NSTextField>,
    template_picker: Retained<NSPopUpButton>,
    /// The key of each item in the template picker, in order; empty for no template.
    template_keys: RefCell<Vec<String>>,
    /// The template picked for the meeting being recorded, if the person changed it.
    picked_template: RefCell<Option<String>>,
    detail: Retained<NSView>,
    title: Retained<NSTextField>,
    details: Retained<NSTextField>,
    tabs: Retained<NSSegmentedControl>,
    retry: Retained<NSButton>,
    copy: Retained<NSButton>,
    reveal: Retained<NSButton>,
    text: Retained<NSTextView>,
    sheet: Sheet,
    /// The server address the organization set with a configuration profile, if any.
    managed: Option<ManagedServer>,
    /// Waiting for the person to approve this Mac in the browser.
    signing_in: RefCell<bool>,
    row_dates: Retained<NSDateFormatter>,
    title_dates: Retained<NSDateFormatter>,
    meetings: RefCell<Vec<Meeting>>,
    live: RefCell<Option<Live>>,
    uploading: RefCell<Option<PathBuf>>,
    connection: RefCell<Option<Connection>>,
    problem: RefCell<Option<String>>,
    session: RefCell<Session>,
    sync: Sender<Command>,
    updates: Receiver<Update>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = WindowState]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn close_app(&self, _app: &NSApplication) -> bool { true }

        #[unsafe(method(applicationShouldTerminate:))]
        fn quit(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            if self.can_close() { NSApplicationTerminateReply::TerminateNow }
            else { NSApplicationTerminateReply::TerminateCancel }
        }
    }

    unsafe impl NSWindowDelegate for Controller {
        #[unsafe(method(windowShouldClose:))]
        fn close_window(&self, _window: &NSWindow) -> bool { self.can_close() }

        #[unsafe(method(windowDidResize:))]
        fn resized(&self, _notification: &NSNotification) { self.layout_columns(); }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {}

    unsafe impl NSTextDelegate for Controller {
        #[unsafe(method(textDidChange:))]
        fn text_changed(&self, _notification: &NSNotification) { self.notes_changed(); }
    }

    unsafe impl NSTextViewDelegate for Controller {}

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn row_count(&self, _table: &NSTableView) -> NSInteger {
            self.ivars().meetings.borrow().len() as NSInteger
        }
    }

    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn row_view(
            &self,
            table: &NSTableView,
            _column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            let meetings = self.ivars().meetings.borrow();
            usize::try_from(row)
                .ok()
                .and_then(|row| meetings.get(row))
                .map(|meeting| self.meeting_row(meeting, table.bounds().size.width))
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_changed(&self, _notification: &NSNotification) { self.show_selected(); }
    }

    impl Controller {
        #[unsafe(method(showAbout:))]
        fn show_about(&self, sender: Option<&AnyObject>) {
            let app = NSApplication::sharedApplication(self.mtm());
            let bundle = NSBundle::mainBundle();
            let info_string = |key| {
                bundle.objectForInfoDictionaryKey(&NSString::from_str(key))
                    .and_then(|value| value.downcast::<NSString>().ok())
            };
            let nightly = info_string("GoldcrestChannel")
                .is_some_and(|channel| channel.isEqualToString(&NSString::from_str("nightly")));
            if nightly && let Some(build) = info_string("CFBundleVersion") {
                let version = NSString::from_str(&format!("nightly {build}"));
                // SAFETY: AppKit expects a string for the build version option.
                unsafe {
                    let options = NSDictionary::<NSString, AnyObject>::from_slices(
                        &[NSAboutPanelOptionVersion], &[&version],
                    );
                    app.orderFrontStandardAboutPanelWithOptions(&options);
                }
            } else {
                app.orderFrontStandardAboutPanel(sender);
            }
        }

        #[unsafe(method(toggleRecording:))]
        fn toggle(&self, _sender: Option<&AnyObject>) {
            let stage = self.ivars().live.borrow().as_ref().map(|live| live.stage);
            match stage {
                None => self.start(),
                Some(Stage::Recording(_)) => {
                    if let Some(stop) = self.ivars().session.borrow_mut().stop.take() {
                        let _ = stop.send(capture::Stop::User);
                    }
                    self.set_stage(Stage::Stopping);
                }
                Some(_) => {}
            }
        }

        #[unsafe(method(copyText:))]
        fn copy_text(&self, _sender: Option<&AnyObject>) {
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            pasteboard.setString_forType(&self.ivars().text.string(), unsafe { NSPasteboardTypeString });
        }

        #[unsafe(method(revealMeeting:))]
        fn reveal(&self, _sender: Option<&AnyObject>) {
            let folder = self.selected(|meeting| meeting.folder.clone()).or_else(recordings_folder);
            if let Some(path) = folder {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
        }

        #[unsafe(method(retryMeeting:))]
        fn retry(&self, _sender: Option<&AnyObject>) {
            if let Some(folder) = self.selected(|meeting| meeting.folder.clone()) {
                let _ = self.ivars().sync.send(Command::Retry(folder));
                self.say("Trying again…");
            }
        }

        #[unsafe(method(chooseTemplate:))]
        fn choose_template(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            let index = usize::try_from(ivars.template_picker.indexOfSelectedItem()).ok();
            let key = index.and_then(|index| ivars.template_keys.borrow().get(index).cloned());
            ivars.picked_template.replace(key);
            self.save_template();
        }

        #[unsafe(method(switchTab:))]
        fn switch_tab(&self, _sender: Option<&AnyObject>) { self.show_selected(); }

        #[unsafe(method(showConnect:))]
        fn show_connect(&self, _sender: Option<&AnyObject>) { self.open_sheet(); }

        #[unsafe(method(saveLiveTranscriptPreference:))]
        fn save_live_transcript_preference(&self, _sender: Option<&AnyObject>) {
            NSUserDefaults::standardUserDefaults().setBool_forKey(
                self.ivars().live_transcript.state() == NSControlStateValueOn,
                &NSString::from_str(LIVE_TRANSCRIPT_PREFERENCE),
            );
        }

        #[unsafe(method(showCalendar:))]
        fn show_calendar(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            // With Google Calendar on the server, the Mac's calendars are optional: ask for them once.
            if ivars.calendar.has_access()
                || (calendar::google_connected() && !ivars.calendar.can_ask())
            {
                self.choose_calendar_event();
            } else if ivars.calendar_permission.borrow().is_none() {
                ivars.calendar_permission.replace(Some(ivars.calendar.request_access()));
                self.refresh_controls();
            }
        }

        /// Signs in through the browser, or with a pasted token if there is one.
        #[unsafe(method(connect:))]
        fn connect(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            let sheet = &ivars.sheet;
            let token = sheet.token.stringValue().to_string();
            let address = sheet.address.stringValue().to_string();
            if token.trim().is_empty() {
                match server::server_url(&address) {
                    Ok(url) => {
                        self.sheet_message("Starting the sign-in…", false);
                        sheet.connect.setEnabled(false);
                        ivars.signing_in.replace(true);
                        let _ = ivars.sync.send(Command::SignIn(url));
                    }
                    Err(message) => self.sheet_message(&message, true),
                }
                return;
            }
            match Connection::new(&address, &token) {
                Ok(connection) => {
                    self.sheet_message("Checking the server…", false);
                    sheet.connect.setEnabled(false);
                    let _ = ivars.sync.send(Command::Connect(connection));
                }
                Err(message) => self.sheet_message(&message, true),
            }
        }

        #[unsafe(method(cancelConnect:))]
        fn cancel_connect(&self, _sender: Option<&AnyObject>) {
            if self.ivars().signing_in.replace(false) {
                let _ = self.ivars().sync.send(Command::CancelSignIn);
            }
            self.close_sheet();
        }

        #[unsafe(method(disconnect:))]
        fn disconnect(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            let _ = ivars.sync.send(Command::Disconnect);
            ivars.signing_in.replace(false);
            ivars.connection.replace(None);
            ivars.problem.replace(None);
            self.close_sheet();
            self.say("Disconnected. New meetings stay on this Mac.");
            self.refresh_footer();
            self.refresh_controls();
            self.reload(Selection::Keep);
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            self.poll_recording();
            self.poll_sync();
            self.poll_calendar_permission();
            self.poll_brief();
        }
    }
);

impl Controller {
    fn poll_calendar_permission(&self) {
        let ivars = self.ivars();
        let result = ivars
            .calendar_permission
            .borrow()
            .as_ref()
            .map(Receiver::try_recv);
        match result {
            Some(Ok(allowed)) => {
                ivars.calendar_permission.replace(None);
                self.refresh_controls();
                if (allowed || calendar::google_connected()) && ivars.live.borrow().is_none() {
                    self.choose_calendar_event();
                } else if !allowed {
                    self.say("Allow Calendar access in System Settings → Privacy & Security.");
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                ivars.calendar_permission.replace(None);
                self.refresh_controls();
                self.say("Calendar access couldn’t be checked. Try again.");
            }
            _ => {}
        }
    }

    fn choose_calendar_event(&self) {
        let ivars = self.ivars();
        let now = NSDate::now().timeIntervalSince1970();
        let mut events = calendar::events(&ivars.calendar, now, now + 86_400.0);
        events.truncate(30);
        let mtm = self.mtm();
        let picker =
            NSPopUpButton::initWithFrame_pullsDown(mtm.alloc(), rect(0.0, 0.0, 460.0, 28.0), false);
        picker.addItemWithTitle(&NSString::from_str(
            "Automatically match an ongoing meeting",
        ));
        picker.addItemWithTitle(&NSString::from_str("Record without a calendar event"));
        let mut event_labels = std::collections::HashSet::new();
        events.retain(|event| {
            let starts = NSDate::dateWithTimeIntervalSince1970(event.starts_at);
            let label = format!(
                "{} · {}",
                ivars.row_dates.stringFromDate(&starts),
                event.details.title
            );
            if event_labels.insert(label.clone()) {
                picker.addItemWithTitle(&NSString::from_str(&label));
                true
            } else {
                false
            }
        });
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(
            "Calendar event for your next recording",
        ));
        alert.setInformativeText(&NSString::from_str(
            "Choose an event for a pre-meeting brief or to attach its title and attendees to your next recording.",
        ));
        alert.setAccessoryView(Some(&picker));
        alert.addButtonWithTitle(&NSString::from_str("Use Selection"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert
            .addButtonWithTitle(&NSString::from_str("Show Brief"))
            .setEnabled(!events.is_empty());
        let response = alert.runModal();
        let index = picker.indexOfSelectedItem();
        if response == NSAlertThirdButtonReturn {
            if let Some(event) = calendar_event_at(events, index) {
                self.request_brief(event);
            } else {
                self.say("Select a calendar event to open its brief.");
            }
            return;
        }
        if response != NSAlertFirstButtonReturn {
            return;
        }
        let (choice, status) = match index {
            0 => (
                calendar::Selection::Automatic,
                "Calendar matching is automatic.".into(),
            ),
            1 => (
                calendar::Selection::None,
                "The next recording will skip Calendar.".into(),
            ),
            index => {
                let Some(event) = calendar_event_at(events, index) else {
                    return;
                };
                let status = format!("Next recording: {}", event.details.title);
                (calendar::Selection::Event(event), status)
            }
        };
        ivars.calendar_selection.replace(choice);
        self.say(&status);
    }

    fn request_brief(&self, event: calendar::Event) {
        let ivars = self.ivars();
        let connection = ivars.connection.borrow().clone();
        let Some(connection) = connection else {
            self.show_brief(
                &event,
                Err("Connect your Goldcrest server to include previous meetings."),
            );
            return;
        };
        let client = connection.clone();
        let details = event.details.clone();
        let (send, result) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("meeting-brief".into())
            .spawn(move || {
                let brief = client
                    .meeting_brief(&details)
                    .map_err(server::Failure::message);
                let _ = send.send(brief);
            });
        if let Err(error) = worker {
            self.show_brief(
                &event,
                Err(&format!("Couldn’t load previous meetings: {error}")),
            );
            return;
        }
        ivars.brief_request.replace(Some(BriefRequest {
            event,
            connection,
            result,
        }));
        self.say("Loading the pre-meeting brief…");
        self.refresh_controls();
    }

    fn poll_brief(&self) {
        let ivars = self.ivars();
        if ivars.sheet.panel.isVisible() || ivars.live.borrow().is_some() {
            return;
        }
        let result = ivars
            .brief_request
            .borrow()
            .as_ref()
            .map(|request| request.result.try_recv());
        let result = match result {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                Err("Couldn’t load previous meetings.".into())
            }
            _ => return,
        };
        let Some(request) = ivars.brief_request.take() else {
            return;
        };
        self.say("");
        self.refresh_controls();
        if ivars.connection.borrow().as_ref() == Some(&request.connection) {
            self.show_brief(
                &request.event,
                result
                    .as_ref()
                    .map(|brief| (brief, request.connection.url.as_str()))
                    .map_err(String::as_str),
            );
        }
    }

    fn show_brief(&self, event: &calendar::Event, history: Result<(&server::Brief, &str), &str>) {
        let mtm = self.mtm();
        let start = NSDate::dateWithTimeIntervalSince1970(event.starts_at);
        let when = self.ivars().title_dates.stringFromDate(&start).to_string();
        let content = rich::brief(event, &when, history);
        let scroll = NSScrollView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, 480.0, 300.0));
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        let text = NSTextView::initWithFrame(
            mtm.alloc(),
            NSRect::new(NSPoint::ZERO, scroll.contentSize()),
        );
        text.setEditable(false);
        text.setSelectable(true);
        text.setVerticallyResizable(true);
        text.setHorizontallyResizable(false);
        text.setTextContainerInset(NSSize::new(8.0, 8.0));
        if let Some(container) = unsafe { text.textContainer() } {
            container.setWidthTracksTextView(true);
        }
        if let Some(storage) = unsafe { text.textStorage() } {
            storage.setAttributedString(content.text());
        }
        scroll.setDocumentView(Some(&text));
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&event.details.title));
        alert.setAccessoryView(Some(&scroll));
        alert.addButtonWithTitle(&NSString::from_str("Done"));
        alert.runModal();
    }

    fn open_sheet(&self) {
        let ivars = self.ivars();
        let sheet = &ivars.sheet;
        if sheet.panel.isVisible() {
            return;
        }
        let connection = ivars.connection.borrow();
        let locked = ivars.managed.as_ref().filter(|managed| managed.locked);
        let address = match (locked, connection.as_ref(), ivars.managed.as_ref()) {
            (Some(managed), _, _) | (None, None, Some(managed)) => managed.url.as_str(),
            (None, Some(connection), _) => connection.url.as_str(),
            (None, None, None) => "",
        };
        sheet.address.setStringValue(&NSString::from_str(address));
        sheet.address.setEnabled(locked.is_none());
        sheet.help.setStringValue(&NSString::from_str(if locked.is_some() {
            "Your organization set this Mac up to use the server below, which writes the notes. Press \
             Sign In and approve this Mac in your browser."
        } else {
            "Your Goldcrest server writes the notes. Enter its address, press Sign In and approve this \
             Mac in your browser. Or paste an API token from the server instead."
        }));
        sheet.token.setStringValue(&NSString::from_str(""));
        sheet.message.setStringValue(&NSString::from_str(""));
        sheet.connect.setEnabled(true);
        sheet.disconnect.setHidden(connection.is_none());
        ivars
            .window
            .beginSheet_completionHandler(&sheet.panel, None);
        sheet
            .panel
            .makeFirstResponder(Some(if locked.is_some() || !address.is_empty() {
                &*sheet.connect
            } else {
                &*sheet.address
            }));
    }

    fn start(&self) {
        // Decided now, from the server's settings at its last sync, so a meeting that ends offline still knows.
        let transcribe_here = server::transcribes_here(
            self.ivars().connection.borrow().as_ref(),
            Settings::load().as_ref(),
        );
        if transcribe_here && !model_path().is_file() {
            self.say("The Whisper model is missing. Rebuild the app with script/build-app.");
            return;
        }
        let model = model_path();
        let ivars = self.ivars();
        let live_preview = ivars.live_transcript.state() == NSControlStateValueOn;
        ivars.brief_request.replace(None);
        let calendar_selection = ivars.calendar_selection.take();
        let calendar =
            calendar_selection.details(&ivars.calendar, NSDate::now().timeIntervalSince1970());
        let (send_stop, stop) = mpsc::channel();
        let (send_event, results) = mpsc::channel();
        let controls = send_stop.clone();
        let worker = std::thread::Builder::new()
            .name("meeting-audio".into())
            .spawn(move || {
                autoreleasepool(|_| {
                    let mut folder = None;
                    let mut warning = None;
                    let outcome = (|| {
                        let capture = capture::system_audio()?;
                        let path = new_recording_folder(capture.app)?;
                        folder = Some(path.clone());
                        if let Some(details) = &calendar {
                            details.save(&path)?;
                        }
                        let mut preview = None;
                        if live_preview {
                            let publish = send_event.clone();
                            match preview::Worker::start(model.clone(), move |update| {
                                let _ = publish.send(Event::Preview(update));
                            }) {
                                Ok(worker) => preview = Some(worker),
                                Err(error) => {
                                    let _ = send_event.send(Event::Preview(Err(error)));
                                }
                            }
                        }
                        let started = path.clone();
                        let captured = capture::record(
                            capture.filter,
                            &path,
                            stop,
                            controls,
                            preview.as_ref().map(|worker| worker.input.clone()),
                            || {
                                let _ = send_event.send(Event::Started(started));
                            },
                        );
                        if let Some(worker) = preview {
                            worker.stop();
                        }
                        warning = captured?.warning;
                        let transcript = if transcribe_here {
                            let _ = send_event.send(Event::Transcribing);
                            transcribe::meeting(&model, &path, "Others").map(Some)
                        } else {
                            Ok(None)
                        };
                        // Marks the meeting ready to upload, even if transcribing failed: the server may
                        // transcribe it, or the upload tries again.
                        std::fs::write(path.join(RECORDED_FILE), "")
                            .map_err(|error| format!("Couldn’t save the recording: {error}"))?;
                        transcript
                    })();
                    let _ = send_event.send(Event::Finished {
                        folder,
                        outcome,
                        warning,
                    });
                });
            });
        if let Err(error) = worker {
            self.say(&format!("Couldn’t start recording: {error}"));
            return;
        }
        *self.ivars().session.borrow_mut() = Session {
            stop: Some(send_stop),
            results: Some(results),
        };
        self.ivars().live.replace(Some(Live {
            folder: None,
            stage: Stage::Starting,
            started: None,
            preview: live_preview.then(LivePreview::default),
        }));
        self.ivars().typed.replace(TypedNotes::default());
        self.ivars().picked_template.replace(None);
        self.fill_template_picker();
        self.ivars().notepad_text.setString(&NSString::from_str(""));
        self.say("");
        self.refresh_controls();
        self.reload(Selection::Nothing);
        self.ivars()
            .window
            .makeFirstResponder(Some(&self.ivars().notepad_text));
    }

    /// Lists the account's templates beside the notepad, with its default picked. Hidden without a server that has
    /// templates.
    fn fill_template_picker(&self) {
        let ivars = self.ivars();
        let templates = Templates::load().filter(|templates| {
            ivars.connection.borrow().is_some() && !templates.templates.is_empty()
        });
        ivars.template_picker.setHidden(templates.is_none());
        ivars.template_label.setHidden(templates.is_none());
        let (Some(templates), Some(menu)) = (templates, ivars.template_picker.menu()) else {
            ivars.template_keys.replace(Vec::new());
            return;
        };
        menu.removeAllItems();
        menu.setAutoenablesItems(false);
        let mut keys = vec![String::new()];
        menu.addItem(&picker_item("No template", self.mtm()));
        for template in &templates.templates {
            menu.addItem(&picker_item(&template.name, self.mtm()));
            keys.push(template.key.clone());
        }
        let selected = templates
            .default
            .and_then(|default| keys.iter().position(|key| *key == default))
            .unwrap_or(0);
        ivars
            .template_picker
            .selectItemAtIndex(selected as NSInteger);
        ivars.template_keys.replace(keys);
    }

    /// Saves the picked template in the meeting's folder once it has one, for the upload.
    fn save_template(&self) {
        let ivars = self.ivars();
        let picked = ivars.picked_template.borrow();
        let live = ivars.live.borrow();
        let connection = ivars.connection.borrow();
        if let (Some(key), Some(folder), Some(connection)) = (
            picked.as_deref(),
            live.as_ref().and_then(|live| live.folder.as_deref()),
            connection.as_ref(),
        ) && let Err(error) = notepad::save_template(folder, &connection.url, key)
        {
            self.say(&error);
        }
    }

    /// Keeps the typed notes and when each line was typed, and saves them in the meeting's folder once it has one.
    fn notes_changed(&self) {
        let ivars = self.ivars();
        let live = ivars.live.borrow();
        let Some(live) = live.as_ref() else {
            return;
        };
        let now_ms = live.started.map_or(0, |started| {
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        let mut typed = ivars.typed.borrow_mut();
        typed.update(&ivars.notepad_text.string().to_string(), now_ms);
        if let Some(folder) = &live.folder
            && let Err(error) = typed.save(folder)
        {
            self.say(&error);
        }
    }

    fn poll_recording(&self) {
        let event = {
            let session = self.ivars().session.borrow();
            session.results.as_ref().map(Receiver::try_recv)
        };
        match event {
            Some(Ok(Event::Started(folder))) => {
                let started = Instant::now();
                // Notes typed while the recording was starting count from its start.
                let typed = self.ivars().typed.borrow();
                if !typed.is_blank()
                    && let Err(error) = typed.save(&folder)
                {
                    self.say(&error);
                }
                drop(typed);
                // Updated in place, so the live preview set up when recording began carries on.
                if let Some(live) = self.ivars().live.borrow_mut().as_mut() {
                    live.folder = Some(folder.clone());
                    live.stage = Stage::Recording(started);
                    live.started = Some(started);
                }
                self.save_template();
                self.refresh_controls();
                self.reload(Selection::Folder(folder));
            }
            Some(Ok(Event::Preview(result))) => {
                if let Some(preview) = self
                    .ivars()
                    .live
                    .borrow_mut()
                    .as_mut()
                    .and_then(|live| live.preview.as_mut())
                {
                    preview.update(result);
                }
                self.show_live_pane();
            }
            Some(Ok(Event::Transcribing)) => {
                self.set_stage(Stage::Transcribing);
                self.reload(Selection::Keep);
            }
            Some(Ok(Event::Finished {
                folder,
                outcome,
                warning,
            })) => {
                let connected = self.ivars().connection.borrow().is_some();
                let status = match &outcome {
                    Ok(_) if warning.is_some() => warning.unwrap_or_default(),
                    Ok(None) => "Recorded. Sending it to your server to transcribe.".into(),
                    Ok(Some(transcript)) if transcript.is_empty() => {
                        "No speech was detected. The audio was saved.".into()
                    }
                    Ok(Some(_)) if connected => {
                        "Transcribed. Sending it to your server for notes.".into()
                    }
                    Ok(Some(_)) => {
                        "Transcribed on this Mac. Connect your server to get notes.".into()
                    }
                    Err(error) => error.clone(),
                };
                self.finish_session(&status);
                self.reload(folder.map_or(Selection::Keep, Selection::Folder));
                let _ = self.ivars().sync.send(Command::Sync);
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.finish_session("The recording stopped unexpectedly.");
                self.reload(Selection::Keep);
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {
                let recording = matches!(
                    self.ivars().live.borrow().as_ref().map(|live| live.stage),
                    Some(Stage::Recording(_))
                );
                if recording {
                    self.refresh_controls();
                }
            }
            None => {}
        }
    }

    fn poll_sync(&self) {
        let ivars = self.ivars();
        let mut changed = false;
        while let Ok(update) = ivars.updates.try_recv() {
            match update {
                Update::Uploading(folder) => {
                    ivars.uploading.replace(folder);
                    changed = true;
                }
                Update::Changed => changed = true,
                Update::Problem(problem) => {
                    if *ivars.problem.borrow() != problem {
                        ivars.problem.replace(problem);
                        self.refresh_footer();
                    }
                }
                Update::Connected(Ok((connection, email))) => {
                    ivars.signing_in.replace(false);
                    self.say(&if email.is_empty() {
                        format!("Connected to {}.", connection.host())
                    } else {
                        format!("Connected to {} as {email}.", connection.host())
                    });
                    ivars.connection.replace(Some(connection));
                    self.close_sheet();
                    self.refresh_footer();
                    self.refresh_controls();
                    let _ = ivars.sync.send(Command::Sync);
                    changed = true;
                }
                Update::Connected(Err(message)) => {
                    ivars.signing_in.replace(false);
                    self.sheet_message(&message, true);
                    ivars.sheet.connect.setEnabled(true);
                }
                Update::SignInCode { code, url } => {
                    if *ivars.signing_in.borrow() {
                        self.sheet_message(
                            &format!(
                                "Approve this Mac in the browser window that opened. Check that it shows \
                                 the code {code}."
                            ),
                            false,
                        );
                        if let Some(url) = NSURL::URLWithString(&NSString::from_str(&url)) {
                            NSWorkspace::sharedWorkspace().openURL(&url);
                        }
                    }
                }
            }
        }
        if changed {
            self.reload(Selection::Keep);
        }
    }

    fn finish_session(&self, status: &str) {
        *self.ivars().session.borrow_mut() = Session::default();
        self.ivars().live.replace(None);
        self.say(status);
        self.refresh_controls();
    }

    fn set_stage(&self, stage: Stage) {
        if let Some(live) = self.ivars().live.borrow_mut().as_mut() {
            live.stage = stage;
        }
        self.refresh_controls();
    }

    fn say(&self, status: &str) {
        self.ivars()
            .status
            .setStringValue(&NSString::from_str(status));
    }

    /// Updates both record buttons and, while recording, the live pane.
    fn refresh_controls(&self) {
        let ivars = self.ivars();
        let stage = ivars.live.borrow().as_ref().map(|live| live.stage);
        let (title, enabled, stop) = match stage {
            None => ("Start Recording".to_owned(), true, false),
            Some(Stage::Starting) => ("Starting…".into(), false, false),
            Some(Stage::Recording(started)) => (
                format!(
                    "Stop Recording   {}",
                    rich::clock(started.elapsed().as_secs())
                ),
                true,
                true,
            ),
            Some(Stage::Stopping) => ("Finishing…".into(), false, false),
            Some(Stage::Transcribing) => ("Transcribing…".into(), false, false),
        };
        let color = if stop {
            NSColor::systemRedColor()
        } else {
            NSColor::controlAccentColor()
        };
        for button in [&ivars.record, &ivars.welcome_record] {
            button.setTitle(&NSString::from_str(&title));
            button.setEnabled(enabled);
            button.setBezelColor(Some(&color));
        }
        ivars.calendar_button.setEnabled(
            stage.is_none()
                && ivars.calendar_permission.borrow().is_none()
                && ivars.brief_request.borrow().is_none(),
        );
        ivars.live_transcript.setEnabled(stage.is_none());
        let (heading, body) = match stage {
            None => (
                "Record a meeting".to_owned(),
                "One button records any call: Zoom, Teams, Google Meet, Slack, FaceTime or anything \
                 else your Mac plays. Then your server writes the notes, with a summary, action items \
                 and decisions.",
            ),
            Some(Stage::Starting) => (
                "Starting…".into(),
                "Getting your microphone and Mac audio ready. If macOS asks, allow Goldcrest \
                 to record.",
            ),
            Some(Stage::Recording(started)) => (
                format!("Recording  {}", rich::clock(started.elapsed().as_secs())),
                "Capturing your microphone and everything your Mac plays, from any meeting app. \
                 Press Stop when the meeting ends.",
            ),
            Some(Stage::Stopping) => ("Finishing…".into(), "Saving the recording."),
            Some(Stage::Transcribing) => (
                "Transcribing…".into(),
                "Turning the recording into text on this Mac. Then it goes to your server for notes.",
            ),
        };
        ivars
            .welcome_title
            .setStringValue(&NSString::from_str(&heading));
        ivars.welcome_text.setStringValue(&NSString::from_str(body));
        ivars
            .welcome_connect
            .setHidden(stage.is_some() || ivars.connection.borrow().is_some());
        let hint = match stage {
            None | Some(Stage::Starting) => body,
            Some(Stage::Recording(_)) => {
                "Type notes as the meeting goes, in any shorthand. Your server writes them up with the \
                 transcript, under what you typed."
            }
            Some(Stage::Stopping) => "Saving the recording. You can keep typing.",
            Some(Stage::Transcribing) => {
                "Transcribing on this Mac. You can keep typing until it’s done."
            }
        };
        ivars
            .notepad_title
            .setStringValue(&NSString::from_str(&heading));
        ivars.notepad_hint.setStringValue(&NSString::from_str(hint));
    }

    fn refresh_footer(&self) {
        let ivars = self.ivars();
        let connection = ivars.connection.borrow();
        let problem = ivars.problem.borrow();
        let (text, color, button) = match (connection.as_ref(), problem.as_deref()) {
            (None, _) => (
                "Notes need your server".to_owned(),
                NSColor::secondaryLabelColor(),
                "Connect…",
            ),
            (Some(connection), Some(_)) => (
                format!("Can’t reach {}", connection.host()),
                NSColor::systemOrangeColor(),
                "Server…",
            ),
            (Some(connection), None) => (
                format!("Connected to {}", connection.host()),
                NSColor::secondaryLabelColor(),
                "Server…",
            ),
        };
        ivars
            .server_label
            .setStringValue(&NSString::from_str(&text));
        ivars.server_label.setTextColor(Some(&color));
        ivars
            .server_label
            .setToolTip(problem.as_deref().map(NSString::from_str).as_deref());
        ivars.server_button.setTitle(&NSString::from_str(button));
    }

    /// Re-reads the recordings folder, keeps or changes the selection, and redraws the meeting pane.
    fn reload(&self, selection: Selection) {
        let ivars = self.ivars();
        let current = self.selected(|meeting| meeting.folder.clone());
        let fresh = meetings();
        let target = match selection {
            Selection::Keep => current,
            Selection::First => fresh.first().map(|meeting| meeting.folder.clone()),
            Selection::Folder(folder) => Some(folder),
            Selection::Nothing => None,
        };
        let row = target.and_then(|path| fresh.iter().position(|meeting| meeting.folder == path));
        ivars.meetings.replace(fresh);
        ivars.table.reloadData();
        match row {
            Some(row) => {
                ivars.table.selectRowIndexes_byExtendingSelection(
                    &NSIndexSet::indexSetWithIndex(row),
                    false,
                );
                ivars.table.scrollRowToVisible(row as NSInteger);
            }
            None => unsafe { ivars.table.deselectAll(None) },
        }
        // Selecting the row that was already selected sends no notification, though its meeting may have changed.
        self.show_selected();
    }

    fn selected<T>(&self, read: impl FnOnce(&Meeting) -> T) -> Option<T> {
        let ivars = self.ivars();
        let row = usize::try_from(ivars.table.selectedRow()).ok()?;
        ivars.meetings.borrow().get(row).map(read)
    }

    fn show_selected(&self) {
        let ivars = self.ivars();
        let selected = self.selected(|meeting| meeting.folder.clone());
        let live = ivars.live.borrow().as_ref().map(|live| live.folder.clone());
        let recording = live.is_some();
        let welcome = match (&selected, live) {
            (None, _) => true,
            (Some(folder), Some(live)) => live.as_ref() == Some(folder),
            (Some(_), None) => false,
        };
        // While a meeting records, its page is the notepad.
        ivars.welcome.setHidden(!welcome || recording);
        ivars.notepad.setHidden(!(welcome && recording));
        self.show_live_pane();
        ivars.detail.setHidden(welcome);
        if !welcome {
            self.selected(|meeting| self.show_meeting(meeting));
        }
    }

    fn show_meeting(&self, meeting: &Meeting) {
        let ivars = self.ivars();
        let state = self.state(meeting);
        ivars
            .title
            .setStringValue(&NSString::from_str(&self.meeting_title(meeting, &state)));
        let date = NSDate::dateWithTimeIntervalSince1970(meeting.started);
        let mut details = vec![ivars.title_dates.stringFromDate(&date).to_string()];
        details.extend(meeting.duration.map(length));
        details.push(status_text(&state).to_owned());
        if let Some(calendar) = &meeting.calendar {
            details.extend(calendar.names().map(str::to_owned));
        }
        ivars
            .details
            .setStringValue(&NSString::from_str(&details.join("  ·  ")));
        ivars
            .retry
            .setHidden(!matches!(state, State::Problem(_) | State::Failed(..)));
        let (text, copyable) = if ivars.tabs.selectedSegment() == NOTES_TAB {
            self.notes_view(meeting, &state)
        } else {
            transcript_view(meeting, &state)
        };
        ivars.copy.setEnabled(copyable);
        // Leave the text alone when it hasn't changed, so a refresh doesn't lose the reader's place.
        if ivars.text.string().to_string() != text.plain() {
            if let Some(storage) = unsafe { ivars.text.textStorage() } {
                storage.setAttributedString(text.text());
            }
            ivars.text.setSelectedRange(NSRange::new(0, 0));
            ivars.text.scrollRangeToVisible(NSRange::new(0, 0));
        }
    }

    /// Shows the live transcript under the notepad while a recording that asked for one is going, and gives the
    /// notepad the whole page otherwise.
    fn show_live_pane(&self) {
        let ivars = self.ivars();
        let content = {
            let live = ivars.live.borrow();
            live.as_ref().and_then(|live| {
                let preview = live.preview.as_ref()?;
                let calendar = live.folder.as_deref().and_then(calendar::Details::load);
                Some(live_transcript(preview, calendar.as_ref()))
            })
        };
        let shown = content.is_some();
        let pane = if shown { LIVE_PANE_HEIGHT } else { 0.0 };
        let bounds = ivars.notepad.bounds();
        if let Some(scroll) = ivars.notepad_text.enclosingScrollView() {
            scroll.setFrame(rect(
                16.0,
                pane,
                bounds.size.width - 16.0,
                bounds.size.height - NOTEPAD_TOP - pane,
            ));
        }
        ivars.live_label.setHidden(!shown);
        if let Some(scroll) = ivars.live_text.enclosingScrollView() {
            scroll.setHidden(!shown);
        }
        // The live transcript follows new lines when it has just appeared or the reader is at the end, and otherwise
        // leaves them reading where they scrolled to.
        let was_shown = ivars.showing_live.replace(shown);
        let Some(text) = content else {
            return;
        };
        let follow = !was_shown || text_at_end(&ivars.live_text);
        if ivars.live_text.string().to_string() != text.plain() {
            if let Some(storage) = unsafe { ivars.live_text.textStorage() } {
                storage.setAttributedString(text.text());
            }
            if follow {
                let end = NSRange::new(text.text().length(), 0);
                ivars.live_text.scrollRangeToVisible(end);
            }
        }
    }

    fn notes_view(&self, meeting: &Meeting, state: &State) -> (Rich, bool) {
        let connection = self.ivars().connection.borrow();
        let host = connection.as_ref().map_or("your server", Connection::host);
        let problem = self.ivars().problem.borrow();
        // A server too old to send back the typed notes, or one that hasn't written them up yet, shows them as typed.
        let typed = TypedNotes::load(&meeting.folder).filter(|typed| !typed.is_blank());
        let mut text = match state {
            State::Ready(remote) => {
                let mut notes = rich::notes(remote);
                if remote.notes.is_none()
                    && let Some(typed) = &typed
                {
                    notes.typed_notes(&typed.text);
                }
                return (notes, true);
            }
            State::Live(_) => rich::message(&["This meeting is still being recorded."]),
            State::NotTranscribed => rich::message(&[
                "This recording wasn’t transcribed, so there’s nothing to write notes from.",
                "Its audio is in the folder that Show in Finder opens.",
            ]),
            State::Local => rich::message(&[
                "Notes are written by your Goldcrest server.",
                "Connect to it with the button at the bottom left, and this meeting will be uploaded \
                 automatically. The transcript from this Mac is in the Transcript tab.",
            ]),
            State::Waiting => match problem.as_deref() {
                Some(problem) => rich::message(&[
                    &format!("Waiting to upload to {host}."),
                    &format!("The last try didn’t work: {problem} It will try again shortly."),
                ]),
                None => rich::message(&[&format!("Waiting to upload to {host}.")]),
            },
            State::Uploading => rich::message(&[
                &format!("Uploading the recording to {host}…"),
                "The notes will appear here when the server has written them.",
            ]),
            State::Processing(remote) => rich::message(&[
                &match remote.status.as_str() {
                    "transcribing" => format!("{host} is transcribing the audio."),
                    "summarizing" => format!("{host} is writing the notes."),
                    _ => format!("Waiting for {host} to start on this meeting."),
                },
                "They usually appear here within a minute or two.",
            ]),
            State::Problem(error) => rich::message(&[
                "This meeting didn’t sync with the server.",
                error,
                "Press Try Again to upload it again.",
            ]),
            State::Failed(remote, error) => {
                let reason = remote
                    .failure_message
                    .as_deref()
                    .unwrap_or("It didn’t say why.");
                let mut paragraphs = vec![
                    "The server couldn’t write notes for this meeting.",
                    reason,
                    "Fix the problem on the server, then press Try Again.",
                ];
                let retry =
                    error.map(|error| format!("The last retry didn’t work either: {error}"));
                paragraphs.extend(retry.as_deref());
                rich::message(&paragraphs)
            }
        };
        if let Some(typed) = &typed {
            text.typed_notes(&typed.text);
        }
        (text, false)
    }

    fn state<'a>(&self, meeting: &'a Meeting) -> State<'a> {
        let ivars = self.ivars();
        if let Some(live) = ivars.live.borrow().as_ref()
            && live.folder.as_ref() == Some(&meeting.folder)
        {
            return State::Live(live.stage);
        }
        if ivars.uploading.borrow().as_ref() == Some(&meeting.folder) {
            return State::Uploading;
        }
        match &meeting.notes {
            Some(notes) => match (&notes.recording, notes.error.as_deref()) {
                (Some(remote), error) if remote.status == "failed" => State::Failed(remote, error),
                (_, Some(error)) => State::Problem(error),
                (Some(remote), None) if remote.processing() => State::Processing(remote),
                (Some(remote), None) => State::Ready(remote),
                (None, None) => State::Waiting,
            },
            None if !meeting.finished() => State::NotTranscribed,
            None if ivars.connection.borrow().is_some() => State::Waiting,
            None if meeting.has_transcript() => State::Local,
            None => State::NotTranscribed,
        }
    }

    fn meeting_title(&self, meeting: &Meeting, state: &State) -> String {
        match state {
            State::Ready(remote) | State::Processing(remote) | State::Failed(remote, _)
                if remote.title != UNTITLED =>
            {
                remote.title.clone()
            }
            _ => match &meeting.calendar {
                Some(calendar) => calendar.title.clone(),
                None if meeting.source == "Meeting" => "Meeting".into(),
                None => format!("{} meeting", meeting.source),
            },
        }
    }

    fn meeting_row(&self, meeting: &Meeting, width: f64) -> Retained<NSView> {
        let mtm = self.mtm();
        let state = self.state(meeting);
        let cell = NSTableCellView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, width, ROW_HEIGHT));
        let wide = NSAutoresizingMaskOptions::ViewWidthSizable;
        let title = label(
            &cell,
            &self.meeting_title(meeting, &state),
            rect(6.0, 23.0, width - 12.0, 17.0),
            13.0,
            wide,
            mtm,
        );
        title.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, unsafe {
            NSFontWeightMedium
        })));
        let date = NSDate::dateWithTimeIntervalSince1970(meeting.started);
        let subtitle = label(
            &cell,
            &format!(
                "{}  ·  {}",
                self.ivars().row_dates.stringFromDate(&date),
                status_text(&state)
            ),
            rect(6.0, 6.0, width - 12.0, 16.0),
            11.5,
            wide,
            mtm,
        );
        let color = match state {
            State::Problem(_) | State::Failed(..) | State::Live(_) => NSColor::systemRedColor(),
            _ => NSColor::secondaryLabelColor(),
        };
        subtitle.setTextColor(Some(&color));
        unsafe { cell.setTextField(Some(&title)) };
        Retained::into_super(cell)
    }

    fn sheet_message(&self, message: &str, error: bool) {
        let label = &self.ivars().sheet.message;
        label.setStringValue(&NSString::from_str(message));
        let color = if error {
            NSColor::systemRedColor()
        } else {
            NSColor::secondaryLabelColor()
        };
        label.setTextColor(Some(&color));
    }

    fn close_sheet(&self) {
        let ivars = self.ivars();
        if ivars.sheet.panel.isVisible() {
            ivars.window.endSheet(&ivars.sheet.panel);
            ivars.sheet.panel.orderOut(None);
        }
    }

    /// Keeps the meetings list at a third of the window and the meeting at the other two.
    fn layout_columns(&self) {
        let ivars = self.ivars();
        let Some(content) = ivars.window.contentView() else {
            return;
        };
        let size = content.bounds().size;
        let left = (size.width / 3.0).round();
        ivars.sidebar.setFrame(rect(0.0, 0.0, left, size.height));
        ivars.divider.setFrame(rect(left, 0.0, 1.0, size.height));
        ivars
            .page
            .setFrame(rect(left + 1.0, 0.0, size.width - left - 1.0, size.height));
    }

    fn can_close(&self) -> bool {
        if self.ivars().live.borrow().is_none() {
            return true;
        }
        objc2_app_kit::NSBeep();
        false
    }
}

/// Whether the reader is looking at the last lines of a text view.
fn text_at_end(text: &NSTextView) -> bool {
    let visible = text.visibleRect();
    visible.origin.y + visible.size.height >= text.frame().size.height - 24.0
}

fn live_transcript(preview: &LivePreview, calendar: Option<&calendar::Details>) -> Rich {
    if let Some(error) = &preview.error {
        return rich::message(&[
            "Live transcription stopped. The recording will continue.",
            error,
        ]);
    }
    if preview.segments.is_empty() {
        return rich::message(&["Listening for speech. The transcript updates every few seconds."]);
    }
    rich::live_transcript(&preview.segments, calendar)
}

fn calendar_event_at(
    events: Vec<calendar::Event>,
    picker_index: NSInteger,
) -> Option<calendar::Event> {
    let index = usize::try_from(picker_index.checked_sub(2)?).ok()?;
    events.into_iter().nth(index)
}

fn status_text(state: &State) -> &'static str {
    match state {
        State::Live(Stage::Transcribing) => "Transcribing…",
        State::Live(_) => "Recording",
        State::NotTranscribed => "No transcript",
        State::Local => "On this Mac",
        State::Waiting => "Waiting to upload",
        State::Uploading => "Uploading…",
        State::Problem(_) => "Didn’t sync",
        State::Processing(remote) => match remote.status.as_str() {
            "transcribing" => "Server is transcribing…",
            "summarizing" => "Writing notes…",
            _ => "Queued on server…",
        },
        State::Ready(_) => "Notes ready",
        State::Failed(..) => "Notes failed",
    }
}

fn transcript_view(meeting: &Meeting, state: &State) -> (Rich, bool) {
    if let State::Ready(remote) = state
        && !remote.transcript.is_empty()
    {
        return (rich::server_transcript(&remote.transcript), true);
    }
    match meeting.transcript() {
        Some(text) if !text.trim().is_empty() => (rich::local_transcript(&text), true),
        Some(_) => (
            rich::message(&["No speech was detected in this recording."]),
            false,
        ),
        None if matches!(state, State::Live(_)) => (
            rich::message(&["The transcript will appear here when the recording is transcribed."]),
            false,
        ),
        None if matches!(
            state,
            State::Waiting | State::Uploading | State::Processing(_) | State::Problem(_)
        ) =>
        {
            (
                rich::message(&[
                    "Your server transcribes this meeting. The transcript will appear \
                     here with the notes.",
                ]),
                false,
            )
        }
        None => (
            rich::message(&[
                "This recording has no transcript.",
                "Its audio is in the folder that Show in Finder opens.",
            ]),
            false,
        ),
    }
}

fn length(seconds: u64) -> String {
    match seconds / 60 {
        0 => "Under a minute".into(),
        minutes @ 1..60 => format!("{minutes} min"),
        minutes => format!("{} hr {} min", minutes / 60, minutes % 60),
    }
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("AppKit requires the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    install_menu(&app, mtm);

    let (width, height) = (1040.0, 680.0);
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            rect(0.0, 0.0, width, height),
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setTitle(&NSString::from_str("Goldcrest"));
    window.setMinSize(NSSize::new(820.0, 520.0));
    unsafe { window.setReleasedWhenClosed(false) };
    let content = window
        .contentView()
        .expect("AppKit provides a content view");

    let top = NSAutoresizingMaskOptions::ViewMinYMargin;
    let bottom = NSAutoresizingMaskOptions::ViewMaxYMargin;
    let wide = NSAutoresizingMaskOptions::ViewWidthSizable;
    let tall = NSAutoresizingMaskOptions::ViewHeightSizable;
    let right = NSAutoresizingMaskOptions::ViewMinXMargin;
    let centered = NSAutoresizingMaskOptions::ViewMinXMargin
        | NSAutoresizingMaskOptions::ViewMaxXMargin
        | NSAutoresizingMaskOptions::ViewMinYMargin
        | NSAutoresizingMaskOptions::ViewMaxYMargin;

    // The meetings list: a third of the window.
    let left = (width / 3.0_f64).round();
    let sidebar = NSVisualEffectView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, left, height));
    sidebar.setMaterial(NSVisualEffectMaterial::Sidebar);
    sidebar.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    sidebar.setState(NSVisualEffectState::FollowsWindowActiveState);
    content.addSubview(&sidebar);
    let record = button(
        &sidebar,
        "Start Recording",
        rect(14.0, height - 58.0, left - 28.0, 40.0),
        top | wide,
        mtm,
    );
    record.setControlSize(NSControlSize::Large);
    let calendar_button = button(
        &sidebar,
        "Calendar…",
        rect(14.0, height - 89.0, left - 28.0, 28.0),
        top | wide,
        mtm,
    );
    let live_transcript = unsafe {
        NSButton::checkboxWithTitle_target_action(
            &NSString::from_str("Live transcript"),
            None,
            None,
            mtm,
        )
    };
    live_transcript.setFrame(rect(18.0, height - 116.0, left - 36.0, 24.0));
    live_transcript.setAutoresizingMask(top | wide);
    let key = NSString::from_str(LIVE_TRANSCRIPT_PREFERENCE);
    let preferences = NSUserDefaults::standardUserDefaults();
    let enabled = preferences.objectForKey(&key).is_none() || preferences.boolForKey(&key);
    live_transcript.setState(if enabled {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    sidebar.addSubview(&live_transcript);
    let status = wrapping(
        &sidebar,
        "",
        rect(18.0, height - 159.0, left - 36.0, 40.0),
        12.0,
        top | wide,
        mtm,
    );
    status.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let heading = label(
        &sidebar,
        "Meetings",
        rect(18.0, height - 181.0, left - 36.0, 16.0),
        11.0,
        top | wide,
        mtm,
    );
    heading.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, unsafe {
        NSFontWeightSemibold
    })));
    heading.setTextColor(Some(&NSColor::secondaryLabelColor()));

    let list = NSScrollView::initWithFrame(mtm.alloc(), rect(0.0, 46.0, left, height - 233.0));
    list.setAutoresizingMask(wide | tall);
    list.setHasVerticalScroller(true);
    list.setAutohidesScrollers(true);
    list.setDrawsBackground(false);
    let table =
        NSTableView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, list.contentSize()));
    let column = NSTableColumn::initWithIdentifier(mtm.alloc(), &NSString::from_str("meeting"));
    column.setWidth(list.contentSize().width);
    column.setResizingMask(NSTableColumnResizingOptions::AutoresizingMask);
    table.addTableColumn(&column);
    table.setHeaderView(None);
    table.setStyle(NSTableViewStyle::SourceList);
    table.setRowSizeStyle(NSTableViewRowSizeStyle::Custom);
    table.setRowHeight(ROW_HEIGHT);
    table.setColumnAutoresizingStyle(
        NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle,
    );
    table.setBackgroundColor(&NSColor::clearColor());
    list.setDocumentView(Some(&table));
    table.sizeLastColumnToFit();
    sidebar.addSubview(&list);

    let footer = NSBox::initWithFrame(mtm.alloc(), rect(0.0, 45.0, left, 1.0));
    footer.setBoxType(NSBoxType::Separator);
    footer.setAutoresizingMask(bottom | wide);
    sidebar.addSubview(&footer);
    let server_label = label(
        &sidebar,
        "",
        rect(18.0, 15.0, left - 130.0, 16.0),
        11.5,
        bottom | wide,
        mtm,
    );
    let server_button = button(
        &sidebar,
        "Connect…",
        rect(left - 106.0, 9.0, 92.0, 28.0),
        bottom | right,
        mtm,
    );
    server_button.setControlSize(NSControlSize::Small);

    let divider = NSBox::initWithFrame(mtm.alloc(), rect(left, 0.0, 1.0, height));
    divider.setBoxType(NSBoxType::Separator);
    content.addSubview(&divider);

    // The selected meeting, or the welcome and recording screen: the other two thirds.
    let page_width = width - left - 1.0;
    let page = NSView::initWithFrame(mtm.alloc(), rect(left + 1.0, 0.0, page_width, height));
    content.addSubview(&page);

    let welcome = NSView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, page_width, height));
    welcome.setAutoresizingMask(wide | tall);
    page.addSubview(&welcome);
    let (box_width, box_height) = (460.0, 280.0);
    let center = NSView::initWithFrame(
        mtm.alloc(),
        rect(
            ((page_width - box_width) / 2.0).round(),
            ((height - box_height) / 2.0 + 20.0).round(),
            box_width,
            box_height,
        ),
    );
    center.setAutoresizingMask(centered);
    welcome.addSubview(&center);
    let welcome_title = label(
        &center,
        "",
        rect(0.0, 224.0, box_width, 36.0),
        28.0,
        NSAutoresizingMaskOptions::empty(),
        mtm,
    );
    welcome_title.setFont(Some(&NSFont::systemFontOfSize_weight(28.0, unsafe {
        NSFontWeightSemibold
    })));
    welcome_title.setAlignment(NSTextAlignment::Center);
    let welcome_text = wrapping(
        &center,
        "",
        rect(10.0, 120.0, box_width - 20.0, 92.0),
        14.0,
        NSAutoresizingMaskOptions::empty(),
        mtm,
    );
    welcome_text.setTextColor(Some(&NSColor::secondaryLabelColor()));
    welcome_text.setAlignment(NSTextAlignment::Center);
    let welcome_record = button(
        &center,
        "Start Recording",
        rect((box_width - 240.0) / 2.0, 54.0, 240.0, 44.0),
        NSAutoresizingMaskOptions::empty(),
        mtm,
    );
    welcome_record.setControlSize(NSControlSize::Large);
    let welcome_connect = button(
        &center,
        "Connect to your server…",
        rect((box_width - 240.0) / 2.0, 14.0, 240.0, 24.0),
        NSAutoresizingMaskOptions::empty(),
        mtm,
    );
    welcome_connect.setBordered(false);
    welcome_connect.setContentTintColor(Some(&NSColor::linkColor()));

    let notepad = NSView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, page_width, height));
    notepad.setAutoresizingMask(wide | tall);
    notepad.setHidden(true);
    page.addSubview(&notepad);
    let notepad_title = label(
        &notepad,
        "",
        rect(32.0, height - 60.0, page_width - 360.0, 30.0),
        22.0,
        top | wide,
        mtm,
    );
    notepad_title.setFont(Some(&NSFont::systemFontOfSize_weight(22.0, unsafe {
        NSFontWeightSemibold
    })));
    let notepad_hint = label(
        &notepad,
        "",
        rect(32.0, height - 84.0, page_width - 64.0, 18.0),
        12.0,
        top | wide,
        mtm,
    );
    notepad_hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let template_label = label(
        &notepad,
        "Template",
        rect(page_width - 320.0, height - 53.0, 64.0, 18.0),
        12.0,
        top | right,
        mtm,
    );
    template_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    template_label.setAlignment(NSTextAlignment::Right);
    let template_picker = NSPopUpButton::initWithFrame_pullsDown(
        mtm.alloc(),
        rect(page_width - 250.0, height - 58.0, 220.0, 26.0),
        false,
    );
    template_picker.setAutoresizingMask(top | right);
    template_picker.setHidden(true);
    template_label.setHidden(true);
    notepad.addSubview(&template_picker);
    let notepad_text = text_view(
        &notepad,
        rect(16.0, 0.0, page_width - 16.0, height - NOTEPAD_TOP),
        mtm,
    );
    notepad_text.setEditable(true);
    notepad_text.setRichText(false);
    notepad_text.setAllowsUndo(true);
    notepad_text.setFont(Some(&NSFont::systemFontOfSize(15.0)));
    // The live transcript's pane, under the notepad while a recording with a live transcript goes. It keeps its height
    // as the window grows, and the notepad takes the rest.
    let live_label = label(
        &notepad,
        "Live transcript",
        rect(32.0, LIVE_PANE_HEIGHT - 22.0, page_width - 64.0, 16.0),
        11.0,
        bottom | wide,
        mtm,
    );
    live_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    live_label.setHidden(true);
    let live_text = text_view(
        &notepad,
        rect(16.0, 0.0, page_width - 16.0, LIVE_PANE_HEIGHT - 26.0),
        mtm,
    );
    if let Some(scroll) = live_text.enclosingScrollView() {
        scroll.setAutoresizingMask(bottom | wide);
        scroll.setHidden(true);
    }

    let detail = NSView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, page_width, height));
    detail.setAutoresizingMask(wide | tall);
    page.addSubview(&detail);
    let copy = button(
        &detail,
        "Copy",
        rect(page_width - 98.0, height - 58.0, 70.0, 32.0),
        top | right,
        mtm,
    );
    let reveal = button(
        &detail,
        "Show in Finder",
        rect(page_width - 222.0, height - 58.0, 118.0, 32.0),
        top | right,
        mtm,
    );
    let retry = button(
        &detail,
        "Try Again",
        rect(page_width - 324.0, height - 58.0, 96.0, 32.0),
        top | right,
        mtm,
    );
    let title = label(
        &detail,
        "",
        rect(32.0, height - 60.0, page_width - 370.0, 30.0),
        22.0,
        top | wide,
        mtm,
    );
    title.setFont(Some(&NSFont::systemFontOfSize_weight(22.0, unsafe {
        NSFontWeightSemibold
    })));
    let details = label(
        &detail,
        "",
        rect(32.0, height - 84.0, page_width - 64.0, 18.0),
        12.0,
        top | wide,
        mtm,
    );
    details.setTextColor(Some(&NSColor::secondaryLabelColor()));
    let tabs = unsafe {
        NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
            &NSArray::from_retained_slice(&[
                NSString::from_str("Notes"),
                NSString::from_str("Transcript"),
            ]),
            NSSegmentSwitchTracking::SelectOne,
            None,
            None,
            mtm,
        )
    };
    tabs.setFrame(rect(32.0, height - 122.0, 200.0, 24.0));
    tabs.setAutoresizingMask(top);
    tabs.setSelectedSegment(NOTES_TAB);
    detail.addSubview(&tabs);

    let text = text_view(
        &detail,
        rect(16.0, 0.0, page_width - 16.0, height - 134.0),
        mtm,
    );

    let sheet = connect_sheet(mtm);

    let row_dates = NSDateFormatter::new();
    row_dates.setDateStyle(NSDateFormatterStyle::MediumStyle);
    row_dates.setTimeStyle(NSDateFormatterStyle::ShortStyle);
    row_dates.setDoesRelativeDateFormatting(true);
    let title_dates = NSDateFormatter::new();
    title_dates.setDateStyle(NSDateFormatterStyle::LongStyle);
    title_dates.setTimeStyle(NSDateFormatterStyle::ShortStyle);
    title_dates.setDoesRelativeDateFormatting(true);

    let managed = managed::server();
    let mut connection = Connection::load();
    // A company that moves its Macs to another server signs them out of the old one.
    if let (Some(managed), Some(current)) = (managed.as_ref(), connection.as_ref())
        && managed.locked
        && current.url != managed.url
    {
        Connection::forget();
        connection = None;
    }
    let first_sign_in = connection.is_none() && managed.is_some();

    let (send_update, updates) = mpsc::channel();
    let sync = server::start(send_update);

    let controller: Retained<Controller> = unsafe {
        msg_send![
            super(mtm.alloc::<Controller>().set_ivars(WindowState {
                window: window.clone(),
                sidebar,
                divider,
                page,
                record,
                live_transcript,
                calendar_button,
                calendar: calendar::Calendar::new(),
                calendar_selection: RefCell::default(),
                calendar_permission: RefCell::default(),
                brief_request: RefCell::default(),
                showing_live: Cell::default(),
                status,
                table,
                server_label,
                server_button,
                welcome,
                welcome_title,
                welcome_text,
                welcome_record,
                welcome_connect,
                notepad,
                notepad_title,
                notepad_hint,
                notepad_text,
                live_label,
                live_text,
                typed: RefCell::new(TypedNotes::default()),
                template_label,
                template_picker,
                template_keys: RefCell::new(Vec::new()),
                picked_template: RefCell::new(None),
                detail,
                title,
                details,
                tabs,
                retry,
                copy,
                reveal,
                text,
                sheet,
                managed,
                signing_in: RefCell::new(false),
                row_dates,
                title_dates,
                meetings: RefCell::new(Vec::new()),
                live: RefCell::new(None),
                uploading: RefCell::new(None),
                connection: RefCell::new(connection),
                problem: RefCell::new(None),
                session: RefCell::new(Session::default()),
                sync,
                updates,
            })),
            init
        ]
    };
    let ivars = controller.ivars();
    let target: &AnyObject = &controller;
    for (control, action) in [
        (&*ivars.record, sel!(toggleRecording:)),
        (&ivars.live_transcript, sel!(saveLiveTranscriptPreference:)),
        (&ivars.calendar_button, sel!(showCalendar:)),
        (&ivars.welcome_record, sel!(toggleRecording:)),
        (&ivars.welcome_connect, sel!(showConnect:)),
        (&ivars.server_button, sel!(showConnect:)),
        (&ivars.copy, sel!(copyText:)),
        (&ivars.reveal, sel!(revealMeeting:)),
        (&ivars.retry, sel!(retryMeeting:)),
        (&ivars.template_picker, sel!(chooseTemplate:)),
        (&ivars.sheet.connect, sel!(connect:)),
        (&ivars.sheet.disconnect, sel!(disconnect:)),
    ] {
        unsafe {
            control.setTarget(Some(target));
            control.setAction(Some(action));
        }
    }
    if let Some(cancel) = ivars
        .sheet
        .panel
        .contentView()
        .and_then(|view| view.subviews().iter().find(|view| view.tag() == CANCEL_TAG))
        && let Ok(cancel) = cancel.downcast::<NSButton>()
    {
        unsafe {
            cancel.setTarget(Some(target));
            cancel.setAction(Some(sel!(cancelConnect:)));
        }
    }
    unsafe {
        ivars.tabs.setTarget(Some(target));
        ivars.tabs.setAction(Some(sel!(switchTab:)));
        ivars
            .table
            .setDataSource(Some(ProtocolObject::from_ref(&*controller)));
        ivars
            .table
            .setDelegate(Some(ProtocolObject::from_ref(&*controller)));
        ivars
            .notepad_text
            .setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    }
    controller.refresh_controls();
    controller.refresh_footer();
    controller.reload(Selection::First);
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    window.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    let timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            0.2,
            &controller,
            sel!(tick:),
            None,
            true,
        )
    };
    window.center();
    window.makeKeyAndOrderFront(None);
    window.makeFirstResponder(Some(&ivars.table));
    // On a Mac its organization set up, the first launch goes straight to signing in.
    if first_sign_in {
        controller.open_sheet();
    }
    app.activate();
    app.run();
    timer.invalidate();
}

const CANCEL_TAG: NSInteger = 1;

fn connect_sheet(mtm: MainThreadMarker) -> Sheet {
    let (width, height) = (460.0, 320.0);
    let panel = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            rect(0.0, 0.0, width, height),
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { panel.setReleasedWhenClosed(false) };
    let view = panel.contentView().expect("AppKit provides a content view");
    let none = NSAutoresizingMaskOptions::empty();
    let heading = label(
        &view,
        "Connect to your server",
        rect(24.0, 274.0, 412.0, 24.0),
        17.0,
        none,
        mtm,
    );
    heading.setFont(Some(&NSFont::systemFontOfSize_weight(17.0, unsafe {
        NSFontWeightSemibold
    })));
    let help = wrapping(&view, "", rect(24.0, 220.0, 412.0, 48.0), 12.5, none, mtm);
    help.setTextColor(Some(&NSColor::secondaryLabelColor()));
    for (text, y) in [("Server address", 192.0), ("API token (optional)", 132.0)] {
        let field_label = label(&view, text, rect(24.0, y, 412.0, 16.0), 12.0, none, mtm);
        field_label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, unsafe {
            NSFontWeightMedium
        })));
    }
    let address = NSTextField::initWithFrame(mtm.alloc(), rect(24.0, 164.0, 412.0, 24.0));
    address.setPlaceholderString(Some(&NSString::from_str("https://notes.example.com")));
    view.addSubview(&address);
    let token = NSSecureTextField::initWithFrame(mtm.alloc(), rect(24.0, 104.0, 412.0, 24.0));
    token.setPlaceholderString(Some(&NSString::from_str("goldcrest_…")));
    view.addSubview(&token);
    let message = wrapping(&view, "", rect(24.0, 58.0, 412.0, 36.0), 12.0, none, mtm);
    let connect = button(&view, "Sign In", rect(344.0, 14.0, 96.0, 32.0), none, mtm);
    connect.setKeyEquivalent(&NSString::from_str("\r"));
    let cancel = button(&view, "Cancel", rect(244.0, 14.0, 96.0, 32.0), none, mtm);
    cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    cancel.setTag(CANCEL_TAG);
    let disconnect = button(
        &view,
        "Disconnect",
        rect(20.0, 14.0, 110.0, 32.0),
        none,
        mtm,
    );
    Sheet {
        panel,
        help,
        address,
        token,
        message,
        connect,
        disconnect,
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

fn label(
    content: &NSView,
    title: &str,
    frame: NSRect,
    size: f64,
    mask: NSAutoresizingMaskOptions,
    mtm: MainThreadMarker,
) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize(size)));
    label.setFrame(frame);
    label.setAutoresizingMask(mask);
    label.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
    content.addSubview(&label);
    label
}

fn wrapping(
    content: &NSView,
    title: &str,
    frame: NSRect,
    size: f64,
    mask: NSAutoresizingMaskOptions,
    mtm: MainThreadMarker,
) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(title), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize(size)));
    label.setFrame(frame);
    label.setAutoresizingMask(mask);
    content.addSubview(&label);
    label
}

/// A scrolling, selectable text view that fills `frame` and grows with its container, read-only until made editable.
fn text_view(content: &NSView, frame: NSRect, mtm: MainThreadMarker) -> Retained<NSTextView> {
    let scroll = NSScrollView::initWithFrame(mtm.alloc(), frame);
    scroll.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setBorderType(NSBorderType::NoBorder);
    scroll.setDrawsBackground(false);
    let text = NSTextView::initWithFrame(
        mtm.alloc(),
        NSRect::new(NSPoint::ZERO, scroll.contentSize()),
    );
    text.setEditable(false);
    text.setSelectable(true);
    text.setDrawsBackground(false);
    text.setTextContainerInset(NSSize::new(14.0, 12.0));
    text.setMinSize(NSSize::new(0.0, 0.0));
    text.setMaxSize(NSSize::new(f64::MAX, f64::MAX));
    text.setVerticallyResizable(true);
    text.setHorizontallyResizable(false);
    text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
    if let Some(container) = unsafe { text.textContainer() } {
        container.setWidthTracksTextView(true);
    }
    scroll.setDocumentView(Some(&text));
    content.addSubview(&scroll);
    text
}

fn button(
    content: &NSView,
    title: &str,
    frame: NSRect,
    mask: NSAutoresizingMaskOptions,
    mtm: MainThreadMarker,
) -> Retained<NSButton> {
    let button = NSButton::initWithFrame(mtm.alloc(), frame);
    button.setTitle(&NSString::from_str(title));
    button.setBezelStyle(NSBezelStyle::Push);
    button.setAutoresizingMask(mask);
    content.addSubview(&button);
    button
}

fn install_menu(app: &NSApplication, mtm: MainThreadMarker) {
    let bar = NSMenu::new(mtm);
    for (title, actions) in [
        (
            "Goldcrest",
            &[
                ("About Goldcrest", sel!(showAbout:), ""),
                ("Connect to Server…", sel!(showConnect:), ","),
                ("Quit Goldcrest", sel!(terminate:), "q"),
            ][..],
        ),
        (
            "File",
            &[
                ("Start or Stop Recording", sel!(toggleRecording:), "r"),
                ("Close Window", sel!(performClose:), "w"),
            ],
        ),
        (
            "Edit",
            &[
                ("Undo", sel!(undo:), "z"),
                ("Redo", sel!(redo:), "Z"),
                ("Cut", sel!(cut:), "x"),
                ("Copy", sel!(copy:), "c"),
                ("Paste", sel!(paste:), "v"),
                ("Select All", sel!(selectAll:), "a"),
            ],
        ),
    ] {
        let item = NSMenuItem::new(mtm);
        let menu = NSMenu::new(mtm);
        menu.setTitle(&NSString::from_str(title));
        for &(name, action, key) in actions {
            menu.addItem(&menu_item(name, action, key, mtm));
        }
        item.setSubmenu(Some(&menu));
        bar.addItem(&item);
    }
    app.setMainMenu(Some(&bar));
}

/// An item in a pop-up button's menu, which sends the button's own action.
fn picker_item(name: &str, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str(name),
            None,
            &NSString::from_str(""),
        )
    }
}

fn menu_item(name: &str, action: Sel, key: &str, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str(name),
            Some(action),
            &NSString::from_str(key),
        )
    }
}
