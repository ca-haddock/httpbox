// handlers/video.rs — Video-Sektion: Übersicht, Player, Stream

use crate::auth::{AppState, AuthUser};
use crate::handlers::browse::safe_path;
use crate::handlers::download::parse_range;
use crate::quota;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Extension,
};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "avi", "mov", "m4v", "ogv", "flv"];

fn is_video(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    VIDEO_EXTS.contains(&ext.as_str())
}

fn video_mime(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "flv" => "video/x-flv",
        _ => "application/octet-stream",
    }
}


// ─── GET /video/*path — Player-Seite ─────────────────────────────────────────

pub async fn video_player(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path(rel_path): Path<String>,
) -> Response {
    if rel_path.starts_with("inbox/") || rel_path == "inbox" {
        return (StatusCode::FORBIDDEN, "Kein Zugriff auf die Inbox").into_response();
    }

    let abs_path = match safe_path(&state.data_dir, &rel_path) {
        Ok(p) => p,
        Err(_) => return (StatusCode::BAD_REQUEST, "Ungültiger Pfad").into_response(),
    };

    if !abs_path.is_file() {
        return (StatusCode::NOT_FOUND, "Datei nicht gefunden").into_response();
    }

    let filename = abs_path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();

    if !is_video(&filename) {
        return (StatusCode::BAD_REQUEST, "Keine Videodatei").into_response();
    }

    let mime_type = video_mime(&filename);

    let tmpl = state.env.get_template("video_player.html").unwrap();
    let ctx = minijinja::context! {
        username => auth_user.username,
        filename => filename,
        rel_path => rel_path,
        mime_type => mime_type,
    };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ─── GET /stream/*path — Video-Stream (Range-Support, inline) ────────────────

pub async fn video_stream(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path(rel_path): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    if rel_path.starts_with("inbox/") || rel_path == "inbox" {
        return (StatusCode::FORBIDDEN, "Kein Zugriff auf die Inbox").into_response();
    }

    let abs_path = match safe_path(&state.data_dir, &rel_path) {
        Ok(p) => p,
        Err(_) => return (StatusCode::BAD_REQUEST, "Ungültiger Pfad").into_response(),
    };

    if !abs_path.is_file() {
        return (StatusCode::NOT_FOUND, "Datei nicht gefunden").into_response();
    }

    let file_size = match std::fs::metadata(&abs_path) {
        Ok(m) => m.len(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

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

    {
        let db = state.db.lock().unwrap();
        match quota::check(&db, auth_user.user_id, range_len) {
            Ok(true) => {}
            Ok(false) => {
                let remaining = quota::remaining(&db, auth_user.user_id)
                    .unwrap_or(Some(0)).unwrap_or(0);
                return (
                    StatusCode::FORBIDDEN,
                    format!("Quota erschöpft. Verbleibend: {} Byte.", remaining),
                ).into_response();
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    let mut file = match File::open(&abs_path).await {
        Ok(f) => f,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    if start > 0 {
        if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
    }

    {
        let db = state.db.lock().unwrap();
        if let Err(e) = quota::record(&db, auth_user.user_id, range_len) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
    }

    let filename = abs_path.file_name().and_then(|n| n.to_str()).unwrap_or("video");
    let content_type = video_mime(filename);
    let stream = ReaderStream::new(file.take(range_len));

    let status = if is_partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, range_len)
        .header(header::CONTENT_DISPOSITION, "inline")
        .header("Accept-Ranges", "bytes");

    if is_partial {
        builder = builder.header(
            "Content-Range",
            format!("bytes {}-{}/{}", start, end, file_size),
        );
    }

    builder.body(Body::from_stream(stream)).unwrap()
}
