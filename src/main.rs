// main.rs — Einstiegspunkt: CLI-Parsing, Server-Start, Nutzer-Verwaltung

mod auth;
mod db;
mod handlers;
mod quota;

use anyhow::{Context, Result};
use auth::{hash_password, AppState, AuthUser};
use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{any, get, post},
    Extension, Form, Router,
};
use clap::{Parser, Subcommand};
use minijinja::Environment;
use std::sync::{Arc, Mutex};

/// Standard-Limit pro Upload-Request: 50 GiB (überschreibbar via HTTPBOX_MAX_UPLOAD)
const DEFAULT_MAX_UPLOAD: usize = 50 * 1024 * 1024 * 1024;

// ─── CLI-Definitionen ────────────────────────────────────────────────────────

/// httpbox — Datei-Upload/Download-Portal
#[derive(Parser)]
#[command(name = "httpbox", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// HTTP-Server starten
    Serve,
    /// Neuen Nutzer anlegen
    Adduser {
        username: String,
        password: String,
    },
    /// Alle Nutzer auflisten
    Listusers,
    /// Download/Upload-Quota eines Nutzers setzen (0 = unbegrenzt)
    Setquota {
        username: String,
        /// Quota in Bytes pro Monat (0 = unbegrenzt)
        bytes: u64,
    },
    /// Passwort eines Nutzers ändern
    Setpassword {
        username: String,
        password: String,
    },
    /// Nutzer löschen
    Deluser {
        username: String,
    },
    /// Message-Board anlegen
    Createboard {
        name: String,
        #[arg(default_value = "")]
        description: String,
    },
}

// ─── Main ────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    // .env-Datei laden wenn vorhanden (ignoriert Fehler wenn keine .env existiert)
    let _ = dotenvy::dotenv();

    let cli = Cli::parse();

    // Konfiguration aus Umgebungsvariablen
    let db_path = std::env::var("HTTPBOX_DB").unwrap_or_else(|_| "httpbox.db".to_string());
    let data_dir = std::env::var("HTTPBOX_DATA_DIR").unwrap_or_else(|_| "files".to_string());
    let port: u16 = std::env::var("HTTPBOX_PORT")
        .unwrap_or_else(|_| "3000".to_string())
        .parse()
        .unwrap_or(3000);

    match cli.command {
        Commands::Serve => {
            let max_upload = match std::env::var("HTTPBOX_MAX_UPLOAD") {
                Ok(v) => v
                    .trim()
                    .parse()
                    .context("HTTPBOX_MAX_UPLOAD muss eine Zahl in Bytes sein")?,
                Err(_) => DEFAULT_MAX_UPLOAD,
            };
            serve(db_path, data_dir, port, max_upload).await?
        }
        Commands::Adduser { username, password } => cmd_adduser(&db_path, &username, &password)?,
        Commands::Listusers => cmd_listusers(&db_path)?,
        Commands::Setpassword { username, password } => cmd_setpassword(&db_path, &username, &password)?,
        Commands::Setquota { username, bytes } => cmd_setquota(&db_path, &username, bytes)?,
        Commands::Deluser { username } => cmd_deluser(&db_path, &username)?,
        Commands::Createboard { name, description } => cmd_createboard(&db_path, &name, &description)?,
    }

    Ok(())
}

// ─── Server ──────────────────────────────────────────────────────────────────

