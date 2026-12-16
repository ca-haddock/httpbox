// handlers/webdav.rs — Read-only WebDAV endpoint (RFC 4918 subset)
// Unterstützt OPTIONS, PROPFIND (Depth 0/1), GET (inkl. Range-Requests), HEAD.
// Authentifizierung via HTTP Basic Auth (require_basic_auth Middleware).

use crate::auth::{AppState, AuthUser};
use crate::handlers::browse::safe_path;
use crate::handlers::download::{guess_mime, parse_range};
use crate::quota;
use axum::{
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    Extension,
};
use chrono::{DateTime, Utc};
use std::time::UNIX_EPOCH;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

pub async fn handler(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    req_path: Option<Path<String>>,
    req: axum::extract::Request,
) -> Response {
    let rel_path = req_path
        .map(|p| p.0)
        .unwrap_or_default();
    let method = req.method().as_str().to_string();
    let headers = req.headers().clone();

    match method.as_str() {
        "OPTIONS"  => handle_options(),
        "PROPFIND" => handle_propfind(&state, &rel_path, &headers).await,
        "GET"      => handle_get(&state, &auth_user, &rel_path, &headers).await,
        "HEAD"     => handle_head(&state, &rel_path).await,
        _ => Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header("Allow", "OPTIONS, PROPFIND, GET, HEAD")
            .body(Body::empty())
            .unwrap(),
    }
}

fn handle_options() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("DAV", "1")
        .header("Allow", "OPTIONS, PROPFIND, GET, HEAD")
        .header("MS-Author-Via", "DAV")
        .body(Body::empty())
        .unwrap()
}

async fn handle_propfind(
    state: &AppState,
    rel_path: &str,
    headers: &axum::http::HeaderMap,
) -> Response {
    if rel_path == "inbox" || rel_path.starts_with("inbox/") {
        return plain(StatusCode::FORBIDDEN, "Kein Zugriff auf die Inbox");
    }

    let depth = headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1");

    if depth == "infinity" {
        return plain(StatusCode::FORBIDDEN, "Depth: infinity nicht unterstützt");
    }

    let abs_path = match safe_path(&state.data_dir, rel_path) {
        Ok(p) => p,
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Ungültiger Pfad"),
    };

    if !abs_path.exists() {
        return plain(StatusCode::NOT_FOUND, "Nicht gefunden");
    }

    let base_href = build_href(rel_path, abs_path.is_dir());

    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    xml.push_str("<D:multistatus xmlns:D=\"DAV:\">\n");
    xml.push_str(&propfind_entry(&abs_path, &base_href));

    if depth == "1" && abs_path.is_dir() {
        if let Ok(iter) = std::fs::read_dir(&abs_path) {
            let mut children: Vec<_> = iter.flatten().collect();
            children.sort_by_key(|e| e.file_name());

            for entry in children {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == "inbox" {
                    continue;
                }
                let child_href = if rel_path.is_empty() {
                    build_href(&name, entry.path().is_dir())
                } else {
                    build_href(&format!("{}/{}", rel_path, name), entry.path().is_dir())
                };
                xml.push_str(&propfind_entry(&entry.path(), &child_href));
            }
        }
    }

    xml.push_str("</D:multistatus>");

    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header("Content-Type", "application/xml; charset=utf-8")
        .header("DAV", "1")
        .body(Body::from(xml))
        .unwrap()
}

/// Wertet den Range-Header aus (RFC 7233). `Ok(None)` = ganze Datei senden,
/// `Err(())` = Bereich nicht erfüllbar (416). Mehrere Bereiche und unbekannte Einheiten
/// werden ignoriert, ebenso ein Range, dessen If-Range nicht mehr zur Datei passt.
fn requested_range(
    headers: &axum::http::HeaderMap,
    file_size: u64,
    last_modified: Option<&str>,
) -> Result<Option<(u64, u64)>, ()> {
    let Some(range) = headers.get("range").and_then(|v| v.to_str().ok()) else {
        return Ok(None);
    };
    if !range.starts_with("bytes=") || range.contains(',') {
        return Ok(None);
    }
    if let Some(v) = headers.get("if-range") {
        if v.to_str().ok() != last_modified {
            return Ok(None);
        }
    }
    parse_range(range, file_size).map(Some)
}

