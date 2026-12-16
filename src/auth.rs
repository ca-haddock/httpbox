// auth.rs — Authentifizierung, Sessions und Axum-Middleware

use anyhow::Result;
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use hex::encode as hex_encode;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Gemeinsamer App-Zustand: DB-Verbindung hinter Mutex (rusqlite ist nicht Send+Sync)
#[derive(Clone)]
pub struct AppState {
    /// SQLite-Verbindung, hinter Mutex für thread-sicheren Zugriff
    pub db: Arc<Mutex<Connection>>,
    /// Absoluter Pfad zum Dateiverzeichnis
    pub data_dir: String,
    /// MiniJinja-Template-Engine
    pub env: Arc<minijinja::Environment<'static>>,
    /// Maximale Upload-Größe in Bytes (HTTPBOX_MAX_UPLOAD)
    pub max_upload: usize,
}

/// Informationen über den eingeloggten Nutzer, die per Request-Extension weitergereicht werden
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub user_id: i64,
    pub username: String,
}

/// Hasht ein Passwort mit SHA-256 und gibt es als Hex-String zurück.
pub fn hash_password(password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    hex_encode(hasher.finalize())
}

/// Prüft Username/Passwort gegen die DB.
/// Gibt user_id zurück wenn korrekt, None bei Fehler oder falschem Passwort.
pub fn verify_login(conn: &Connection, username: &str, password: &str) -> Result<Option<i64>> {
    let hash = hash_password(password);

    // Abgelaufene Sessions beim Login-Zeitpunkt aufräumen
    let now = Utc::now().timestamp();
    conn.execute("DELETE FROM sessions WHERE expires_at < ?1", [now])?;

    let result = conn.query_row(
        "SELECT id FROM users WHERE username = ?1 AND password_hash = ?2",
        rusqlite::params![username, hash],
        |row| row.get::<_, i64>(0),
    );

    match result {
        Ok(id) => Ok(Some(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Erstellt eine neue Session für `user_id` und gibt den Token zurück.
/// Der Token ist ein UUID v4, gültig für 12 Stunden (43200 Sekunden).
pub fn create_session(conn: &Connection, user_id: i64) -> Result<String> {
    let token = Uuid::new_v4().to_string();
    let expires_at = Utc::now().timestamp() + 43200; // 12 Stunden

    conn.execute(
        "INSERT INTO sessions (token, user_id, expires_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![token, user_id, expires_at],
    )?;

    Ok(token)
}

/// Löscht eine Session anhand des Tokens (Logout).
pub fn delete_session(conn: &Connection, token: &str) -> Result<()> {
    conn.execute("DELETE FROM sessions WHERE token = ?1", [token])?;
    Ok(())
}

/// Sucht einen gültigen Session-Token in der DB und gibt AuthUser zurück.
/// Gibt None zurück, wenn der Token nicht existiert oder abgelaufen ist.
pub fn lookup_session(conn: &Connection, token: &str) -> Result<Option<AuthUser>> {
    let now = Utc::now().timestamp();

    let result = conn.query_row(
        "SELECT u.id, u.username
         FROM sessions s
         JOIN users u ON u.id = s.user_id
         WHERE s.token = ?1 AND s.expires_at > ?2",
        rusqlite::params![token, now],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    );

    match result {
        Ok((user_id, username)) => Ok(Some(AuthUser { user_id, username })),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Extrahiert den Session-Cookie-Wert aus dem `Cookie`-Header.
pub fn extract_cookie(req: &Request) -> Option<String> {
    let cookie_header = req.headers().get("cookie")?.to_str().ok()?;

    // Cookie-Header parsen: "name=value; name2=value2"
    for part in cookie_header.split(';') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("session=") {
            return Some(val.to_string());
        }
    }
    None
}

/// Axum-Middleware: Prüft Session-Cookie und legt AuthUser als Request-Extension ab.
/// Bei fehlendem oder abgelaufenem Cookie: Redirect zu /login.
pub async fn require_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    // Cookie aus dem Request lesen
    let token = match extract_cookie(&req) {
        Some(t) => t,
        None => return Redirect::to("/login").into_response(),
    };

    // Session in der DB nachschlagen
    let auth_user = {
        let db = state.db.lock().unwrap();
        match lookup_session(&db, &token) {
            Ok(Some(u)) => u,
            _ => return Redirect::to("/login").into_response(),
        }
    };

    // Nutzerinformationen in Request-Extensions ablegen für Handler
    req.extensions_mut().insert(auth_user);
    // Token für Logout-Handler verfügbar machen
    req.extensions_mut().insert(SessionToken(token));

    next.run(req).await
}

/// Wrapper damit der Session-Token per Extension weitergereicht werden kann
#[derive(Clone)]
pub struct SessionToken(pub String);

/// Hilfsfunktion: HTTP-Fehlerantwort mit Statuscode und Text
pub fn error_response(status: StatusCode, msg: &str) -> Response {
    (status, msg.to_string()).into_response()
}

/// Axum-Middleware für WebDAV: prüft HTTP Basic Auth gegen die users-Tabelle.
/// Bei fehlendem oder falschem Credential: 401 mit WWW-Authenticate (kein Redirect).
pub async fn require_basic_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let auth_user = match extract_basic_auth(&req) {
        Some((username, password)) => {
            let hash = hash_password(&password);
            let db = state.db.lock().unwrap();
            let result = db.query_row(
                "SELECT id, username FROM users WHERE username = ?1 AND password_hash = ?2",
                rusqlite::params![username, hash],
                |row| {
                    Ok(AuthUser {
                        user_id: row.get(0)?,
                        username: row.get(1)?,
                    })
                },
            );
            match result {
                Ok(user) => user,
                _ => return webdav_unauthorized(),
            }
        }
        None => return webdav_unauthorized(),
    };

    req.extensions_mut().insert(auth_user);
    next.run(req).await
}

fn extract_basic_auth(req: &Request) -> Option<(String, String)> {
    let auth_header = req.headers().get("authorization")?.to_str().ok()?;
    let encoded = auth_header.strip_prefix("Basic ")?;
    let decoded = STANDARD.decode(encoded).ok()?;
    let decoded_str = String::from_utf8(decoded).ok()?;
    let (user, pass) = decoded_str.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

fn webdav_unauthorized() -> Response {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header("WWW-Authenticate", r#"Basic realm="httpbox""#)
        .body(Body::empty())
        .unwrap()
}
