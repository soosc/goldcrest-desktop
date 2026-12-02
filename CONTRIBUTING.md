# Contributing

Thanks for helping with Goldcrest. This is the macOS app; the self-hosted server is in
[goldcrest](https://github.com/soosc/goldcrest).

## Before you start

Search the [issues](https://github.com/soosc/goldcrest-desktop/issues) first, so you don't duplicate a report or
someone's work. For anything bigger than a small fix, open an issue describing the change before writing it, so we can
agree on the approach. Report security problems privately, as [SECURITY.md](SECURITY.md) describes, not in an issue.

## Setting up

You need macOS 15 or later, the Xcode Command Line Tools, stable Rust and CMake.

```sh
./script/build-app            # builds dist/Goldcrest.app, downloading the Whisper model the first time
open dist/Goldcrest.app
```

## Making a change

- Keep a pull request to one change, with tests for new behavior and a test that would have caught any bug you fix.
- Run these before you push, and fix what they find:

  ```sh
  cargo fmt --check
  cargo clippy --all-targets
  cargo test
  ```

- If you change capture or the UI, build the app and try a real recording, since the tests can't drive macOS audio
  capture or permission prompts. Say in the pull request what you tried.
- Recordings and the server token stay on the Mac or go to the user's own server, nowhere else. A change that sends
  data anywhere new needs an issue first.

## License

Goldcrest's desktop app is licensed under the [GNU AGPL-3.0](LICENSE). By sending a pull request, you agree that your
contribution is licensed under it too.
