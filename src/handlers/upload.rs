// handlers/upload.rs — Datei-Upload (Streaming auf Disk) mit Quota-Prüfung

use crate::auth::{error_response, AppState, AuthUser};
use crate::handlers::browse::safe_path;
use crate::quota;
use axum::{
    extract::{Multipart, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Extension,
};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncWriteExt, BufWriter};

/// Schreibpuffer pro Upload
pub(super) const WRITE_BUF: usize = 1024 * 1024;

/// Namensmuster der temporären Dateien in der Inbox
const TEMP_PREFIX: &str = ".upload-";
const TEMP_SUFFIX: &str = ".part";

/// Löscht die temporäre Datei beim Drop — greift auch, wenn der Client die
/// Verbindung abbricht und axum das Handler-Future verwirft.
/// Nach erfolgreichem Umbenennen existiert der Pfad nicht mehr (Löschen läuft ins Leere).
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Entfernt temporäre Upload-Dateien, die ein Neustart oder Absturz hinterlassen hat.
/// Darf nur beim Serverstart laufen, bevor Uploads angenommen werden.
pub fn cleanup_stale(data_dir: &str) {
    let Ok(entries) = std::fs::read_dir(PathBuf::from(data_dir).join("inbox")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(super) fn quota_exceeded(remaining: u64) -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        &format!("Quota erschöpft. Verbleibend: {} Byte.", remaining),
    )
}

/// Schließt einen vollständig empfangenen Upload ab: Quota endgültig prüfen (parallele
/// Transfers!), buchen und `temp` nach `dest` umbenennen. Die Buchung wird verworfen,
/// wenn das Umbenennen fehlschlägt. `Some(rest)` = Quota reicht nicht.
pub(super) fn finalize(
    state: &AppState,
    user_id: i64,
    temp: &Path,
    dest: &Path,
    size: u64,
) -> anyhow::Result<Option<u64>> {
    let db = state.db.lock().unwrap();
    if !quota::check(&db, user_id, size)? {
        let left = quota::remaining(&db, user_id)?;
        return Ok(Some(left.unwrap_or(0)));
    }
    let tx = db.unchecked_transaction()?;
    quota::record(&tx, user_id, size)?;
    std::fs::rename(temp, dest)?;
    tx.commit()?;
    Ok(None)
}

