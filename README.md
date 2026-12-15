# Goldcrest

Goldcrest is a native macOS app written in Rust. It records meetings in any app, with no bot joining the call: the
Mac's audio and your microphone, as separate tracks. You type notes while it records, and your self-hosted
[goldcrest](https://github.com/soosc/goldcrest) server writes them up. The app can also transcribe on your Mac with
the bundled multilingual Whisper model, with or without a server.

## Download

The [releases page](https://github.com/soosc/goldcrest-desktop/releases) has the stable releases and a **nightly**
build of the latest commit on `master`. They need macOS 15 or later on Apple silicon. The builds aren't notarized yet,
so macOS blocks the app the first time you open it: go to System Settings → Privacy & Security and click
**Open Anyway**. They're ad-hoc signed too, so macOS asks for Screen Recording and Microphone access again after an
update.

## Build

Use macOS 15 or later, the Xcode Command Line Tools, stable Rust, and CMake.

```sh
./script/build-app
open 'dist/Goldcrest.app'
```

The first build downloads the approximately 60 MB model and checks its SHA-256 before packaging it. The script ad-hoc signs the app for local use.

Run `./script/build-app --package` to also write a versioned DMG, ZIP and `SHA256SUMS` to `dist/`. The app version
comes from `Cargo.toml`. Set `GOLDCREST_BUILD_NUMBER` to supply a build number (local builds default to `0`) and
`GOLDCREST_CHANNEL=nightly` to label a nightly build in **Goldcrest → About Goldcrest**.

An ad-hoc signature changes with every build, so macOS treats each build as a new app and asks for Screen Recording
and Microphone access again. To keep those grants, sign with a certificate instead:

```sh
security find-identity -v -p codesigning    # lists the certificates you can sign with
GOLDCREST_SIGN_IDENTITY='Apple Development' ./script/build-app
```

A free Apple Development certificate comes from Xcode → Settings → Accounts → Manage Certificates. If
`find-identity` lists it under "Matching identities" but not as valid, add Apple's
[WWDR G3 intermediate](https://www.apple.com/certificateauthority/AppleWWDRCAG3.cer) to your login keychain. Export
`GOLDCREST_SIGN_IDENTITY` in your shell profile to use it for every build. After switching from ad-hoc signing,
clear the old grants once with `tccutil reset ScreenCapture org.goldcrest.app` and
`tccutil reset Microphone org.goldcrest.app`.

## Tests and checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --open    # the tests with a coverage report in your browser
```

`.cargo/config.toml` gives every cargo command the deployment target and Whisper settings `script/build-app` uses.
Coverage needs `cargo install cargo-llvm-cov` (or `brew install cargo-llvm-cov`) and
`rustup component add llvm-tools`. GitHub Actions runs all four for every pull request and every push to `master`, puts
the coverage totals on the run's summary page and keeps the HTML report as an artifact.

Dependabot opens weekly PRs for the crates and the workflow's actions (`.github/dependabot.yml`), and security fixes as
soon as there's an advisory.

## Releases

`.github/workflows/release.yml` publishes a build once CI has passed on its commit. Each push to `master` replaces the
`nightly` pre-release, and a `v*` tag makes a stable release. The build number is the workflow's run number. A pull
request that changes the packaging builds it without publishing.

To cut a stable release:

1. Run `script/release 0.2.0`. It opens a pull request that sets the version in `Cargo.toml` and `Cargo.lock`.
2. Merge the pull request, then run `script/release 0.2.0` again. It tags the commit that set the version, and the
   workflow publishes the release.

The script needs the [GitHub CLI](https://cli.github.com), signed in. It leaves your checkout and branch alone.

## Record a meeting

1. Join a meeting in any app, such as Zoom, Teams, Google Meet in a browser, Webex or FaceTime, and let the
   participants know you plan to record it.
2. Click **Start Recording**. The first time, grant **Microphone** and **Screen & System Audio Recording** access when
   macOS asks, and reopen the app if it says so.
3. Type notes while it records, in any shorthand. If your server has templates, pick the one that fits the meeting,
   such as a standup or a customer call, from the menu beside the notes. Each line remembers when you started it, so
   your server knows which part of the conversation it's about.
4. Click **Stop Recording**. With a server connected, the meeting uploads and its notes appear in the **Notes** tab
   when the server has written them. Without one, the transcript appears when your Mac has transcribed it. Use
   **Copy** or **Show in Finder** to take either elsewhere.

Audio tracks, transcripts and your typed notes (`typed_notes.json`) are stored under
`~/Library/Application Support/Goldcrest/Recordings`. The app labels your microphone **You** and everyone else on the call, together, as **Others**. Headphones stop the call's
sound from bleeding back into the microphone.

Keep **Live transcript** selected to read speech as your Mac transcribes it, in a pane under the notepad. The preview
updates in roughly eight-second chunks and shows up to 500 recent segments. Goldcrest processes the full recording
after you stop, according to your server's transcription settings.

Goldcrest records everything the Mac plays apart from its own sounds, so any meeting app works, including one in a
browser. It names a recording after the meeting app it finds running (Zoom, Webex, FaceTime, Teams, or a Google Meet
or Teams browser window) until a Calendar event or your server gives it a title. Other sounds your Mac plays while it
records, such as notifications or music, are recorded too.

## Match recordings to Calendar

Goldcrest reads meetings from two places:

- **The Mac's calendars.** Click **Calendar…** and grant access to use the calendars in the Calendar app.
- **Google Calendar, through your server.** If your server has Google Calendar turned on, connect it on the server's
  **Calendar** page. The app then reads your Google events from the server every few minutes, so Google Workspace
  meetings match even when the Calendar app doesn't have that account. You can skip the Mac's Calendar access.

A meeting in both shows once. When you start recording, Goldcrest matches a single in-progress event with guests.
You can also use **Calendar…** to select an event from the next 24 hours or skip calendar matching for the next
recording. Recording always starts when you press the record button.

Goldcrest saves the matched title and available attendee display names with the recording and includes them
when uploading to your server. Calendar can label the microphone with your name, marked “(you)”. If exactly one other person
was invited, Goldcrest can label the shared call audio with that name and mark it “(invited)”.

Choose a Calendar event and click **Show Brief** to see the agenda, attendees and links to related meetings.
When connected, Goldcrest sends the event title and guest display names to your server to look up your own
recent meetings and their open action items. The agenda is shown from the event itself. The Google events the app
last read are kept in `google_events.json` beside the recordings, readable only by you, and deleted when you
disconnect.

## Connect to your server

Your self-hosted [goldcrest](https://github.com/soosc/goldcrest) server writes the notes. Click **Connect…** at the
bottom left, enter the server's address and click **Sign In**. Your browser opens the server's approval page: check that
it shows the code the app shows, and approve. The app collects its API token and connects. You can paste an API token
from the server's API Tokens page instead.

Your typed notes go up with the meeting. The server writes the notes around them: your lines in your words, filled in
from the transcript. In the Notes tab your own words are in full color and what the server added is lighter.

Before each upload the app reads the server's settings, which an admin sets on its Settings page:

- **The server transcribes**: the app uploads the audio when the meeting ends and doesn't transcribe it on the Mac.
- **Macs transcribe**: the app transcribes with Whisper and uploads the transcript, with the audio only if the server
  takes it.

With no server connected, the app transcribes on the Mac.

### Deploying to your organization's Macs

Set the server address with a configuration profile from your device management (MDM) tool, for the preference domain
`org.goldcrest.app`:

| Key | Type | Value |
| --- | --- | --- |
| `ServerURL` | String | The server's address, like `https://notes.example.com` |

On first launch the app opens the sign-in with that address filled in and locked, so each person only approves their
Mac in the browser. No tokens or passwords go in the profile. If the profile later names another server, the app signs
out of the old one. To try it without a profile, run `defaults write org.goldcrest.app ServerURL https://notes.example.com`,
which fills in the address but doesn't lock it.

## Contributing and security

[CONTRIBUTING.md](CONTRIBUTING.md) explains how to send a change. To report a vulnerability, follow
[SECURITY.md](SECURITY.md) instead of opening an issue. The self-hosted server that writes the notes is
[goldcrest](https://github.com/soosc/goldcrest).

## License

Goldcrest's desktop app is licensed under the [GNU Affero General Public License v3.0](LICENSE), like the
[server](https://github.com/soosc/goldcrest). The bundled whisper.cpp and Whisper model keep their own MIT licenses,
reproduced in `macos/ThirdPartyNotices.txt`.
