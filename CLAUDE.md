# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
# Build
cargo build           # Debug
cargo build --release # Produktions-Binary

# Format / Lint
cargo fmt
cargo clippy

# Lokal testen
cp .env.example .env  # ggf. anpassen
cargo run -- serve    # Server auf :3000 starten
cargo run -- adduser testuser passwort123  # Ersten Nutzer anlegen (einmalig, vor dem ersten Login nötig)

# Range-Request-Verhalten testen
bash test_range.sh    # Prüft HTTP 206/416 und Content-Range-Header

# Deploy auf warez.qaqqar.cc
cargo build --release
bash deploy.sh root@172.16.140.33 ~/.ssh/id_ed25519_stonie_privat
```

Deploy packt das Binary, Templates und Hilfsskripte in `/tmp/httpbox-deploy.tar.gz` und überträgt es per SCP auf den Server. `.stage/` ist das lokale Staging-Verzeichnis von `deploy.sh` — nicht manuell bearbeiten. `install.sh` wird server-seitig via SSH ausgeführt: legt den System-User `httpbox` an, erstellt `/home/httpbox/{bin,db,data,templates}`, setzt Permissions und aktiviert die Systemd-Unit.

## Architektur

Axum-Webserver mit einer einzigen SQLite-Verbindung hinter einem `Arc<Mutex<Connection>>`. Rusqlite ist nicht `Send+Sync`, daher der Mutex. Die DB-Verbindung wird in `AppState` gespeichert und per `State<AppState>`-Extraktor an alle Handler gereicht. Rusqlite wird mit `features = ["bundled"]` eingebunden — SQLite wird aus dem Quellcode mitgebaut, kein System-SQLite nötig (Erstbuild dauert dadurch etwas länger).

`AppState` ist in `src/auth.rs` definiert (nicht in einer separaten `state.rs`).

**Kritisches Mutex-Muster**: Der DB-Lock muss in einem `{}` Block gehalten und freigegeben werden, _bevor_ eine `.await`-Operation aufgerufen wird. Andernfalls ist der Mutex über einen Await-Punkt gehalten, was Deadlocks verursacht. Alle Handler folgen diesem Muster.

**Routing** (`src/main.rs`): Öffentlich: `/`, `/login`. Alle anderen Routen sind durch die `require_auth`-Middleware geschützt:
- `/browse/`, `/browse/*path` — Verzeichnislisting
- `/download/*path` — Datei-Download (Range-Requests unterstützt, RFC 7233)
- `/upload/`, `/upload/*path` — Datei-Upload (Multipart)
- `/resume/:id` — Upload mit Wiederaufnahme (GET = Position, PUT = Rest der Datei)
- `/account/password` — Passwort ändern
- `/webdav/*path` — WebDAV, nur lesend, mit Range-Requests (HTTP Basic Auth statt Session, `src/handlers/webdav.rs`)
- `/logout` — Session löschen

**Authentifizierung** (`src/auth.rs`): Session-Cookie-basiert. Middleware `require_auth` liest den `session=<UUID>`-Cookie, schlägt ihn in der `sessions`-Tabelle nach und legt `AuthUser` + `SessionToken` als Request-Extensions ab. Passwörter sind SHA-256-Hex-Hashes (kein Salt).

**Upload-Zielverzeichnis** (`src/handlers/upload.rs`): Alle Uploads landen immer in `DATA_DIR/inbox/`, unabhängig vom URL-Pfad (`/upload/beliebiger/pfad` → immer `inbox/`). Der URL-Pfad-Parameter wird bewusst ignoriert. `/browse/inbox` zeigt nur das Upload-Formular, nie den Inhalt; Unterpfade und Download sind gesperrt (403). Der Inhalt wird in eine temporäre Datei `inbox/.upload-<uuid>.part` gestreamt (Quota wird laufend geprüft) und erst nach Quota-Buchung auf den Zielnamen umbenannt. Bei Fehler oder Verbindungsabbruch löscht ein Drop-Guard die temporäre Datei, Reste nach einem Absturz entfernt `cleanup_stale()` beim Serverstart. Limit pro Request: `HTTPBOX_MAX_UPLOAD` (darüber 413).

**Wiederaufnahme** (`src/handlers/resume.rs`, JS in `templates/browse.html`): Der Browser lädt normalerweise über `/resume/:id` hoch; `POST /upload/` ist nur noch der Fallback ohne JavaScript. `:id` ist ein SHA-256 über Name, Größe, Änderungsdatum und Stichproben (nicht über die ganze Datei). Die Teildatei `inbox/.resume-<user_id>-<id>.part` überlebt Abbruch und Neustart, `cleanup_old()` löscht sie nach 7 Tagen ohne Fortschritt. Invariante: nur an festen Positionen und nie mit Lücke schreiben. Beim Fortsetzen werden die letzten 96 MiB (`REWIND`) neu gesendet, weil sie beim Abbruch evtl. noch nicht auf dem Share waren.

**Quota** (`src/quota.rs`): Upload und Download werden beide auf die Quota eines Nutzers angerechnet. Die Quota ist monatsbasiert (`quota_usage`-Tabelle, Primärschlüssel `(user_id, period)` mit `period = "YYYY-MM"`). `NULL` in `users.quota_bytes` = unbegrenzt. Bei Downloads wird die Quota _vor_ dem Streaming gebucht (konservativ: da die Dateigröße bekannt ist).

**Pfadsicherheit** (`src/handlers/browse.rs:safe_path`): Alle Dateipfade werden über `safe_path()` canonicalized. Jede Pfadkomponente wird geprüft — `..`, Symlinks und absolute Pfade werden abgewiesen. Diese Funktion wird auch von `upload.rs` und `download.rs` importiert.

**Templates** (`templates/`): MiniJinja, geladen via `path_loader("templates")` zur Laufzeit. `base.html` ist das gemeinsame Layout; alle anderen Templates (`browse.html`, `login.html`, `changepassword.html`) erben davon via `{% extends "base.html" %}`. Templates liegen auf dem Server unter `/home/httpbox/templates/` — Änderungen daran erfordern einen erneuten Deploy.

**CLI-Nutzerverwaltung** (`src/main.rs`): Subcommands `adduser`, `listusers`, `setquota`, `setpassword`, `deluser` — alle lesen `HTTPBOX_DB` aus der Umgebung.

**Handler-Muster** (alle Handler folgen diesen zwei Idiomen):
- **Template-Rendering**: `state.env.get_template("x.html").unwrap()` → `tmpl.render(ctx)` → bei Fehler `(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()`
- **Fehlerantworten**: `error_response(StatusCode, &str)` — Hilfsfunktion in `src/auth.rs`, von allen Handlern importiert

## Konfiguration (Umgebungsvariablen)

| Variable | Default | Beschreibung |
|---|---|---|
| `HTTPBOX_PORT` | `3000` | Listening-Port (nur localhost) |
| `HTTPBOX_DB` | `httpbox.db` | SQLite-Datenbankpfad |
| `HTTPBOX_DATA_DIR` | `files` | Dateiverzeichnis |
| `HTTPBOX_MAX_UPLOAD` | `53687091200` (50 GiB) | Max. Größe eines Upload-Requests in Bytes |

## Datenbankschema

Schema und PRAGMA-Setup (`WAL`, `foreign_keys`) sind in `src/db.rs` → `db::open()` definiert — die folgende Auflistung ist eine Zusammenfassung:

Drei Tabellen, initialisiert in `db::open()`:
- `users` — `id`, `username` (UNIQUE), `password_hash`, `quota_bytes` (NULL=∞), `created_at`
- `sessions` — `token` (UUID v4 PK), `user_id` (FK → users CASCADE), `expires_at` (Unix-Timestamp, +12h)
- `quota_usage` — `(user_id, period)` PK, `bytes_used`

WAL-Modus und Foreign Keys sind per PRAGMA aktiviert.

## Deployment-Details

- Server: `172.16.140.33` (Hostname: `woopr`, User: `homer`)
- Systemd-Unit: `httpbox.service`, läuft als User `httpbox`
- Apache httpd (nicht apache2) als Reverse Proxy: `warez.qaqqar.cc` → `127.0.0.1:3000`
- TLS: Wildcard-Zertifikat `/etc/certs/qaqqar.cc/wild_qaqqar.cc.cer`
- Apache-Konfiguration auf dem Server: `/etc/httpd/conf/conf.d/httpbox.conf` (Vorlage: `apache/httpbox.conf`)
- Apache-Module müssen in `/etc/httpd/conf/httpd.conf` via `LoadModule` aktiviert werden (kein `a2enmod`)
- `ProtectSystem=strict/full` in der Systemd-Unit blockiert SQLite-Zugriff unter `/home` → nicht verwenden

## Nutzer auf dem Server verwalten

```bash
sudo -u httpbox /home/httpbox/bin/httpbox adduser NAME PASS
sudo -u httpbox /home/httpbox/bin/httpbox listusers
sudo -u httpbox /home/httpbox/bin/httpbox setquota NAME BYTES   # 0 = unbegrenzt
sudo -u httpbox /home/httpbox/bin/httpbox setpassword NAME PASS
sudo -u httpbox /home/httpbox/bin/httpbox deluser NAME
journalctl -u httpbox -f
```
