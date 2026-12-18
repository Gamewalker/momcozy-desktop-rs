# Schnellstart

BM04-Kameras mit Bild und Ton auf Windows, Linux oder macOS ansehen.

## Vorbereitung

- Kameras in der Momcozy-App mit deinem Konto koppeln.
- Momcozy-Zugangsdaten für DE/EU und ein Google-Konto bereithalten.
- [VLC](https://www.videolan.org/vlc/) und Chrome, Edge, Chromium oder Brave (nur für die Google-Anmeldung) installieren. Die App zeichnet ein eigenes natives Fenster mit [GPUI](https://gpui.rs): unter macOS und Windows 10/11 ist nichts zu installieren. Linux braucht xkbcommon, Fontconfig und einen Vulkan-Treiber, z. B. `sudo apt install libxkbcommon-x11-0 libfontconfig1 mesa-vulkan-drivers` (Debian/Ubuntu ab 22.04); eigene APK-Dateien wählt sie über das XDG-Desktop-Portal (`xdg-desktop-portal`, bei jedem Desktop dabei).
- [Aktuelles Paket herunterladen](https://github.com/Gamewalker/momcozy-desktop-rs/releases/latest). Für macOS die `.dmg` öffnen und **Momcozy Desktop** in den Ordner **Programme** ziehen; sonst das Archiv vollständig entpacken.

**Für die Momcozy-Anmeldung brauchst du eine E-Mail-Adresse und ein gesetztes Passwort für dein Momcozy-Konto. Die Anmeldung über Google oder Facebook wird nicht unterstützt.** Die separate Google-Anmeldung dient dem App-Download aus Google Play.

## Einrichten

1. **Windows:** `momcozy-desktop.exe` doppelklicken. **macOS:** **Momcozy Desktop** aus Programme starten. Beim ersten Start blockiert macOS die nicht von Apple notarisierte App: unter **Systemeinstellungen → Datenschutz & Sicherheit** (macOS 11 und 12: **Systemeinstellungen → Sicherheit → Allgemein**) auf **Dennoch öffnen** klicken. **Linux:** im entpackten Ordner `./momcozy-desktop` ausführen.
2. **Über Google Play anmelden und laden** wählen.
3. **App vorbereiten** anklicken und im separaten Google-Fenster anmelden.
4. Momcozy-E-Mail-Adresse und Passwort eingeben.
5. **Auf diesem Desktop mit VLC** und **Kamera-Originalton · für VLC** wählen.
6. **Kameras einrichten → Kameras jetzt starten** anklicken.

Eine funktionierende App-Version wird lokal gespeichert und bei Bedarf automatisch wiederverwendet.

## Danach

Die EXE, die macOS-App beziehungsweise `./momcozy-desktop` öffnet die App in einem eigenen Fenster. Mit **Kamera 1 öffnen**, **Kamera 2 öffnen** oder **Beide Kameras öffnen** startest du die Wiedergabe in VLC; das Protokoll darunter zeigt Fortschritt und Fehler. Unter **Steuerung** bewegst du die gewählte Kamera, solange du einen Pfeil gedrückt hältst; beim Loslassen stoppt sie. **1×**, **2×** und **4×** zoomen digital im VLC-Fenster der Kamera (die BM04 hat keinen optischen Zoom). **Assistent neu starten** öffnet die Einrichtung erneut. **Beenden** oder **Cmd+Q** unter macOS beendet die Kameraverbindungen. Unter macOS und Windows läuft die App nach dem Schließen des Fensters ressourcenschonend weiter: über das Dock (macOS) beziehungsweise das Tray-Symbol (Windows) wieder öffnen, über das Dock-Menü oder **Beenden** im Tray-Menü beenden. Unter Linux beendet das Schließen des Fensters die Kameraverbindungen.

Einrichtung erneut öffnen: in der App auf **Assistent neu starten** klicken.

Zum Aktualisieren die App mit **Beenden** schließen, das neue Paket vollständig entpacken und daraus starten. Für die macOS-App die neue `.dmg` öffnen, **Momcozy Desktop** in **Programme** ziehen und **Ersetzen** wählen. Den bisherigen Konfigurationsordner weiterverwenden.

[Paketauswahl und eigener Konfigurationsordner](BINARIES.md)
