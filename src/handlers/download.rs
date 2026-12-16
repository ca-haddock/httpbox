// handlers/download.rs — Datei-Download mit Quota-Prüfung und Range-Request-Support (RFC 7233)

use crate::auth::{error_response, AppState, AuthUser};
use crate::handlers::browse::safe_path;
use crate::quota;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
    Extension,
};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

/// Parst einen "Range: bytes=start-end" Header (RFC 7233, single range).
/// Gibt Ok((start, end)) für gültige Ranges zurück (end inklusiv).
/// Gibt Err(()) für ungültige oder unerfüllbare Ranges (→ 416).
pub fn parse_range(range_header: &str, file_size: u64) -> Result<(u64, u64), ()> {
    let s = range_header.strip_prefix("bytes=").ok_or(())?;

    // Suffix-Range: "-N" = letzte N Bytes
    if let Some(suffix) = s.strip_prefix('-') {
        let n: u64 = suffix.parse().map_err(|_| ())?;
        if n == 0 || file_size == 0 {
            return Err(());
        }
        let start = file_size.saturating_sub(n);
        return Ok((start, file_size - 1));
    }

    let (start_str, end_str) = s.split_once('-').ok_or(())?;
    let start: u64 = start_str.parse().map_err(|_| ())?;
    if start >= file_size {
        return Err(());
    }
    let end = if end_str.is_empty() {
        file_size - 1
    } else {
        end_str.parse::<u64>().map_err(|_| ())?.min(file_size - 1)
    };
    if start > end {
        return Err(());
    }
    Ok((start, end))
}

/// Handler: GET /download/*path
/// Streamt eine Datei zum Browser. Unterstützt Range-Requests (RFC 7233) für
/// resumable Downloads und Video-Scrubbing. Prüft und bucht Quota für die
/// tatsächlich übertragenen Bytes.
pub async fn handler(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path(rel_path): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    // Inbox ist nicht downloadbar
    if rel_path == "inbox" || rel_path.starts_with("inbox/") {
        return error_response(StatusCode::FORBIDDEN, "Kein Zugriff auf die Inbox");
    }

    // Sicheren Dateipfad ermitteln
    let abs_path = match safe_path(&state.data_dir, &rel_path) {
        Ok(p) => p,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "Ungültiger Pfad"),
    };

    // Prüfen ob es eine Datei (kein Verzeichnis) ist
    if !abs_path.is_file() {
        return error_response(StatusCode::NOT_FOUND, "Datei nicht gefunden");
    }

    // Dateigröße für Quota-Check und Range-Berechnung auslesen
    let file_size = match std::fs::metadata(&abs_path) {
        Ok(m) => m.len(),
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Metadaten-Fehler: {}", e),
            )
        }
    };

    // Range-Header auswerten
    let range_header = req_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let (start, end) = match range_header.as_deref() {
        None => (0, file_size.saturating_sub(1)),
        Some(r) => match parse_range(r, file_size) {
            Ok(range) => range,
            Err(()) => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header("Content-Range", format!("bytes */{}", file_size))
                    .body(Body::empty())
                    .unwrap();
            }
        },
    };

    let range_len = end - start + 1;
    let is_partial = range_header.is_some() && (start != 0 || end != file_size.saturating_sub(1));

    // Quota prüfen für die tatsächlich angeforderten Bytes
    {
        let db = state.db.lock().unwrap();
        match quota::check(&db, auth_user.user_id, range_len) {
            Ok(true) => {}
            Ok(false) => {
                let remaining = quota::remaining(&db, auth_user.user_id)
                    .unwrap_or(Some(0))
                    .unwrap_or(0);
                return error_response(
                    StatusCode::FORBIDDEN,
                    &format!(
                        "Quota erschöpft. Verbleibend: {} Byte. Datei benötigt: {} Byte.",
                        remaining, range_len
                    ),
                );
            }
            Err(e) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Quota-Fehler: {}", e),
                )
            }
        }
    }

    // Datei asynchron öffnen und ggf. zum Start-Byte springen
    let mut file = match File::open(&abs_path).await {
        Ok(f) => f,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Datei öffnen fehlgeschlagen: {}", e),
            )
        }
    };

    if start > 0 {
        if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Seek-Fehler: {}", e),
            );
        }
    }

    // Dateinamen für Content-Disposition-Header extrahieren
    let filename = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download")
        .to_string();

    // MIME-Type anhand der Dateiendung bestimmen
    let content_type = guess_mime(&filename);

    // Quota buchen vor dem Streaming (konservativ, Bytes sind bekannt)
    {
        let db = state.db.lock().unwrap();
        if let Err(e) = quota::record(&db, auth_user.user_id, range_len) {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Quota-Buchung fehlgeschlagen: {}", e),
            );
        }
    }

    // Nur range_len Bytes streamen
    let stream = ReaderStream::new(file.take(range_len));
    let body = Body::from_stream(stream);

    let status = if is_partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, range_len)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", filename),
        )
        .header("Accept-Ranges", "bytes");

    if is_partial {
        builder = builder.header(
            "Content-Range",
            format!("bytes {}-{}/{}", start, end, file_size),
        );
    }

    builder.body(body).unwrap()
}

/// Gibt einen einfachen MIME-Type anhand der Dateiendung zurück.
pub fn guess_mime(filename: &str) -> &'static str {
    let ext = filename.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "application/javascript",
        "json" => "application/json",
        "txt" | "log" | "md" => "text/plain",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}
