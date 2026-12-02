# Security

## Reporting a vulnerability

Please don't open a public issue for a security problem. Report it privately through GitHub instead: open this
repository's **Security** tab and choose **Report a vulnerability**. Only the maintainers can see the report.

Say what's affected, how to reproduce it and what an attacker could do with it. We'll reply as soon as we can, keep you
posted while we work on a fix, and credit you in the advisory unless you'd rather we didn't.

## What to report

Anything that exposes what Goldcrest records or the keys it holds, for example:

- another app or user on the Mac reading recordings, transcripts or the saved server token
- the app sending audio, notes or its token anywhere other than the server you set up
- recording without the user starting it, or capturing more than the meeting app and microphone
- a tampered Whisper model or build step getting past the build script's checksum

Vulnerabilities in the server belong in [goldcrest](https://github.com/soosc/goldcrest), which has its own policy.

## Supported versions

Goldcrest has no releases yet. Fixes land on `master`, so build from the latest `master`.