async fn serve(db_path: String, data_dir: String, port: u16, max_upload: usize) -> Result<()> {
    // Dateiverzeichnis anlegen falls nicht vorhanden
    std::fs::create_dir_all(&data_dir)?;

    // Datenbankverbindung aufbauen und Schema initialisieren
    let conn = db::open(&db_path)?;

    // Template-Engine konfigurieren (Templates aus dem "templates/"-Verzeichnis)
    let mut env = Environment::new();
    env.set_loader(minijinja::path_loader("templates"));

    let cleanup_dir = data_dir.clone();
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        data_dir,
        env: Arc::new(env),
        max_upload,
    };

    // Routen definieren
    let protected = Router::new()
        .route("/", get(home_handler))
        .route("/browse", get(|| async { Redirect::to("/browse/") }))
        .route("/browse/", get(handlers::browse::handler))
        .route("/browse/*path", get(handlers::browse::handler))
        .route("/download/*path", get(handlers::download::handler))
        .route(
            "/upload/",
            post(handlers::upload::handler).layer(DefaultBodyLimit::max(max_upload)),
        )
        .route(
            "/upload/*path",
            post(handlers::upload::handler).layer(DefaultBodyLimit::max(max_upload)),
        )
        .route(
            "/resume/:id",
            get(handlers::resume::status).put(handlers::resume::receive),
        )
        .route("/account/password", get(handlers::account::get_handler))
        .route("/account/password", post(handlers::account::post_handler))
        .route("/logout", post(logout_handler))
        .route("/board/", get(handlers::board::board_list))
        .route("/board/:board_id/", get(handlers::board::thread_list))
        .route("/board/:board_id/new", post(handlers::board::thread_new))
        .route("/board/:board_id/thread/:thread_id", get(handlers::board::thread_view))
        .route("/board/:board_id/thread/:thread_id/reply", post(handlers::board::reply_post))
        .route("/video/*path", get(handlers::video::video_player))
        .route("/stream/*path", get(handlers::video::video_stream))
        .route("/info/*path", get(handlers::info::video_info))
        // Auth-Middleware für alle obigen Routen
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    let webdav = Router::new()
        .route("/webdav", any(handlers::webdav::handler))
        .route("/webdav/", any(handlers::webdav::handler))
        .route("/webdav/*path", any(handlers::webdav::handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_basic_auth,
        ));

    let app = Router::new()
        .route("/login", get(login_get))
        .route("/login", post(login_post))
        .merge(protected)
        .merge(webdav)
        .with_state(state);

    let addr = format!("127.0.0.1:{}", port);
    println!("httpbox läuft auf http://{}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Erst nach dem Bind: so kann keine zweite Instanz laufende Uploads löschen
    handlers::upload::cleanup_stale(&cleanup_dir);
    handlers::resume::cleanup_old(&cleanup_dir);

    axum::serve(listener, app).await?;

    Ok(())
}

// ─── Login-Handler ────────────────────────────────────────────────────────────

