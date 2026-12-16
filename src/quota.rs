// quota.rs — Quota-Prüfung und -Buchung (Upload + Download)

use anyhow::Result;
use chrono::Utc;
use rusqlite::Connection;

/// Gibt den aktuellen Kalendermonat als "YYYY-MM"-String zurück.
/// Dieser String dient als Primärschlüssel in quota_usage.
pub fn current_period() -> String {
    Utc::now().format("%Y-%m").to_string()
}

/// Prüft, ob `user_id` noch `additional_bytes` transferieren darf.
///
/// - Wenn `quota_bytes` in der DB NULL ist → unbegrenzt, immer erlaubt.
/// - Sonst: bereits verbrauchte Bytes + `additional_bytes` <= Limit.
///
/// Gibt `Ok(true)` zurück wenn erlaubt, `Ok(false)` wenn Quota erschöpft.
pub fn check(conn: &Connection, user_id: i64, additional_bytes: u64) -> Result<bool> {
    // Quota-Limit des Nutzers lesen (NULL = unbegrenzt)
    let quota_bytes: Option<i64> = conn.query_row(
        "SELECT quota_bytes FROM users WHERE id = ?1",
        rusqlite::params![user_id],
        |row| row.get(0),
    )?;

    // NULL-Quota: immer erlaubt
    let limit = match quota_bytes {
        None => return Ok(true),
        Some(l) => l as u64,
    };

    let period = current_period();

    // Bereits verbrauchte Bytes dieses Monats (0 wenn noch kein Eintrag)
    let used: u64 = conn
        .query_row(
            "SELECT COALESCE(bytes_used, 0) FROM quota_usage WHERE user_id = ?1 AND period = ?2",
            rusqlite::params![user_id, &period],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;

    Ok(used + additional_bytes <= limit)
}

/// Bucht `bytes` auf die Quota von `user_id` für den aktuellen Monat.
/// Nutzt INSERT OR REPLACE um atomisch zu summieren.
pub fn record(conn: &Connection, user_id: i64, bytes: u64) -> Result<()> {
    let period = current_period();

    // Eintrag anlegen falls nicht vorhanden, dann Bytes addieren
    conn.execute(
        "INSERT INTO quota_usage (user_id, period, bytes_used)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(user_id, period)
         DO UPDATE SET bytes_used = bytes_used + ?3",
        rusqlite::params![user_id, &period, bytes as i64],
    )?;

    Ok(())
}

/// Gibt die verbleibende Quota in Bytes zurück, oder None wenn unbegrenzt.
pub fn remaining(conn: &Connection, user_id: i64) -> Result<Option<u64>> {
    let quota_bytes: Option<i64> = conn.query_row(
        "SELECT quota_bytes FROM users WHERE id = ?1",
        rusqlite::params![user_id],
        |row| row.get(0),
    )?;

    let limit = match quota_bytes {
        None => return Ok(None),
        Some(l) => l as u64,
    };

    let period = current_period();

    let used: u64 = conn
        .query_row(
            "SELECT COALESCE(bytes_used, 0) FROM quota_usage WHERE user_id = ?1 AND period = ?2",
            rusqlite::params![user_id, &period],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64;

    Ok(Some(limit.saturating_sub(used)))
}
