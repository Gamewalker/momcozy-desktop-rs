# Source provenance

This repository is a Rust port of the desktop variant of
[Gamewalker/Momcozy-Desktop-and-HACS](https://github.com/Gamewalker/Momcozy-Desktop-and-HACS)
v0.4.0. Its `bridge/` directory was adapted from `thekoma/aventproxy`
(`avent-webrtc-bridge/`), which includes the MIT notice copyright 2025 seydx;
the upstream repository's root MIT notice is retained in `LICENSE`.

`crates/play` ports the parts of [goopdl](https://pypi.org/project/goopdl/)
1.2.1 (MIT) that the Google Play download uses.

APK files, extracted SDK secrets, native vendor libraries, credentials, device
metadata and recordings are intentionally absent. Users prepare configuration
from their own installation. The vendor library is read only from the user's
own APK and executed in a bounded ARM64 emulator.

Release binaries statically link [Unicorn](https://www.unicorn-engine.org/)
(GPL-2.0) through the `unicorn-engine` crate; its source is available from the
Unicorn project and from crates.io. The app window uses the operating system's WebView, which is not bundled:
WKWebView on macOS, the Microsoft Edge WebView2 Runtime on Windows and the
dynamically linked WebKitGTK (LGPL-2.1-or-later) on Linux.

Release packages carry the licenses of all
Rust dependencies in `licenses/THIRD-PARTY-LICENSES.html`.