/// GET / — Hauptmenü mit Links zu Board und Files
async fn home_handler(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
) -> Response {
    let tmpl = state.env.get_template("home.html").unwrap();
    let ctx = minijinja::context! { username => auth_user.username };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// GET /login — Login-Formular anzeigen
async fn login_get(State(state): State<AppState>) -> Response {
    render_login(&state, None)
}

/// Formular-Daten für POST /login
#[derive(serde::Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

/// POST /login — Credentials prüfen und Session-Cookie setzen
async fn login_post(
    State(state): State<AppState>,
    Form(form): Form<LoginForm>,
) -> Response {
    let result = {
        let db = state.db.lock().unwrap();
        auth::verify_login(&db, &form.username, &form.password)
    };

    match result {
        Ok(Some(user_id)) => {
            // Session-Token erzeugen
            let token = {
                let db = state.db.lock().unwrap();
                auth::create_session(&db, user_id).unwrap()
            };

            // Cookie setzen: HttpOnly, SameSite=Lax, 12 Stunden gültig
            axum::response::Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header("location", "/")
                .header(
                    "set-cookie",
                    format!(
                        "session={}; HttpOnly; Secure; SameSite=Lax; Max-Age=43200; Path=/",
                        token
                    ),
                )
                .body(axum::body::Body::empty())
                .unwrap()
        }
        Ok(None) => render_login(&state, Some("Ungültiger Benutzername oder Passwort")),
        Err(e) => render_login(&state, Some(&format!("Fehler: {}", e))),
    }
}

/// Login-Template rendern (mit optionaler Fehlermeldung)
fn render_login(state: &AppState, error: Option<&str>) -> Response {
    let tmpl = state.env.get_template("login.html").unwrap();
    let ctx = minijinja::context! { error => error };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ─── Logout-Handler ───────────────────────────────────────────────────────────

/// POST /logout — Session löschen und Cookie löschen
async fn logout_handler(
    State(state): State<AppState>,
    Extension(token): Extension<auth::SessionToken>,
) -> Response {
    {
        let db = state.db.lock().unwrap();
        let _ = auth::delete_session(&db, &token.0);
    }

    // Cookie durch leeren Cookie mit Max-Age=0 löschen
    axum::response::Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header("location", "/login")
        .header(
            "set-cookie",
            "session=; HttpOnly; SameSite=Lax; Max-Age=0; Path=/",
        )
        .body(axum::body::Body::empty())
        .unwrap()
}

// ─── CLI-Kommandos ────────────────────────────────────────────────────────────

/// Neuen Nutzer anlegen
fn cmd_adduser(db_path: &str, username: &str, password: &str) -> Result<()> {
    let conn = db::open(db_path)?;
    let hash = hash_password(password);
    let now = chrono::Utc::now().timestamp();

    conn.execute(
        "INSERT INTO users (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![username, hash, now],
    )?;

    println!("Nutzer '{}' angelegt.", username);
    Ok(())
}

/// Alle Nutzer tabellarisch auflisten
fn cmd_listusers(db_path: &str) -> Result<()> {
    let conn = db::open(db_path)?;

    let mut stmt = conn.prepare(
        "SELECT username, quota_bytes,
                datetime(created_at, 'unixepoch') as created
         FROM users ORDER BY username",
    )?;

    println!("{:<20} {:<15} {}", "Username", "Quota (Bytes)", "Erstellt");
    println!("{}", "-".repeat(55));

    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    for row in rows {
        let (username, quota, created) = row?;
        let quota_str = match quota {
            None => "unbegrenzt".to_string(),
            Some(b) => b.to_string(),
        };
        println!("{:<20} {:<15} {}", username, quota_str, created);
    }

    Ok(())
}

/// Passwort eines Nutzers ändern
fn cmd_setpassword(db_path: &str, username: &str, password: &str) -> Result<()> {
    let conn = db::open(db_path)?;
    let hash = hash_password(password);

    let changed = conn.execute(
        "UPDATE users SET password_hash = ?1 WHERE username = ?2",
        rusqlite::params![hash, username],
    )?;

    if changed == 0 {
        println!("Nutzer '{}' nicht gefunden.", username);
    } else {
        println!("Passwort für '{}' geändert.", username);
    }
    Ok(())
}

/// Quota eines Nutzers setzen (0 = NULL = unbegrenzt)
fn cmd_setquota(db_path: &str, username: &str, bytes: u64) -> Result<()> {
    let conn = db::open(db_path)?;

    // 0 Bytes = NULL (unbegrenzt)
    let quota: Option<i64> = if bytes == 0 { None } else { Some(bytes as i64) };

    let changed = conn.execute(
        "UPDATE users SET quota_bytes = ?1 WHERE username = ?2",
        rusqlite::params![quota, username],
    )?;

    if changed == 0 {
        println!("Nutzer '{}' nicht gefunden.", username);
    } else {
        match quota {
            None => println!("Quota für '{}' auf unbegrenzt gesetzt.", username),
            Some(b) => println!("Quota für '{}' auf {} Byte/Monat gesetzt.", username, b),
        }
    }

    Ok(())
}

/// Message-Board anlegen
fn cmd_createboard(db_path: &str, name: &str, description: &str) -> Result<()> {
    let conn = db::open(db_path)?;
    let now = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO boards (name, description, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![name, description, now],
    )?;
    println!("Board '{}' angelegt.", name);
    Ok(())
}

/// Nutzer löschen (Sessions und Quota-Einträge werden via CASCADE gelöscht)
fn cmd_deluser(db_path: &str, username: &str) -> Result<()> {
    let conn = db::open(db_path)?;

    let changed = conn.execute(
        "DELETE FROM users WHERE username = ?1",
        rusqlite::params![username],
    )?;

    if changed == 0 {
        println!("Nutzer '{}' nicht gefunden.", username);
    } else {
        println!("Nutzer '{}' gelöscht.", username);
    }

    Ok(())
}
