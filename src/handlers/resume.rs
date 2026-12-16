// handlers/resume.rs — Upload mit Wiederaufnahme nach Abbruch
//
// Der Browser bildet eine Kennung (SHA-256 über Name, Größe, Änderungsdatum und
// Stichproben des Inhalts). Pro Nutzer und Kennung gibt es eine Teildatei
// `inbox/.resume-<user>-<kennung>.part`, die einen Abbruch überlebt:
//   GET /resume/:id  → ab welcher Position soll der Browser senden?
//   PUT /resume/:id  → Rest der Datei ab dieser Position, ist sie komplett → umbenennen
//
// Ein Lock pro Upload ist nicht nötig: Geschrieben wird immer an festen Positionen
// (nie O_APPEND) und nie mit Lücke. Hängt nach einem Verbindungsabbruch noch ein alter
// Request, schreibt er dieselben Bytes an dieselben Stellen.

use crate::auth::{error_response, AppState, AuthUser};
use crate::handlers::browse::safe_path;
use crate::handlers::upload::{finalize, quota_exceeded, sanitize_filename, WRITE_BUF};
use crate::quota;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};

/// So oft wird während des Empfangs im Hintergrund auf Disk/Share synchronisiert
const SYNC_EVERY: u64 = 32 * 1024 * 1024;

/// So viel wird bei der Wiederaufnahme erneut gesendet. Deckt alles ab, was beim
/// Abbruch noch nicht sicher geschrieben war (laufender + angefangener Sync-Abschnitt).
const REWIND: u64 = 3 * SYNC_EVERY;

/// Teildateien ohne Fortschritt werden nach dieser Zeit gelöscht
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

const PREFIX: &str = ".resume-";
const SUFFIX: &str = ".part";

/// Seit dem Serverstart abgeschlossene Uploads. Geht nur die Antwort auf das letzte PUT
/// verloren, erfährt der Browser so beim Wiederholen, dass die Datei schon da ist.
static COMPLETED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

#[derive(Deserialize)]
pub struct Params {
    name: String,
    size: u64,
    #[serde(default)]
    offset: u64,
    /// Automatische Wiederholung innerhalb desselben Uploads
    #[serde(default)]
    retry: bool,
}

#[derive(Serialize)]
struct Status {
    offset: u64,
    done: bool,
}

/// Löscht Teildateien, an denen seit MAX_AGE nicht mehr geschrieben wurde.
pub fn cleanup_old(data_dir: &str) {
    let Ok(entries) = std::fs::read_dir(PathBuf::from(data_dir).join("inbox")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(PREFIX) || !name.ends_with(SUFFIX) {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > MAX_AGE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Prüft die Parameter und liefert (Teildatei, Zieldatei).
fn paths(
    state: &AppState,
    user: &AuthUser,
    id: &str,
    params: &Params,
) -> Result<(PathBuf, PathBuf), Response> {
    if id.len() != 64 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(error_response(StatusCode::BAD_REQUEST, "Ungültige Kennung"));
    }
    let name = sanitize_filename(&params.name);
    if matches!(name.as_str(), "" | "." | "..") {
        return Err(error_response(StatusCode::BAD_REQUEST, "Ungültiger Dateiname"));
    }
    if params.size > state.max_upload as u64 {
        return Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("Datei zu groß. Maximal erlaubt: {} Byte.", state.max_upload),
        ));
    }
    let dir = safe_path(&state.data_dir, "inbox")
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "Ungültiger Pfad"))?;
    std::fs::create_dir_all(&dir).map_err(|e| internal("Verzeichnis anlegen fehlgeschlagen", e))?;

    let part = dir.join(format!("{}{}-{}{}", PREFIX, user.user_id, id, SUFFIX));
    Ok((part, dir.join(name)))
}

fn internal(what: &str, e: impl std::fmt::Display) -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("{}: {}", what, e),
    )
}