/// Änderungsdatum als HTTP-Datum
fn http_date(meta: &std::fs::Metadata) -> Option<String> {
    let secs = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let date = DateTime::<Utc>::from_timestamp(secs as i64, 0)?;
    Some(date.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
}

async fn handle_get(
    state: &AppState,
    auth_user: &AuthUser,
    rel_path: &str,
    headers: &axum::http::HeaderMap,
) -> Response {
    if rel_path.is_empty() {
        return plain(StatusCode::BAD_REQUEST, "Kein Dateiname angegeben");
    }
    if rel_path == "inbox" || rel_path.starts_with("inbox/") {
        return plain(StatusCode::FORBIDDEN, "Kein Zugriff auf die Inbox");
    }

    let abs_path = match safe_path(&state.data_dir, rel_path) {
        Ok(p) => p,
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Ungültiger Pfad"),
    };

    if !abs_path.is_file() {
        return plain(StatusCode::NOT_FOUND, "Datei nicht gefunden");
    }

    let (file_size, last_modified) = match std::fs::metadata(&abs_path) {
        Ok(m) => (m.len(), http_date(&m)),
        Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("Metadaten-Fehler: {}", e)),
    };

    let range = match requested_range(headers, file_size, last_modified.as_deref()) {
        Ok(r) => r,
        Err(()) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Content-Range", format!("bytes */{}", file_size))
                .body(Body::empty())
                .unwrap()
        }
    };
    let (start, len) = match range {
        Some((start, end)) => (start, end - start + 1),
        None => (0, file_size),
    };

    {
        let db = state.db.lock().unwrap();
        match quota::check(&db, auth_user.user_id, len) {
            Ok(true) => {}
            Ok(false) => {
                let remaining = quota::remaining(&db, auth_user.user_id)
                    .unwrap_or(Some(0))
                    .unwrap_or(0);
                return plain(
                    StatusCode::FORBIDDEN,
                    &format!("Quota erschöpft. Verbleibend: {} Byte.", remaining),
                );
            }
            Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("Quota-Fehler: {}", e)),
        }
    }

    let mut file = match File::open(&abs_path).await {
        Ok(f) => f,
        Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("Datei öffnen fehlgeschlagen: {}", e)),
    };
    if start > 0 {
        if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
            return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("Seek-Fehler: {}", e));
        }
    }

    {
        let db = state.db.lock().unwrap();
        if let Err(e) = quota::record(&db, auth_user.user_id, len) {
            return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("Quota-Buchung fehlgeschlagen: {}", e));
        }
    }

    let filename = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download");

    let mut builder = Response::builder()
        .status(if range.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header("Content-Type", guess_mime(filename))
        .header("Content-Length", len)
        .header("Accept-Ranges", "bytes")
        .header(
            "Content-Disposition",
            format!("attachment; filename=\"{}\"", xml_escape(filename)),
        );
    if let Some(date) = last_modified {
        builder = builder.header("Last-Modified", date);
    }
    if let Some((start, end)) = range {
        builder = builder.header("Content-Range", format!("bytes {}-{}/{}", start, end, file_size));
    }
    builder
        .body(Body::from_stream(ReaderStream::new(file.take(len))))
        .unwrap()
}

async fn handle_head(state: &AppState, rel_path: &str) -> Response {
    if rel_path.is_empty() || rel_path == "inbox" || rel_path.starts_with("inbox/") {
        return plain(StatusCode::FORBIDDEN, "Kein Zugriff");
    }

    let abs_path = match safe_path(&state.data_dir, rel_path) {
        Ok(p) => p,
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Ungültiger Pfad"),
    };

    if !abs_path.is_file() {
        return plain(StatusCode::NOT_FOUND, "Datei nicht gefunden");
    }

    let (file_size, last_modified) = match std::fs::metadata(&abs_path) {
        Ok(m) => (m.len(), http_date(&m)),
        Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("Metadaten-Fehler: {}", e)),
    };

    let filename = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", guess_mime(filename))
        .header("Content-Length", file_size)
        .header("Accept-Ranges", "bytes");
    if let Some(date) = last_modified {
        builder = builder.header("Last-Modified", date);
    }
    builder.body(Body::empty()).unwrap()
}

// ─── XML-Hilfsfunktionen ─────────────────────────────────────────────────────

