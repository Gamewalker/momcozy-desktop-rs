# Set up your cameras

## Before you start

- Pair the BM04 cameras with your Momcozy account in the official app.
- Have your Momcozy DE/EU login and Google account ready.
- Install Chrome, Edge, Chromium or Brave. For desktop playback, install [VLC](https://www.videolan.org/vlc/).
- [Download](https://github.com/Gamewalker/momcozy-desktop-rs/releases/latest) and extract the package.

**Momcozy sign-in requires an email address and a password set for the Momcozy account. Google or Facebook sign-in is not supported.** The separate Google sign-in is used to download the app from Google Play.

## Setup assistant

1. Start `momcozy-desktop.exe` on Windows or `./momcozy-desktop` on Linux/macOS.
2. Select **Über Google Play anmelden und laden**.
3. Click **App vorbereiten** and complete the Google sign-in in the browser window.
4. Enter the email address and password of your Momcozy account.
5. Select **Auf diesem Desktop mit VLC** and **Kamera-Originalton · für VLC**.
6. Click **Kameras einrichten**, then **Kameras jetzt starten**.

Keep the app window open during playback. Later, starting the executable opens the app with buttons for your configured cameras.

## Reopen setup

Click **Assistent neu starten** in the app window. For a separate installation, choose an empty **Privater Zielordner**. As an alternative to Google Play, choose **Eigene APK-Dateien auswählen** and pick a matching base APK and ARM64 APK; they are checked where they are.

## Quick fixes

| Problem | Action |
| --- | --- |
| Google sign-in fails | Retry **App vorbereiten** and finish signing in within four minutes. |
| VLC does not open | Install VLC, then click the camera button again. The app log shows the reason. |
| Session expired | Reopen setup, create a fresh configuration in an empty target folder and start it. |

[Start and update](BINARIES.md)