/// Handler: GET /resume/:id — Position, ab der gesendet werden soll
pub async fn status(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> Response {
    cleanup_old(&state.data_dir);

    let (part, _) = match paths(&state, &user, &id, &params) {
        Ok(p) => p,
        Err(r) => return r,
    };

    {
        let mut completed = COMPLETED.lock().unwrap();
        if params.retry && completed.contains(&part) {
            return Json(Status { offset: params.size, done: true }).into_response();
        }
        completed.remove(&part);
    }

    // Quota gleich prüfen statt erst nach stundenlangem Upload
    let remaining = {
        let db = state.db.lock().unwrap();
        quota::remaining(&db, user.user_id)
    };
    match remaining {
        Ok(Some(left)) if params.size > left => return quota_exceeded(left),
        Ok(_) => {}
        Err(e) => return internal("Quota-Fehler", e),
    }

    let len = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let offset = len.min(params.size).saturating_sub(REWIND);
    Json(Status { offset, done: false }).into_response()
}

/// Handler: PUT /resume/:id — Rest der Datei ab `offset` empfangen
pub async fn receive(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    body: Body,
) -> Response {
    let (part, dest) = match paths(&state, &user, &id, &params) {
        Ok(p) => p,
        Err(r) => return r,
    };

    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create(params.offset == 0)
        .truncate(false)
        .open(&part)
        .await
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return error_response(StatusCode::CONFLICT, "Teildatei nicht mehr vorhanden")
        }
        Err(e) => return internal("Datei öffnen fehlgeschlagen", e),
    };

    // Nie hinter dem Dateiende beginnen, sonst entstünde eine Lücke
    match file.metadata().await {
        Ok(m) if params.offset <= m.len() => {}
        Ok(_) => return error_response(StatusCode::CONFLICT, "Position passt nicht zur Teildatei"),
        Err(e) => return internal("Metadaten-Fehler", e),
    }
    if let Err(e) = file.seek(std::io::SeekFrom::Start(params.offset)).await {
        return internal("Positionieren fehlgeschlagen", e);
    }

    let mut file = BufWriter::with_capacity(WRITE_BUF, file);
    let mut stream = body.into_data_stream();
    let mut pos = params.offset;
    let mut last_sync = pos;
    let mut pending: Option<tokio::task::JoinHandle<std::io::Result<()>>> = None;

    while let Some(chunk) =
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut stream).poll_next(cx)).await
    {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                // Verbindung weg: Empfangenes sichern, Teildatei bleibt liegen
                let _ = file.flush().await;
                return error_response(StatusCode::BAD_REQUEST, &format!("Upload-Fehler: {}", e));
            }
        };
        if pos + chunk.len() as u64 > params.size {
            return error_response(StatusCode::BAD_REQUEST, "Mehr Daten als angekündigt");
        }
        if let Err(e) = file.write_all(&chunk).await {
            return internal("Schreibfehler", e);
        }
        pos += chunk.len() as u64;

        // Im Hintergrund synchronisieren, damit der Empfang dabei weiterläuft
        if pos - last_sync >= SYNC_EVERY {
            if let Err(r) = wait_sync(pending.take()).await {
                return r;
            }
            if let Err(e) = file.flush().await {
                return internal("Schreibfehler", e);
            }
            let handle = match file.get_ref().try_clone().await {
                Ok(h) => h,
                Err(e) => return internal("Schreibfehler", e),
            };
            pending = Some(tokio::spawn(async move { handle.sync_data().await }));
            last_sync = pos;
        }
    }

    if let Err(r) = wait_sync(pending.take()).await {
        return r;
    }
    if let Err(e) = file.flush().await {
        return internal("Schreibfehler", e);
    }
    if let Err(e) = file.get_ref().sync_all().await {
        return internal("Schreibfehler", e);
    }
    if pos < params.size {
        return error_response(StatusCode::BAD_REQUEST, "Upload unvollständig");
    }
    // Teildatei größer als angekündigt: gehört nicht zu dieser Datei
    match file.get_ref().metadata().await {
        Ok(m) if m.len() == params.size => {}
        Ok(_) => {
            let _ = std::fs::remove_file(&part);
            return error_response(StatusCode::BAD_REQUEST, "Teildatei passt nicht zur Datei");
        }
        Err(e) => return internal("Metadaten-Fehler", e),
    }
    drop(file);

    match finalize(&state, user.user_id, &part, &dest, params.size) {
        Ok(None) => {
            COMPLETED.lock().unwrap().insert(part);
            Json(Status { offset: pos, done: true }).into_response()
        }
        Ok(Some(left)) => quota_exceeded(left),
        Err(e) => internal("Upload abschließen fehlgeschlagen", e),
    }
}

