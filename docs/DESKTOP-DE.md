# Schnellstart

BM04-Kameras mit Bild und Ton auf Windows, Linux oder macOS ansehen.

## Vorbereitung

- Kameras in der Momcozy-App mit deinem Konto koppeln.
- Momcozy-Zugangsdaten für DE/EU und ein Google-Konto bereithalten.
- [VLC](https://www.videolan.org/vlc/) und Chrome, Edge, Chromium oder Brave installieren.
- [Aktuelles Paket herunterladen](https://github.com/Gamewalker/momcozy-desktop-rs/releases/latest). Für macOS die `.dmg` öffnen und **Momcozy Desktop** in den Ordner **Programme** ziehen; sonst das Archiv vollständig entpacken.

**Für die Momcozy-Anmeldung brauchst du eine E-Mail-Adresse und ein gesetztes Passwort für dein Momcozy-Konto. Die Anmeldung über Google oder Facebook wird nicht unterstützt.** Die separate Google-Anmeldung dient dem App-Download aus Google Play.

## Einrichten

1. **Windows:** `momcozy-desktop.exe` doppelklicken. **macOS:** **Momcozy Desktop** aus Programme starten; es öffnet sich ein Terminal-Fenster. Beim ersten Start blockiert macOS die nicht von Apple notarisierte App: unter **Systemeinstellungen → Datenschutz & Sicherheit** (macOS 11 und 12: **Systemeinstellungen → Sicherheit → Allgemein**) auf **Dennoch öffnen** klicken. **Linux:** im entpackten Ordner `./momcozy-desktop` ausführen.
2. **Über Google Play anmelden und laden** wählen.
3. **App vorbereiten** anklicken und im Browser bei Google anmelden.
4. Momcozy-E-Mail-Adresse und Passwort eingeben.
5. **Auf diesem Desktop mit VLC** und **Kamera-Originalton · für VLC** wählen.
6. **Kameras einrichten → Kameras jetzt starten** anklicken.

Eine funktionierende App-Version wird lokal gespeichert und bei Bedarf automatisch wiederverwendet.

## Danach

Die EXE, die macOS-App beziehungsweise `./momcozy-desktop` startet deine eingerichteten Kameras. Das Programmfenster während der Wiedergabe geöffnet lassen; **Strg+C** beendet die Bridge.

Einrichtung erneut öffnen: `.\momcozy-desktop.exe setup` unter Windows, `"/Applications/Momcozy Desktop.app/Contents/MacOS/momcozy-desktop" setup` für die macOS-App, `./momcozy-desktop setup` unter Linux.

Zum Aktualisieren die Bridge beenden, das neue Paket vollständig entpacken und daraus starten. Für die macOS-App die neue `.dmg` öffnen, **Momcozy Desktop** in **Programme** ziehen und **Ersetzen** wählen. Den bisherigen Konfigurationsordner weiterverwenden.

[Paketauswahl und eigener Konfigurationsordner](BINARIES.md)