fn propfind_entry(path: &std::path::Path, href: &str) -> String {
    let is_dir = path.is_dir();
    let meta = std::fs::metadata(path).ok();

    let size_elem = if is_dir {
        String::new()
    } else {
        meta.as_ref()
            .map(|m| format!("<D:getcontentlength>{}</D:getcontentlength>", m.len()))
            .unwrap_or_default()
    };

    let modified_elem = meta
        .and_then(|m| http_date(&m))
        .map(|date| format!("<D:getlastmodified>{}</D:getlastmodified>", date))
        .unwrap_or_default();

    let resourcetype = if is_dir {
        "<D:resourcetype><D:collection/></D:resourcetype>"
    } else {
        "<D:resourcetype/>"
    };

    let display_name = href.trim_end_matches('/').rsplit('/').next().unwrap_or("");

    format!(
        "  <D:response>\n\
         <D:href>{}</D:href>\n\
         <D:propstat>\n\
           <D:prop>\n\
             <D:displayname>{}</D:displayname>\n\
             {}\n\
             {}{}\n\
           </D:prop>\n\
           <D:status>HTTP/1.1 200 OK</D:status>\n\
         </D:propstat>\n\
         </D:response>\n",
        xml_escape(href),
        xml_escape(display_name),
        resourcetype,
        size_elem,
        modified_elem,
    )
}

fn build_href(rel_path: &str, is_dir: bool) -> String {
    if rel_path.is_empty() {
        return "/webdav/".to_string();
    }
    let encoded = rel_path
        .split('/')
        .map(percent_encode_name)
        .collect::<Vec<_>>()
        .join("/");
    if is_dir {
        format!("/webdav/{}/", encoded)
    } else {
        format!("/webdav/{}", encoded)
    }
}

fn percent_encode_name(s: &str) -> String {
    let mut out = String::new();
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn plain(status: StatusCode, msg: &str) -> Response {
    Response::builder()
        .status(status)
        .body(Body::from(msg.to_string()))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::upload::tests::Env;
    use axum::http::Request;

    async fn get(env: &Env, method: &str, file: &str, headers: &[(&str, &str)]) -> (Response, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(format!("/webdav/{file}"));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let user = AuthUser { user_id: 1, username: "test".to_string() };
        let res = handler(
            State(env.state.clone()),
            Extension(user),
            Some(Path(file.to_string())),
            req.body(Body::empty()).unwrap(),
        )
        .await;
        let (parts, body) = res.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec();
        (Response::from_parts(parts, Body::empty()), bytes)
    }

    fn head<'a>(res: &'a Response, name: &str) -> &'a str {
        res.headers().get(name).map(|v| v.to_str().unwrap()).unwrap_or("")
    }

    #[tokio::test]
    async fn range_requests() {
        let env = Env::new(None);
        let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        std::fs::write(env.dir.join("film.mkv"), &data).unwrap();
        std::fs::write(env.dir.join("leer.txt"), b"").unwrap();

        // Ohne Range: ganze Datei
        let (res, body) = get(&env, "GET", "film.mkv", &[]).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(head(&res, "accept-ranges"), "bytes");
        assert!(body == data);
        let date = head(&res, "last-modified").to_string();
        assert!(date.ends_with(" GMT"));

        for (range, from, to) in [
            ("bytes=0-", 0, 999),
            ("bytes=400-", 400, 999),
            ("bytes=100-199", 100, 199),
            ("bytes=900-5000", 900, 999),
            ("bytes=-10", 990, 999),
        ] {
            let before = env.used();
            let (res, body) = get(&env, "GET", "film.mkv", &[("range", range)]).await;
            assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(head(&res, "content-range"), format!("bytes {from}-{to}/1000"));
            assert_eq!(head(&res, "content-length"), body.len().to_string());
            assert!(body == data[from..=to], "{range}");
            // Nur der angeforderte Teil zählt auf die Quota
            assert_eq!(env.used() - before, body.len() as i64);
        }

        let (res, _) = get(&env, "GET", "film.mkv", &[("range", "bytes=1000-")]).await;
        assert_eq!(res.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(head(&res, "content-range"), "bytes */1000");

        // Mehrere Bereiche und veraltetes If-Range: ganze Datei
        let (res, _) = get(&env, "GET", "film.mkv", &[("range", "bytes=0-1,5-6")]).await;
        assert_eq!(res.status(), StatusCode::OK);
        let r = ("range", "bytes=5-");
        let (res, _) = get(&env, "GET", "film.mkv", &[r, ("if-range", "Mon, 01 Jan 2001 00:00:00 GMT")]).await;
        assert_eq!(res.status(), StatusCode::OK);
        let (res, _) = get(&env, "GET", "film.mkv", &[r, ("if-range", &date)]).await;
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);

        // Leere Datei
        let (res, body) = get(&env, "GET", "leer.txt", &[]).await;
        assert_eq!((res.status(), head(&res, "content-length"), body.len()), (StatusCode::OK, "0", 0));

        let (res, _) = get(&env, "HEAD", "film.mkv", &[]).await;
        assert_eq!((head(&res, "accept-ranges"), head(&res, "content-length")), ("bytes", "1000"));
    }
}
