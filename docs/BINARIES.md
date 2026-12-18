# Desktop: download, start and update

[Download the latest package](https://github.com/Gamewalker/momcozy-desktop-rs/releases/latest) and extract the entire archive.

| Computer | Package name ends in |
| --- | --- |
| Windows Intel/AMD 64-bit | `windows-amd64.zip` |
| Linux Intel/AMD 64-bit | `linux-amd64.tar.gz` |
| Linux ARM64 | `linux-arm64.tar.gz` |
| macOS Apple Silicon | `darwin-arm64.dmg` |

## First start

Install [VLC](https://www.videolan.org/vlc/) and Chrome, Edge, Chromium or Brave (only for the Google sign-in). The app draws its own native window with [GPUI](https://gpui.rs): nothing to install on macOS and Windows 10/11. Linux needs xkbcommon, Fontconfig and a Vulkan driver, for example `sudo apt install libxkbcommon-x11-0 libfontconfig1 mesa-vulkan-drivers` on Debian/Ubuntu (22.04 or newer); choosing your own APK files needs the XDG desktop portal (`xdg-desktop-portal`, part of every desktop install). Without a display the app opens in your browser instead. Have your Google account and Momcozy DE/EU login ready; cameras must already be paired in the Momcozy app.

**Momcozy sign-in requires an email address and a password set for the Momcozy account. Google or Facebook sign-in is not supported.** The separate Google sign-in is used to download the app from Google Play.

- **Windows:** double-click `momcozy-desktop.exe`.
- **macOS app:** open the `.dmg`, drag **Momcozy Desktop** to **Applications** and start it from there.
- **Linux:** open a terminal in the extracted folder and run `./momcozy-desktop`.

In the [setup assistant](SETUP.md), select **Über Google Play anmelden und laden**, sign in to Google, then enter your Momcozy login. Choose desktop playback and click **Kameras einrichten → Kameras jetzt starten**.

The macOS app is not notarized by Apple. On the first start macOS blocks it: open **System Settings → Privacy & Security** (macOS 11 and 12: **System Preferences → Security & Privacy → General**), click **Open Anyway** next to Momcozy Desktop and confirm.

## Daily use

Start the executable again: the app opens in its own window. Click **Kamera 1 öffnen**, **Kamera 2 öffnen** or **Beide Kameras öffnen** to watch in VLC; the log below the buttons shows progress and errors. Under **Steuerung**, hold an arrow to pan or tilt the selected camera; it stops when you release. **1×**, **2×** and **4×** zoom digitally in the camera's VLC window (the BM04 has no optical zoom). From a terminal, `momcozy-desktop ptz <bridge-N.private.json> up|down|left|right|stop [--ms 500]` moves a camera without the window. **Assistent neu starten** reopens setup. Use **Kamera-Originalton · für VLC** for sound. **Beenden** or **Cmd+Q** on macOS stops the camera connections. On macOS and Windows, closing the window keeps the cameras running and frees the window's resources: reopen it from the Dock (macOS) or the tray icon (Windows), quit via the Dock menu or the tray icon's **Beenden**. On Linux, closing the window stops the cameras.

Default configuration folder: `%USERPROFILE%\.momcozy-desktop` on Windows; `~/.momcozy-desktop` on Linux/macOS.

For a custom folder:

```powershell
# Windows
.\momcozy-desktop.exe setup --data-dir "C:\Private\Momcozy"
```

```sh
# Linux/macOS
./momcozy-desktop setup --data-dir "$HOME/Private/Momcozy"
```

## Update

1. Click **Beenden** in the app window and close VLC.
2. Download and extract the complete new package into a new folder. **macOS app:** open the new `.dmg`, drag **Momcozy Desktop** to **Applications** and choose **Replace**.
3. Start the new executable or app. Keep using your existing configuration folder; update any shortcut to the new executable.

[Setup](SETUP.md) · [Deutsch](DESKTOP-DE.md)
