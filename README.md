<img src="assets/icon.svg" width="96" alt="">

# Groove

Ein schlanker Spotify-Player für den Desktop, geschrieben in Rust. Musik von Spotify und aus eigenen Dateien, Playlists und eine lokale Hörstatistik, sonst nichts: keine Podcasts, keine Hörbücher, keine Empfehlungen.

![Groove](docs/groove.png)

Groove ist kein Produkt von Spotify und steht in keiner Verbindung zu Spotify.

## Starten

Nötig sind Spotify Premium und [Rust](https://rustup.rs) ab Version 1.92.

```sh
cargo run --release --locked
```

Als macOS-App mit Icon, zum Ablegen im Programme-Ordner:

```sh
sh macos/bundle.sh
open target/Groove.app
```

Unter Linux vorher die Entwicklungspakete installieren, auf Debian und Ubuntu: `sudo apt install build-essential pkg-config libasound2-dev libssl-dev`.

Ohne Spotify-Konto ansehen, mit erfundener Musik und ohne Ton:

```sh
cargo run --features demo -- --demo
```

## Einrichten

1. **Bibliothek:** Im [Spotify-Dashboard](https://developer.spotify.com/dashboard) eine App anlegen, „Web API“ ankreuzen, als Redirect URI `http://127.0.0.1:8989/callback` eintragen. Die Client-ID in Groove einfügen und anmelden.
2. **Wiedergabe:** Den Ton liefert [Spotify Soloist](https://developer.spotify.com/personal/documentation/soloist), Spotifys eigener Player ohne Fenster.
   - „Soloist installieren“ lädt ihn direkt von Spotify.
   - Auf der Seite [Soloist API Key](https://developer.spotify.com/dashboard/soloist) einen Schlüssel erzeugen und einfügen.
   - Einmal in der Spotify-App das Gerät „Groove“ auswählen. Danach wird die App nicht mehr gebraucht.

Soloist gibt es für Macs mit Apple-Chip ab macOS 13 und für Linux. Unter Windows und auf Intel-Macs kann Groove es nicht einrichten.

## Was Groove kann

**Playlists**
- Songs per Ziehen verschieben oder auf eine andere Playlist legen; beim Hinzufügen werden vorhandene Songs übersprungen
- nach Titel, Künstler, Album, Datum oder Länge sortieren und die Reihenfolge bei Spotify speichern
- Duplikate finden, auch Remaster und Deluxe-Ausgaben derselben Aufnahme
- vor jedem Entfernen, Umsortieren und Löschen eine Sicherung anlegen, die sich als neue Playlist wiederherstellen lässt
- als CSV speichern

**Eigene Musik**
- Ordner in den Einstellungen auswählen oder auf das Fenster ziehen
- MP3, FLAC, M4A (AAC und ALAC), OGG Vorbis, WAV und AIFF; Opus und kopiergeschützte Dateien nicht
- läuft ohne Spotify-Anmeldung und ohne Soloist und lässt sich mit Spotify-Songs in einer Warteschlange mischen
- ReplayGain-Angaben werden beachtet, wenn „Lautstärke angleichen“ an ist

**Hörstatistik**

![Hörstatistik](docs/groove-statistik.png)

- Hörzeit pro Tag, Monat oder Jahr, nach Uhrzeit und Wochentag, Vergleich mit dem Zeitraum davor
- Meistgehörte Songs, Künstler und Alben für 7 Tage, 30 Tage, 12 Monate, jedes Kalenderjahr oder insgesamt; ein Klick zeigt den Verlauf eines einzelnen Songs, Albums oder Künstlers
- Gezählt wird die tatsächlich hörbare Zeit; als Wiedergabe gilt ein Song ab 30 Sekunden
- Liegt nur in einer SQLite-Datei auf diesem Rechner; abschaltbar und löschbar
- Rekorde, durchsuchbarer Verlauf, Top 50 als Playlist speichern, Ausgabe als CSV
- Liest den Export von Spotify ein (ZIP oder JSON): „Erweiterter Streamingverlauf“ unter spotify.com/account/privacy anfordern. Mehrfaches Einlesen und Überschneidungen zählen nicht doppelt. Podcasts werden ausgelassen, IP-Adressen, Länder und Geräte verworfen
- Auf Wunsch zählt Groove auch, was auf anderen Geräten läuft. Dafür fragt es Spotify stündlich nach den letzten 50 Songs und braucht dafür ein zusätzliches Recht; ohne Zustimmung passiert das nicht. Spotify nennt dabei nicht, wie lange ein Song wirklich lief, Groove rechnet dann mit der vollen Länge

### Verlauf aus your_spotify übernehmen

Auf dem Rechner, auf dem your_spotify läuft (`mongo` ist der Name des Datenbank-Containers, bei Podman `podman` statt `docker`):

```sh
docker exec mongo mongosh --quiet your_spotify --eval "$(cat your_spotify.js)" > your_spotify.jsonl
```

Das Skript liegt in `tools/your_spotify.js` und liest nur. Die Datei `your_spotify.jsonl` dann in Groove auf die Hörstatistik ziehen oder über „Export einlesen …“ wählen. Für diese Einträge zählt die volle Länge jedes Songs. Für Zeiten, die auch der Export von Spotify abdeckt, gilt der genauere Export von Spotify.

## Privatsphäre

Was du über Spotify hörst, erfährt Spotify immer. Groove schickt aber nur, was nötig ist:

- Eigene Dateien werden ganz ohne Netz gelesen und gespielt.
- Beim Tippen durchsucht Groove nur diesen Rechner. Erst Enter fragt Spotify.
- Bibliothek, geöffnete Playlists und Alben liegen als Kopie auf dem Rechner. Von selbst fragt Groove höchstens einmal am Tag nach Neuem, sonst über „Neu von Spotify laden“ oder ⌘R. Vor jeder Änderung an einer Playlist wird geprüft, ob die Kopie noch stimmt.
- Die Hörstatistik wird auf diesem Rechner berechnet. Nur wer andere Geräte mitzählen lässt, löst dafür stündliche Anfragen aus.
- Groove selbst sendet keine Nutzungsdaten. Ob Soloist das tut, dokumentiert Spotify nicht.

## Grenzen

- **Soloist läuft ab:** Spotify begrenzt jede Version auf 90 Tage. Groove erinnert zehn Tage vorher, aktualisiert wird mit einem Klick. Im Hintergrund lädt Groove nichts.
- **Übergänge:** Zwischen zwei Songs kann eine kurze Pause entstehen, weil Groove jeden Song einzeln startet.
- **Andere Programme auf demselben Rechner** könnten Soloist steuern, solange es läuft: Seine lokale Schnittstelle kennt kein Passwort.
- **Einzelne Duplikate:** Spotify löscht immer alle Vorkommen eines Songs. Groove setzt die übrigen an ihre Stelle zurück; sie tragen danach das heutige Datum.
- **Sortieren** besteht aus einzelnen Verschiebungen. Bei sehr langen Playlists dauert das Minuten. Dafür bleiben „Hinzugefügt am“ und lokale Dateien erhalten.
- **Lokale Dateien in Spotify-Playlists** werden angezeigt, aber dort nicht abgespielt. Eigene Dateien lassen sich nicht in Spotify-Playlists aufnehmen.
- **Von Spotify zusammengestellte Playlists** gibt die Web API nicht heraus.
- **Medientasten** werden noch nicht unterstützt.

## Daten

| Inhalt | macOS | Linux |
|---|---|---|
| Anmeldung, Einstellungen | `~/Library/Application Support/Groove` | `~/.config/groove` |
| Hörverlauf, Sicherungen, Soloist | `~/Library/Application Support/Groove` | `~/.local/share/groove` |
| Cover, Musik-Zwischenspeicher | `~/Library/Caches/Groove` | `~/.cache/groove` |

Die Anmeldedaten liegen unverschlüsselt in Dateien, deren Ordner nur für das eigene Benutzerkonto lesbar sind. `GROOVE_HOME=/pfad` legt alles in einen Ordner.

## Aufbau

| Datei | Aufgabe |
|---|---|
| `plan.rs`, `queue.rs` | Reine Logik: Playlist-Änderungen planen, Warteschlange |
| `api.rs`, `auth.rs` | Web API, Anmeldung mit PKCE |
| `engine.rs` | Wiedergabe und Warteschlange, misst die Hörzeit |
| `files.rs` | Eigene Musik: Ordner lesen, Tags, Wiedergabe |
| `soloist.rs` | Soloist installieren, starten und steuern |
| `store.rs` | SQLite: Verlauf, Zusammenführen der Quellen, Sicherungen |
| `stats.rs` | Auswertung des Hörverlaufs |
| `import.rs` | Liest den Export von Spotify |
| `backend.rs` | Verbindet alles; die Oberfläche schickt `Cmd` und erhält `Evt` |
| `fake.rs`, `fake_soloist.rs` | Nachgebautes Spotify für Tests und Demo, mit den echten Grenzen der API |
| `ui/` | Oberfläche mit egui |

`cargo test` prüft auch das Zusammenspiel mit dem nachgebauten Spotify, darunter abgelaufene Anmeldungen, Drosselung und zwischenzeitlich geänderte Playlists.

## Lizenz

MIT. Enthalten sind die Schrift [Hanken Grotesk](https://github.com/marcologous/hanken-grotesk) (OFL) und Symbole von [Phosphor](https://phosphoricons.com) (MIT).