/// Handler: POST /upload/*path
/// Formular-Upload ohne Wiederaufnahme (Fallback ohne JavaScript, sonst siehe resume.rs).
/// Nimmt einen Multipart-Upload entgegen und streamt die Datei nach DATA_DIR/inbox/.
/// Geschrieben wird zuerst in eine temporäre Datei; erst nach vollständigem Empfang
/// und Quota-Buchung bekommt sie ihren endgültigen Namen.
pub async fn handler(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    path: Option<axum::extract::Path<String>>,
    mut multipart: Multipart,
) -> Response {
    // Uploads landen immer in der Inbox, unabhängig vom URL-Pfad
    let _ = path;
    let rel_dir = "inbox".to_string();

    // Sicheren Verzeichnispfad berechnen
    let abs_dir = match safe_path(&state.data_dir, &rel_dir) {
        Ok(p) => p,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "Ungültiger Pfad"),
    };

    // Verzeichnis anlegen falls noch nicht vorhanden
    if let Err(e) = std::fs::create_dir_all(&abs_dir) {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Verzeichnis anlegen fehlgeschlagen: {}", e),
        );
    }

    // Multipart-Felder durchlaufen
    let mut uploaded_count = 0usize;

    loop {
        // Nächstes Multipart-Feld lesen
        let mut field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break, // Alle Felder verarbeitet
            Err(e) => {
                return error_response(
                    e.status(),
                    &format!("Multipart-Fehler: {}", e.body_text()),
                )
            }
        };

        // Nur das Feld "file" verarbeiten
        let field_name = field.name().unwrap_or("").to_string();
        if field_name != "file" {
            continue;
        }

        // Dateiname aus dem Content-Disposition-Header lesen
        let filename = match field.file_name() {
            Some(n) if !n.is_empty() => sanitize_filename(n),
            _ => {
                return error_response(StatusCode::BAD_REQUEST, "Kein Dateiname angegeben")
            }
        };

        // Dateinamen sicherheitshalber prüfen (keine Pfad-Komponenten)
        if filename.contains('/') || filename.contains('\\') || filename == ".." {
            return error_response(StatusCode::BAD_REQUEST, "Ungültiger Dateiname");
        }

        // Ziel-Dateipfad
        let dest_path = abs_dir.join(&filename);

        // Verbleibende Quota für die laufende Prüfung (None = unbegrenzt)
        let remaining = {
            let db = state.db.lock().unwrap();
            quota::remaining(&db, auth_user.user_id)
        };
        let remaining = match remaining {
            Ok(r) => r,
            Err(e) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Quota-Fehler: {}", e),
                )
            }
        };

        // Temporäre Datei im Zielverzeichnis (gleiches Dateisystem → atomares rename)
        let temp = TempFile(abs_dir.join(format!(
            "{}{}{}",
            TEMP_PREFIX,
            uuid::Uuid::new_v4(),
            TEMP_SUFFIX
        )));
        let mut file = match tokio::fs::File::create(&temp.0).await {
            Ok(f) => BufWriter::with_capacity(WRITE_BUF, f),
            Err(e) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Datei erstellen fehlgeschlagen: {}", e),
                )
            }
        };

        // Inhalt stückweise auf Disk schreiben
        let mut file_size = 0u64;
        loop {
            let chunk = match field.chunk().await {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    return error_response(
                        e.status(),
                        &format!("Upload-Fehler: {}", e.body_text()),
                    )
                }
            };

            file_size += chunk.len() as u64;
            if let Some(r) = remaining {
                if file_size > r {
                    return quota_exceeded(r);
                }
            }

            if let Err(e) = file.write_all(&chunk).await {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Schreibfehler: {}", e),
                );
            }
        }
        if let Err(e) = file.flush().await {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Schreibfehler: {}", e),
            );
        }
        drop(file);

        let result = finalize(&state, auth_user.user_id, &temp.0, &dest_path, file_size);
        match result {
            Ok(None) => {}
            Ok(Some(left)) => return quota_exceeded(left),
            Err(e) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Upload abschließen fehlgeschlagen: {}", e),
                )
            }
        }

        uploaded_count += 1;
    }

    if uploaded_count == 0 {
        return error_response(StatusCode::BAD_REQUEST, "Keine Datei hochgeladen");
    }

    Redirect::to("/browse/").into_response()
}

