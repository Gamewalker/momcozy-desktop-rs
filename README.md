# Momcozy Desktop (Rust)

Watch your Momcozy BM04 cameras with video and sound on Windows, Linux or macOS.

This is a Rust port of the desktop variant of [Momcozy-Desktop-and-HACS](https://github.com/Gamewalker/Momcozy-Desktop-and-HACS). It keeps the setup assistant, the Google Play app download, the APK import, the local RTSP bridge and the VLC viewer. The Home Assistant app and HACS integration are not part of this port. Everything ships as one executable; no Python runtime or separate setup helper is needed.

**[Download](https://github.com/Gamewalker/momcozy-desktop-rs/releases/latest)** · [Deutsch](docs/DESKTOP-DE.md)

## Get started

You need a BM04 already paired in the Momcozy app, your Momcozy DE/EU login, a Google account, [VLC](https://www.videolan.org/vlc/) and Chrome, Edge, Chromium or Brave for the Google sign-in. Linux also needs xkbcommon, Fontconfig and a Vulkan driver ([details](docs/BINARIES.md#first-start)).

**Momcozy sign-in requires an email address and a password set for the Momcozy account. Google or Facebook sign-in is not supported.** The separate Google sign-in is used to download the app from Google Play.

1. Download the package for your computer and extract it (macOS: the `.dmg`).
2. **Windows:** double-click `momcozy-desktop.exe`. **macOS:** open the `.dmg`, drag **Momcozy Desktop** to Applications and start it (first start: **System Settings → Privacy & Security → Open Anyway**). **Linux:** run `./momcozy-desktop` in the extracted folder.
3. In the setup assistant, select **Über Google Play anmelden und laden**. Click **App vorbereiten** and sign in to Google.
4. Enter your Momcozy login. Choose **Auf diesem Desktop mit VLC**, then **Kameras einrichten**.
5. Click **Kameras jetzt starten**. The app window has buttons for each camera, the log and **Beenden**; on macOS and Windows, closing it keeps the cameras running in the Dock or tray.

An internet connection is required for camera login and connection setup.

[Setup details](docs/SETUP.md) · [Start and update](docs/BINARIES.md) · [Docker](docs/DOCKER.md) · [Private state](docs/SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Licenses](NOTICE.md)

## Build from source

```sh
cargo build --release -p momcozy-desktop   # needs Rust stable and CMake (for the Unicorn emulator)
cargo test --workspace
```
