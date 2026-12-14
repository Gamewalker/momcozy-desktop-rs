# Contributing

Layout: `app/` (CLI, desktop viewer, setup assistant), `crates/bridge`
(Tuya API, MQTT, WebRTC, RTSP server), `crates/setup` (setup helper protocol,
logins, configuration), `crates/apk` (APK parsing, ARM64 key decoder),
`crates/play` (Google Play download), `crates/common` (shared error type).

Run `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`
and `cargo test --workspace`. Install FFmpeg to include the real AAC encoding
tests.

Use synthetic fixtures. Never commit APKs, vendor binaries, account
credentials, private JSON state, device identifiers, captured media or raw
signaling logs. Retain upstream MIT notices.