/// Wartet auf einen laufenden Hintergrund-Sync und meldet dessen Fehler.
async fn wait_sync(
    task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
) -> Result<(), Response> {
    match task {
        None => Ok(()),
        Some(t) => match t.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(internal("Schreibfehler", e)),
            Err(e) => Err(internal("Schreibfehler", e)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::upload::tests::Env;
    use axum::{http::Request, routing::get, Router};
    use tower::Service;

    const MIB: usize = 1024 * 1024;

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    async fn call(env: &Env, user_id: i64, method: &str, uri: String, body: Body) -> (StatusCode, String) {
        let mut app = Router::new()
            .route("/resume/:id", get(status).put(receive))
            .layer(Extension(AuthUser { user_id, username: "test".to_string() }))
            .with_state(env.state.clone());
        let req = Request::builder().method(method).uri(uri).body(body).unwrap();
        let res = app.call(req).await.unwrap();
        let code = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), MIB).await.unwrap();
        (code, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn uri(size: usize, extra: &str) -> String {
        format!("/resume/{}?name=a%20b.bin&size={}{}", "ab".repeat(32), size, extra)
    }

    async fn offset(env: &Env, size: usize) -> usize {
        let (code, body) = call(env, 1, "GET", uri(size, ""), Body::empty()).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["done"], false);
        v["offset"].as_u64().unwrap() as usize
    }

    /// Sendet einen Teil und bricht dann mit einem Verbindungsfehler ab
    async fn send_broken(env: &Env, d: &[u8], from: usize, to: usize) {
        let (mut tx, rx) = tokio::io::duplex(MIB);
        let part = d[from..to].to_vec();
        let writer = tokio::spawn(async move { tx.write_all(&part).await });
        let reader = tokio_util::io::ReaderStream::new(BrokenEnd(rx));
        let u = uri(d.len(), &format!("&offset={from}"));
        let (code, _) = call(env, 1, "PUT", u, Body::from_stream(reader)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        writer.await.unwrap().unwrap();
    }

    /// Liefert am Ende statt EOF einen Fehler
    struct BrokenEnd(tokio::io::DuplexStream);
    impl tokio::io::AsyncRead for BrokenEnd {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let res = std::pin::Pin::new(&mut self.0).poll_read(cx, buf);
            if matches!(res, std::task::Poll::Ready(Ok(()))) && buf.filled().len() == before {
                return std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()));
            }
            res
        }
    }

    #[tokio::test]
    async fn wiederaufnahme_nach_mehreren_abbruechen() {
        let env = Env::new(None);
        let d = data(260 * MIB + 123);
        assert_eq!(offset(&env, d.len()).await, 0);
        send_broken(&env, &d, 0, 150 * MIB).await;
        assert_eq!(env.used(), 0);

        let o = offset(&env, d.len()).await;
        assert_eq!(o, 150 * MIB - REWIND as usize);
        send_broken(&env, &d, o, 200 * MIB + 7).await;

        let o = offset(&env, d.len()).await;
        assert_eq!(o, 200 * MIB + 7 - REWIND as usize);
        let u = uri(d.len(), &format!("&offset={o}"));
        let (code, body) = call(&env, 1, "PUT", u, Body::from(d[o..].to_vec())).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(env.inbox(), ["a b.bin"]);
        assert!(std::fs::read(env.dir.join("inbox/a b.bin")).unwrap() == d);
        assert_eq!(env.used(), d.len() as i64);

        // Antwort verloren: Wiederholung erfährt „fertig", neuer Upload beginnt bei 0
        let (_, body) = call(&env, 1, "GET", uri(d.len(), "&retry=true"), Body::empty()).await;
        assert!(body.contains("\"done\":true"), "{body}");
        assert_eq!(offset(&env, d.len()).await, 0);
    }

    #[tokio::test]
    async fn teildatei_gilt_nur_fuer_eigenen_nutzer() {
        let env = Env::new(None);
        env.state.db.lock().unwrap().execute(
            "INSERT INTO users (id, username, password_hash, created_at) VALUES (2, 'b', '', 0)", [],
        ).unwrap();
        let d = data(120 * MIB);
        send_broken(&env, &d, 0, 110 * MIB).await;
        let (_, body) = call(&env, 2, "GET", uri(d.len(), ""), Body::empty()).await;
        assert!(body.contains("\"offset\":0"), "{body}");
        assert!(offset(&env, d.len()).await > 0);
    }

    #[tokio::test]
    async fn ungueltige_anfragen() {
        let env = Env::new(Some(MIB as i64));
        // Lücke
        let (code, _) = call(&env, 1, "PUT", uri(100, "&offset=50"), Body::from(vec![0; 50])).await;
        assert_eq!(code, StatusCode::CONFLICT);
        // Mehr Daten als angekündigt
        let (code, _) = call(&env, 1, "PUT", uri(10, ""), Body::from(vec![0; 11])).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        // Quota und Limit werden vor dem Senden gemeldet
        let (code, _) = call(&env, 1, "GET", uri(2 * MIB, ""), Body::empty()).await;
        assert_eq!(code, StatusCode::FORBIDDEN);
        let (code, _) = call(&env, 1, "GET", uri(env.state.max_upload + 1, ""), Body::empty()).await;
        assert_eq!(code, StatusCode::PAYLOAD_TOO_LARGE);
        // Kennung mit Pfadanteilen
        let u = "/resume/..%2F..%2Fx?name=a&size=1".to_string();
        let (code, _) = call(&env, 1, "PUT", u, Body::from("x")).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(env.used(), 0);
    }

    #[tokio::test]
    async fn cleanup_loescht_nur_alte_teildateien() {
        let env = Env::new(None);
        let old = std::time::SystemTime::now() - MAX_AGE - Duration::from_secs(60);
        for (name, is_old) in [(".resume-1-a.part", true), (".resume-1-b.part", false), ("alt.bin", true)] {
            let f = std::fs::File::create(env.dir.join("inbox").join(name)).unwrap();
            if is_old {
                f.set_modified(old).unwrap();
            }
        }
        cleanup_old(&env.state.data_dir);
        let mut files = env.inbox();
        files.sort();
        assert_eq!(files, [".resume-1-b.part", "alt.bin"]);
    }
}
