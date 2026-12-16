// handlers/board.rs — Message Board: Board-Liste, Thread-Liste, Thread-Ansicht, Antworten

use crate::auth::{AppState, AuthUser};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
    Extension, Form,
};
use chrono::{DateTime, Utc};
use serde::Serialize;

fn fmt_ts(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

// ─── Board-Liste ──────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct BoardEntry {
    id: i64,
    name: String,
    description: String,
    thread_count: i64,
    post_count: i64,
    last_post: String,
}

pub async fn board_list(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
) -> Response {
    let boards = {
        let db = state.db.lock().unwrap();
        let mut stmt = db
            .prepare(
                "SELECT b.id, b.name, b.description,
                        (SELECT COUNT(*) FROM posts WHERE board_id = b.id AND parent_id IS NULL),
                        (SELECT COUNT(*) FROM posts WHERE board_id = b.id),
                        (SELECT MAX(created_at) FROM posts WHERE board_id = b.id)
                 FROM boards b ORDER BY b.name",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok(BoardEntry {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                thread_count: row.get(3)?,
                post_count: row.get(4)?,
                last_post: row
                    .get::<_, Option<i64>>(5)?
                    .map(fmt_ts)
                    .unwrap_or_else(|| "—".to_string()),
            })
        })
        .unwrap()
        .flatten()
        .collect::<Vec<_>>()
    };

    let tmpl = state.env.get_template("board_list.html").unwrap();
    let ctx = minijinja::context! { username => auth_user.username, boards => boards };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ─── Thread-Liste eines Boards ────────────────────────────────────────────────

#[derive(Serialize)]
struct ThreadEntry {
    id: i64,
    subject: String,
    author: String,
    created_at: String,
    reply_count: i64,
    last_reply: String,
}

