# Goldcrest

Goldcrest is a native macOS app written in Rust. It records the Zoom desktop app and your microphone as separate tracks, then transcribes them on your Mac with the bundled multilingual Whisper model.

## Build

Use macOS 15 or later, the Xcode Command Line Tools, stable Rust, and CMake.

```sh
./script/build-app
open 'dist/Goldcrest.app'
```

The first build downloads the approximately 60 MB model and checks its SHA-256 before packaging it. The script ad-hoc signs the app for local use.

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

## Record a meeting

1. Join a meeting in the Zoom desktop app and let participants know you plan to transcribe it.
2. Click **Start Recording**. If the macOS sharing picker opens, select **Zoom Workplace**. Grant Microphone access when prompted. On macOS 15.0–15.1, grant **Screen & System Audio Recording** access in System Settings and reopen the app if ScreenCaptureKit asks for it.
3. Click **Stop Recording**. The transcript appears when local processing finishes. Use **Copy** or **Show in Finder** to retrieve it.

Audio tracks and transcripts are stored under `~/Library/Application Support/Goldcrest/Recordings`. The app labels your microphone **You** and remote speakers collectively as **Zoom audio**. Headphones can reduce speech from the call bleeding back into the microphone.

The capture module selects Zoom by its macOS bundle identifier. The transcription module reads standard WAV files, so adding another capture source does not require changing Whisper integration.

## Connect to your server

Your self-hosted [goldcrest](https://github.com/soosc/goldcrest) server writes the notes. Click **Connect…** at the
bottom left, enter the server's address and click **Sign In**. Your browser opens the server's approval page: check that
it shows the code the app shows, and approve. The app collects its API token and connects. You can paste an API token
from the server's API Tokens page instead.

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
