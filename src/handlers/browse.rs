// handlers/browse.rs — Verzeichnislisting und Datei-Metadaten

use crate::auth::{AppState, AuthUser};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    Extension,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

const VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "avi", "mov", "m4v", "ogv", "flv"];

fn is_video_file(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    VIDEO_EXTS.contains(&ext.as_str())
}

/// Ein Eintrag im Verzeichnislisting (Datei oder Unterverzeichnis)
#[derive(Serialize)]
struct Entry {
    name: String,
    is_dir: bool,
    is_video: bool,
    size: Option<u64>,
    size_human: String,
    modified: String,
    href: String,
}

/// Formatiert Bytes in menschenlesbare Form (KiB, MiB, GiB)
fn human_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;

    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Handler: GET /browse/*path
/// Zeigt den Inhalt eines Verzeichnisses als HTML-Seite an.
/// `path` ist relativ zu DATA_DIR; leerer Pfad zeigt das Wurzelverzeichnis.
pub async fn handler(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    path: Option<Path<String>>,
) -> Response {
    // Relativen Pfad aus URL extrahieren (leer = Wurzel)
    let rel_path = path.map(|p| p.0).unwrap_or_default();

    // Inbox: nur die Upload-Seite zeigen, nie den Inhalt. Unterpfade sind gesperrt.
    let is_inbox = rel_path.trim_end_matches('/') == "inbox";
    if !is_inbox && rel_path.starts_with("inbox/") {
        return (StatusCode::FORBIDDEN, "Kein Zugriff auf die Inbox").into_response();
    }

    // Absoluten, sicheren Pfad berechnen
    let abs_path = match safe_path(&state.data_dir, &rel_path) {
        Ok(p) => p,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "Ungültiger Pfad").into_response();
        }
    };

    // Prüfen ob Pfad existiert und ein Verzeichnis ist
    if !abs_path.is_dir() {
        return (StatusCode::NOT_FOUND, "Verzeichnis nicht gefunden").into_response();
    }

    // Verzeichnisinhalt lesen
    let mut entries: Vec<Entry> = Vec::new();

    let read_result = std::fs::read_dir(&abs_path);
    match read_result {
        _ if is_inbox => {} // Inhalt bleibt verborgen
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Lesefehler: {}", e),
            )
                .into_response();
        }
        Ok(iter) => {
            for entry in iter.flatten() {
                let metadata = match entry.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };

                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = metadata.is_dir();

                // Änderungsdatum formatieren
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| {
                        DateTime::<Utc>::from_timestamp(d.as_secs() as i64, 0)
                            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();

                let size = if is_dir { None } else { Some(metadata.len()) };
                let size_human = size.map(human_size).unwrap_or_default();
                let is_video = !is_dir && is_video_file(&name);

                // Link-Pfad zusammenbauen
                let href = if is_dir {
                    let sub = if rel_path.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", rel_path.trim_end_matches('/'), name)
                    };
                    format!("/browse/{}", sub)
                } else {
                    let file_path = if rel_path.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", rel_path.trim_end_matches('/'), name)
                    };
                    format!("/download/{}", file_path)
                };

                entries.push(Entry {
                    name,
                    is_dir,
                    is_video,
                    size,
                    size_human,
                    modified,
                    href,
                });
            }
        }
    }

    // Sortierung: Verzeichnisse zuerst, dann alphabetisch
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));

    // Zähler für Template (Dateien vs. Verzeichnisse)
    let dir_count = entries.iter().filter(|e| e.is_dir).count();
    let file_count = entries.len() - dir_count;

    // Breadcrumb-Navigation aus Pfad-Teilen erzeugen
    let breadcrumbs = build_breadcrumbs(&rel_path);

    // Upload-Zielpfad für das Formular
    let upload_path = if rel_path.is_empty() {
        "/upload/".to_string()
    } else {
        format!("/upload/{}/", rel_path.trim_end_matches('/'))
    };

    // Template rendern
    let tmpl = state.env.get_template("browse.html").unwrap();
    let ctx = minijinja::context! {
        username => auth_user.username,
        current_path => rel_path,
        entries => entries,
        breadcrumbs => breadcrumbs,
        upload_path => upload_path,
        dir_count => dir_count,
        file_count => file_count,
        is_inbox => is_inbox,
    };

    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Template-Fehler: {}", e),
        )
            .into_response(),
    }
}

/// Erzeugt einen sicheren absoluten Pfad unterhalb von `base_dir`.
/// Verhindert Path-Traversal (../../etc/passwd etc.).
pub fn safe_path(base_dir: &str, rel_path: &str) -> anyhow::Result<PathBuf> {
    let base = std::fs::canonicalize(base_dir)?;

    // Relativen Pfad bereinigen: keine ".." Komponenten erlauben
    let rel = PathBuf::from(rel_path);
    for component in rel.components() {
        use std::path::Component;
        match component {
            Component::Normal(_) => {}
            // Alles andere (ParentDir, RootDir, Prefix) ist verboten
            _ => anyhow::bail!("Ungültige Pfad-Komponente"),
        }
    }

    let joined = base.join(rel);

    // Nach dem Zusammenfügen nochmals canonicalize, um Symlink-Escapes zu verhindern
    // Falls Pfad noch nicht existiert, Eltern prüfen
    let canonical = if joined.exists() {
        std::fs::canonicalize(&joined)?
    } else {
        // Nicht-existierenden Pfad: Eltern muss im base liegen
        let parent = joined.parent().unwrap_or(&joined);
        let canon_parent = std::fs::canonicalize(parent)?;
        if !canon_parent.starts_with(&base) {
            anyhow::bail!("Pfad verlässt data_dir");
        }
        joined
    };

    // Sicherstellen dass der finale Pfad unter base_dir liegt
    if !canonical.starts_with(&base) {
        anyhow::bail!("Pfad verlässt data_dir");
    }

    Ok(canonical)
}

/// Baut Breadcrumb-Einträge für die Navigation (Name + URL).
#[derive(Serialize)]
pub struct Breadcrumb {
    pub label: String,
    pub href: String,
}

fn build_breadcrumbs(rel_path: &str) -> Vec<Breadcrumb> {
    let mut crumbs = vec![Breadcrumb {
        label: "Root".to_string(),
        href: "/browse/".to_string(),
    }];

    if rel_path.is_empty() {
        return crumbs;
    }

    let mut accumulated = String::new();
    for part in rel_path.split('/').filter(|s| !s.is_empty()) {
        if !accumulated.is_empty() {
            accumulated.push('/');
        }
        accumulated.push_str(part);
        crumbs.push(Breadcrumb {
            label: part.to_string(),
            href: format!("/browse/{}", accumulated),
        });
    }

    crumbs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::upload::tests::Env;

    #[tokio::test]
    async fn inbox_zeigt_upload_aber_keinen_inhalt() {
        let mut env = Env::new(None);
        std::fs::write(env.dir.join("inbox/geheim.bin"), b"x").unwrap();
        let mut templates = minijinja::Environment::new();
        templates.set_loader(minijinja::path_loader("templates"));
        env.state.env = std::sync::Arc::new(templates);

        let get = |path: &str| {
            let user = AuthUser { user_id: 1, username: "test".to_string() };
            let path = (!path.is_empty()).then(|| Path(path.to_string()));
            handler(State(env.state.clone()), Extension(user), path)
        };
        for path in ["", "inbox", "inbox/"] {
            let res = get(path).await;
            assert_eq!(res.status(), StatusCode::OK);
            let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
            // MiniJinja escaped "/" in Attributen
            let html = String::from_utf8(body.to_vec()).unwrap().replace("&#x2f;", "/");
            assert!(html.contains("upload-form"));
            assert!(!html.contains("geheim"));
            assert_eq!(html.contains("DROP ZONE"), !path.is_empty());
            assert_eq!(html.contains("/browse/inbox"), path.is_empty());
        }
        assert_eq!(get("inbox/geheim.bin").await.status(), StatusCode::FORBIDDEN);
    }
}