pub async fn thread_list(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path(board_id): Path<i64>,
) -> Response {
    let (board_name, board_desc, threads) = {
        let db = state.db.lock().unwrap();

        let board: Option<(String, String)> = db
            .query_row(
                "SELECT name, description FROM boards WHERE id = ?1",
                rusqlite::params![board_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();

        let (board_name, board_desc) = match board {
            Some(b) => b,
            None => return (StatusCode::NOT_FOUND, "Board nicht gefunden").into_response(),
        };

        let mut stmt = db
            .prepare(
                "SELECT p.id, p.subject, u.username, p.created_at,
                        (SELECT COUNT(*) FROM posts r WHERE r.parent_id = p.id),
                        (SELECT MAX(r.created_at) FROM posts r WHERE r.parent_id = p.id)
                 FROM posts p JOIN users u ON u.id = p.user_id
                 WHERE p.board_id = ?1 AND p.parent_id IS NULL
                 ORDER BY COALESCE(
                     (SELECT MAX(r.created_at) FROM posts r WHERE r.parent_id = p.id),
                     p.created_at
                 ) DESC",
            )
            .unwrap();

        let threads = stmt
            .query_map(rusqlite::params![board_id], |row| {
                Ok(ThreadEntry {
                    id: row.get(0)?,
                    subject: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    author: row.get(2)?,
                    created_at: fmt_ts(row.get(3)?),
                    reply_count: row.get(4)?,
                    last_reply: row
                        .get::<_, Option<i64>>(5)?
                        .map(fmt_ts)
                        .unwrap_or_else(|| "—".to_string()),
                })
            })
            .unwrap()
            .flatten()
            .collect::<Vec<_>>();

        (board_name, board_desc, threads)
    };

    let tmpl = state.env.get_template("thread_list.html").unwrap();
    let ctx = minijinja::context! {
        username => auth_user.username,
        board_id => board_id,
        board_name => board_name,
        board_desc => board_desc,
        threads => threads,
    };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ─── Thread-Ansicht mit Replies ───────────────────────────────────────────────

#[derive(Serialize)]
struct PostEntry {
    id: i64,
    author: String,
    created_at: String,
    body: String,
}

pub async fn thread_view(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path((board_id, thread_id)): Path<(i64, i64)>,
) -> Response {
    let (board_name, thread_subject, op, replies) = {
        let db = state.db.lock().unwrap();

        let board_name: Option<String> = db
            .query_row(
                "SELECT name FROM boards WHERE id = ?1",
                rusqlite::params![board_id],
                |row| row.get(0),
            )
            .ok();

        let board_name = match board_name {
            Some(n) => n,
            None => return (StatusCode::NOT_FOUND, "Board nicht gefunden").into_response(),
        };

        let op_row = db.query_row(
            "SELECT p.id, p.subject, p.body, u.username, p.created_at
             FROM posts p JOIN users u ON u.id = p.user_id
             WHERE p.id = ?1 AND p.board_id = ?2 AND p.parent_id IS NULL",
            rusqlite::params![thread_id, board_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        );

        let (op_id, thread_subject, op_body, op_author, op_ts) = match op_row {
            Ok(r) => r,
            Err(_) => return (StatusCode::NOT_FOUND, "Thread nicht gefunden").into_response(),
        };

        let op = PostEntry {
            id: op_id,
            author: op_author,
            created_at: fmt_ts(op_ts),
            body: op_body,
        };

        let mut stmt = db
            .prepare(
                "SELECT p.id, p.body, u.username, p.created_at
                 FROM posts p JOIN users u ON u.id = p.user_id
                 WHERE p.parent_id = ?1 ORDER BY p.created_at ASC",
            )
            .unwrap();

        let replies = stmt
            .query_map(rusqlite::params![thread_id], |row| {
                Ok(PostEntry {
                    id: row.get(0)?,
                    body: row.get(1)?,
                    author: row.get(2)?,
                    created_at: fmt_ts(row.get(3)?),
                })
            })
            .unwrap()
            .flatten()
            .collect::<Vec<_>>();

        (board_name, thread_subject, op, replies)
    };

    let tmpl = state.env.get_template("thread.html").unwrap();
    let ctx = minijinja::context! {
        username => auth_user.username,
        board_id => board_id,
        board_name => board_name,
        thread_id => thread_id,
        thread_subject => thread_subject,
        op => op,
        replies => replies,
    };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ─── Neuen Thread anlegen ─────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
pub struct NewThreadForm {
    subject: String,
    body: String,
}

pub async fn thread_new(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path(board_id): Path<i64>,
    Form(form): Form<NewThreadForm>,
) -> Response {
    let subject = form.subject.trim().to_string();
    let body = form.body.trim().to_string();

    if subject.is_empty() || body.is_empty() {
        return (StatusCode::BAD_REQUEST, "Betreff und Text sind Pflichtfelder").into_response();
    }

    let now = chrono::Utc::now().timestamp();

    let thread_id = {
        let db = state.db.lock().unwrap();

        let exists: bool = db
            .query_row(
                "SELECT 1 FROM boards WHERE id = ?1",
                rusqlite::params![board_id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if !exists {
            return (StatusCode::NOT_FOUND, "Board nicht gefunden").into_response();
        }

        db.execute(
            "INSERT INTO posts (board_id, user_id, parent_id, subject, body, created_at)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5)",
            rusqlite::params![board_id, auth_user.user_id, subject, body, now],
        )
        .unwrap();

        db.last_insert_rowid()
    };

    Redirect::to(&format!("/board/{}/thread/{}", board_id, thread_id)).into_response()
}

// ─── Reply posten ─────────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
pub struct ReplyForm {
    body: String,
}

pub async fn reply_post(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path((board_id, thread_id)): Path<(i64, i64)>,
    Form(form): Form<ReplyForm>,
) -> Response {
    let body = form.body.trim().to_string();

    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "Nachricht darf nicht leer sein").into_response();
    }

    let now = chrono::Utc::now().timestamp();

    {
        let db = state.db.lock().unwrap();

        let exists: bool = db
            .query_row(
                "SELECT 1 FROM posts WHERE id = ?1 AND board_id = ?2 AND parent_id IS NULL",
                rusqlite::params![thread_id, board_id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if !exists {
            return (StatusCode::NOT_FOUND, "Thread nicht gefunden").into_response();
        }

        db.execute(
            "INSERT INTO posts (board_id, user_id, parent_id, subject, body, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
            rusqlite::params![board_id, auth_user.user_id, thread_id, body, now],
        )
        .unwrap();
    }

    Redirect::to(&format!("/board/{}/thread/{}", board_id, thread_id)).into_response()
}
