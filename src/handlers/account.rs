// handlers/account.rs — Passwort-Änderung

use crate::auth::{hash_password, AppState, AuthUser};
use axum::{
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    Extension, Form,
};

#[derive(serde::Deserialize)]
pub struct ChangePasswordForm {
    current_password: String,
    new_password: String,
    confirm_password: String,
}

pub async fn get_handler(
    State(state): State<AppState>,
    Extension(_auth_user): Extension<AuthUser>,
) -> Response {
    render(&state, None, None)
}

pub async fn post_handler(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Form(form): Form<ChangePasswordForm>,
) -> Response {
    if form.new_password != form.confirm_password {
        return render(&state, Some("Neues Passwort und Bestätigung stimmen nicht überein"), None);
    }
    if form.new_password.len() < 6 {
        return render(&state, Some("Passwort muss mindestens 6 Zeichen lang sein"), None);
    }

    let current_hash = hash_password(&form.current_password);
    let new_hash = hash_password(&form.new_password);

    let result = {
        let db = state.db.lock().unwrap();
        let ok: bool = db
            .query_row(
                "SELECT 1 FROM users WHERE id = ?1 AND password_hash = ?2",
                rusqlite::params![auth_user.user_id, current_hash],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if !ok {
            return render(&state, Some("Aktuelles Passwort falsch"), None);
        }

        db.execute(
            "UPDATE users SET password_hash = ?1 WHERE id = ?2",
            rusqlite::params![new_hash, auth_user.user_id],
        )
    };

    match result {
        Ok(_) => render(&state, None, Some("Passwort erfolgreich geändert")),
        Err(e) => render(&state, Some(&format!("Fehler: {}", e)), None),
    }
}

fn render(state: &AppState, error: Option<&str>, success: Option<&str>) -> Response {
    let tmpl = state.env.get_template("changepassword.html").unwrap();
    let ctx = minijinja::context! { error => error, success => success };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