/// Bereinigt einen Dateinamen: entfernt Pfad-Separatoren und Steuerzeichen.
pub(super) fn sanitize_filename(name: &str) -> String {
    // Nur den letzten Pfad-Teil verwenden (falls Browser Pfad mitschickt)
    let basename = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name);

    // Steuerzeichen und gefährliche Zeichen durch "_" ersetzen
    basename
        .chars()
        .map(|c| {
            if c.is_control() || c == '\0' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use axum::{
        body::Body, extract::DefaultBodyLimit, http::Request, routing::post, Router,
    };
    use std::sync::{Arc, Mutex};
    use tower::Service;

    const MIB: usize = 1024 * 1024;

    /// Temporäres DATA_DIR, wird am Testende gelöscht
    pub(in crate::handlers) struct Env {
        pub dir: PathBuf,
        pub state: AppState,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Env {
        pub fn new(quota: Option<i64>) -> Self {
            let dir = std::env::temp_dir().join(format!("httpbox-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("inbox")).unwrap();
            let conn = crate::db::open(dir.join("test.db").to_str().unwrap()).unwrap();
            conn.execute(
                "INSERT INTO users (id, username, password_hash, quota_bytes, created_at)
                 VALUES (1, 'test', '', ?1, 0)",
                rusqlite::params![quota],
            )
            .unwrap();
            let state = AppState {
                db: Arc::new(Mutex::new(conn)),
                data_dir: dir.to_str().unwrap().to_string(),
                env: Arc::new(minijinja::Environment::new()),
                max_upload: 1024 * MIB,
            };
            Env { dir, state }
        }

        fn request(body: Body) -> Request<Body> {
            Request::post("/upload/")
                .header("content-type", "multipart/form-data; boundary=XX")
                .body(body)
                .unwrap()
        }

        fn app(&self, limit: usize) -> Router {
            Router::new()
                .route("/upload/", post(handler))
                .layer(DefaultBodyLimit::max(limit))
                .layer(Extension(AuthUser {
                    user_id: 1,
                    username: "test".to_string(),
                }))
                .with_state(self.state.clone())
        }

        async fn upload(&self, limit: usize, data: &[u8]) -> StatusCode {
            let mut body = HEAD.as_bytes().to_vec();
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n--XX--\r\n");
            let req = Self::request(Body::from(body));
            self.app(limit).call(req).await.unwrap().status()
        }

        pub fn inbox(&self) -> Vec<String> {
            std::fs::read_dir(self.dir.join("inbox"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect()
        }

        pub fn used(&self) -> i64 {
            self.state
                .db
                .lock()
                .unwrap()
                .query_row("SELECT COALESCE(SUM(bytes_used), 0) FROM quota_usage", [], |r| r.get(0))
                .unwrap()
        }
    }

    const HEAD: &str =
        "--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n\r\n";

    #[tokio::test]
    async fn upload_ueber_2mb_wird_gespeichert_und_gebucht() {
        let env = Env::new(None);
        let data: Vec<u8> = (0..5 * MIB).map(|i| (i % 251) as u8).collect();
        assert_eq!(env.upload(10 * MIB, &data).await, StatusCode::SEE_OTHER);
        assert_eq!(env.inbox(), ["a.bin"]);
        assert!(std::fs::read(env.dir.join("inbox/a.bin")).unwrap() == data);
        assert_eq!(env.used(), data.len() as i64);
    }

    #[tokio::test]
    async fn limit_ueberschritten_gibt_413_ohne_reste() {
        let env = Env::new(None);
        let status = env.upload(MIB, &vec![0; 2 * MIB]).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(env.inbox().is_empty());
        assert_eq!(env.used(), 0);
    }

    #[tokio::test]
    async fn quota_ueberschritten_behaelt_vorhandene_datei() {
        let env = Env::new(Some(MIB as i64));
        std::fs::write(env.dir.join("inbox/a.bin"), b"alt").unwrap();
        let status = env.upload(10 * MIB, &vec![0; 2 * MIB]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(env.inbox(), ["a.bin"]);
        assert_eq!(std::fs::read(env.dir.join("inbox/a.bin")).unwrap(), b"alt");
        assert_eq!(env.used(), 0);
    }

    #[tokio::test]
    async fn verbindungsabbruch_loescht_temporaere_datei() {
        let env = Env::new(None);
        // Body liefert den Anfang der Datei und bleibt dann hängen
        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        let body = Body::from_stream(tokio_util::io::ReaderStream::new(rx));
        let mut app = env.app(10 * MIB);
        let task = tokio::spawn(async move { app.call(Env::request(body)).await });

        tx.write_all(HEAD.as_bytes()).await.unwrap();
        tx.write_all(&vec![0; MIB]).await.unwrap();
        assert_eq!(env.inbox().len(), 1);
        assert!(env.inbox()[0].starts_with(TEMP_PREFIX));

        task.abort();
        let _ = task.await;
        assert!(env.inbox().is_empty());
    }

    #[test]
    fn cleanup_entfernt_nur_temporaere_dateien() {
        let env = Env::new(None);
        std::fs::write(env.dir.join("inbox/.upload-x.part"), b"").unwrap();
        std::fs::write(env.dir.join("inbox/film.part"), b"").unwrap();
        cleanup_stale(&env.state.data_dir);
        assert_eq!(env.inbox(), ["film.part"]);
    }
}
