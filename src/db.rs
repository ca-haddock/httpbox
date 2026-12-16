// db.rs — SQLite-Datenbankverbindung und Schema-Initialisierung

use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

/// Öffnet die SQLite-Datenbank und erstellt alle Tabellen, falls sie noch nicht existieren.
/// Gibt eine geöffnete Connection zurück, die thread-lokal verwendet werden kann.
pub fn open(db_path: &str) -> Result<Connection> {
    // Übergeordnetes Verzeichnis anlegen, falls es fehlt
    if let Some(parent) = Path::new(db_path).parent() {
        std::fs::create_dir_all(parent)?;
    }

    let conn = Connection::open(db_path)?;

    // Foreign-Key-Unterstützung in SQLite explizit aktivieren
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    // WAL-Modus für bessere Nebenläufigkeit (Reads blockieren keine Writes)
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;

    // Schema anlegen
    conn.execute_batch(
        "
        -- Nutzertabelle: username eindeutig, Passwort als SHA-256-Hex
        CREATE TABLE IF NOT EXISTS users (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            username      TEXT    NOT NULL UNIQUE,
            password_hash TEXT    NOT NULL,
            -- NULL bedeutet unbegrenzte Quota; sonst Byte-Limit pro Kalendermonat
            quota_bytes   INTEGER,
            created_at    INTEGER NOT NULL
        );

        -- Sitzungstabelle: Token = UUID v4, läuft nach 12h ab
        CREATE TABLE IF NOT EXISTS sessions (
            token      TEXT    PRIMARY KEY,
            user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            expires_at INTEGER NOT NULL
        );

        -- Quota-Buchungen pro Nutzer und Kalendermonat (Format: 'YYYY-MM')
        CREATE TABLE IF NOT EXISTS quota_usage (
            user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            period     TEXT    NOT NULL,
            bytes_used INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (user_id, period)
        );

        -- Message-Board: Bereiche
        CREATE TABLE IF NOT EXISTS boards (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            name        TEXT    NOT NULL UNIQUE,
            description TEXT    NOT NULL DEFAULT '',
            created_at  INTEGER NOT NULL
        );

        -- Message-Board: Posts (parent_id NULL = Thread-Start, sonst Reply)
        CREATE TABLE IF NOT EXISTS posts (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            board_id   INTEGER NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
            user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            parent_id  INTEGER REFERENCES posts(id) ON DELETE CASCADE,
            subject    TEXT,
            body       TEXT    NOT NULL,
            created_at INTEGER NOT NULL
        );
        ",
    )?;

    Ok(conn)
}
