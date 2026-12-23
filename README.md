<img src="assets/icon.svg" width="96" alt="">

# Groove

Ein schlanker Spotify-Player für den Desktop, geschrieben in Rust. Musik, Playlists und eine lokale Hörstatistik, sonst nichts: keine Podcasts, keine Hörbücher, keine Empfehlungen.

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

`--locked` ist wichtig: librespot-core 0.8.0 lässt sich nur mit `vergen` 9.0.6 übersetzen. Das steht in der `Cargo.lock`. Nach einem `cargo update` hilft `cargo update vergen --precise 9.0.6`.

Ohne Spotify-Konto ansehen, mit erfundener Musik und ohne Ton:

```sh
cargo run --features demo -- --demo
```

## Einrichten

1. **Bibliothek:** Im [Spotify-Dashboard](https://developer.spotify.com/dashboard) eine App anlegen, „Web API“ ankreuzen, als Redirect URI `http://127.0.0.1:8989/callback` eintragen. Die Client-ID in Groove einfügen und anmelden.
2. **Wiedergabe:** Zweite Anmeldung über den Knopf „Wiedergabe anmelden“.

Zwei Anmeldungen sind nötig, weil die Web API keinen Ton liefert und librespot eine eigene Kennung verwendet.

## Was Groove kann

**Playlists**
- Songs per Ziehen verschieben oder auf eine andere Playlist legen; beim Hinzufügen werden vorhandene Songs übersprungen
- nach Titel, Künstler, Album, Datum oder Länge sortieren und die Reihenfolge bei Spotify speichern
- Duplikate finden, auch Remaster und Deluxe-Ausgaben derselben Aufnahme
- vor jedem Entfernen, Umsortieren und Löschen eine Sicherung anlegen, die sich als neue Playlist wiederherstellen lässt
- als CSV speichern

**Hörstatistik**
- Hörzeit pro Tag oder Monat und nach Uhrzeit, meistgehörte Songs und Künstler
- gezählt wird die tatsächlich hörbare Zeit; als Wiedergabe gilt ein Song ab 30 Sekunden
- liegt nur in einer SQLite-Datei auf diesem Rechner; abschaltbar, löschbar, als CSV exportierbar
- erfasst nur, was in Groove läuft

## Grenzen

- **Inoffizielle Wiedergabe:** Der Ton kommt über [librespot](https://github.com/librespot-org/librespot). Spotify unterstützt das nicht und könnte es jederzeit unterbinden oder ein Konto deswegen einschränken.
- **Kostenlose Konten:** librespot beendet das ganze Programm, wenn das Konto kein Premium hat.
- **Einzelne Duplikate:** Spotify löscht immer alle Vorkommen eines Songs. Groove setzt die übrigen an ihre Stelle zurück; sie tragen danach das heutige Datum.
- **Sortieren** besteht aus einzelnen Verschiebungen. Bei sehr langen Playlists dauert das Minuten. Dafür bleiben „Hinzugefügt am“ und lokale Dateien erhalten.
- **Lokale Dateien** werden angezeigt, aber nicht abgespielt.
- **Von Spotify zusammengestellte Playlists** gibt die Web API nicht heraus.
- **Medientasten** werden noch nicht unterstützt.

## Daten

| Inhalt | macOS | Linux |
|---|---|---|
| Anmeldungen, Einstellungen | `~/Library/Application Support/Groove` | `~/.config/groove` |
| Hörverlauf, Sicherungen | `~/Library/Application Support/Groove` | `~/.local/share/groove` |
| Cover, Musik-Zwischenspeicher | `~/Library/Caches/Groove` | `~/.cache/groove` |

Die Anmeldedaten liegen unverschlüsselt in Dateien, deren Ordner nur für das eigene Benutzerkonto lesbar sind. `GROOVE_HOME=/pfad` legt alles in einen Ordner.

## Aufbau

| Datei | Aufgabe |
|---|---|
| `plan.rs`, `queue.rs` | Reine Logik: Playlist-Änderungen planen, Warteschlange |
| `api.rs`, `auth.rs` | Web API, Anmeldung mit PKCE |
| `engine.rs` | Wiedergabe über librespot, misst die Hörzeit |
| `store.rs` | SQLite: Verlauf, Statistik, Sicherungen |
| `backend.rs` | Verbindet alles; die Oberfläche schickt `Cmd` und erhält `Evt` |
| `fake.rs` | Nachgebautes Spotify für Tests und Demo, mit den echten Grenzen der API |
| `ui/` | Oberfläche mit egui |

`cargo test` prüft auch das Zusammenspiel mit dem nachgebauten Spotify, darunter abgelaufene Anmeldungen, Drosselung und zwischenzeitlich geänderte Playlists.

## Lizenz

MIT. Enthalten sind die Schrift [Hanken Grotesk](https://github.com/marcologous/hanken-grotesk) (OFL) und Symbole von [Phosphor](https://phosphoricons.com) (MIT).
