// handlers/info.rs — Video-Metadaten via ffprobe

use crate::auth::{AppState, AuthUser};
use crate::handlers::browse::safe_path;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    Extension,
};
use serde::Serialize;
use std::process::Command;

const VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "avi", "mov", "m4v", "ogv", "flv"];

fn is_video(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
    VIDEO_EXTS.contains(&ext.as_str())
}

fn human_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB { format!("{:.2} GiB", bytes as f64 / GIB as f64) }
    else if bytes >= MIB { format!("{:.1} MiB", bytes as f64 / MIB as f64) }
    else if bytes >= KIB { format!("{:.1} KiB", bytes as f64 / KIB as f64) }
    else { format!("{} B", bytes) }
}

fn fmt_duration(secs: f64) -> String {
    let total = secs as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 { format!("{:02}:{:02}:{:02}", h, m, s) }
    else { format!("{:02}:{:02}", m, s) }
}

fn fmt_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 { format!("{:.1} Mb/s", bps as f64 / 1_000_000.0) }
    else if bps >= 1_000 { format!("{} kb/s", bps / 1_000) }
    else { format!("{} b/s", bps) }
}

#[derive(Serialize)]
pub struct VideoStream {
    pub codec: String,
    pub resolution: String,
    pub framerate: String,
    pub bitrate: String,
    pub color: String,
}

#[derive(Serialize)]
pub struct AudioStream {
    pub index: usize,
    pub codec: String,
    pub channels: String,
    pub language: String,
    pub bitrate: String,
    pub title: String,
}

#[derive(Serialize)]
pub struct SubStream {
    pub index: usize,
    pub codec: String,
    pub language: String,
    pub title: String,
}

#[derive(Serialize)]
pub struct VideoInfo {
    pub filename: String,
    pub file_size: String,
    pub duration: String,
    pub overall_bitrate: String,
    pub video: Option<VideoStream>,
    pub audio: Vec<AudioStream>,
    pub subtitles: Vec<SubStream>,
    pub ffprobe_ok: bool,
}

fn run_ffprobe(path: &std::path::Path) -> Option<serde_json::Value> {
    let out = Command::new("ffprobe")
        .args([
            "-v", "quiet",
            "-print_format", "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .ok()?;

    if !out.status.success() { return None; }
    serde_json::from_slice(&out.stdout).ok()
}

fn parse_info(path: &std::path::Path) -> VideoInfo {
    let filename = path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();

    let file_size = std::fs::metadata(path)
        .map(|m| human_size(m.len()))
        .unwrap_or_default();

    let json = match run_ffprobe(path) {
        Some(j) => j,
        None => return VideoInfo {
            filename,
            file_size,
            duration: String::new(),
            overall_bitrate: String::new(),
            video: None,
            audio: vec![],
            subtitles: vec![],
            ffprobe_ok: false,
        },
    };

    let fmt = &json["format"];

    let duration = fmt["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .map(fmt_duration)
        .unwrap_or_default();

    let overall_bitrate = fmt["bit_rate"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .map(fmt_bitrate)
        .unwrap_or_default();

    let mut video: Option<VideoStream> = None;
    let mut audio: Vec<AudioStream> = vec![];
    let mut subtitles: Vec<SubStream> = vec![];

    if let Some(streams) = json["streams"].as_array() {
        for s in streams {
            let codec_type = s["codec_type"].as_str().unwrap_or("");
            let codec = s["codec_name"].as_str().unwrap_or("?").to_uppercase();
            let tags = &s["tags"];
            let lang = tags["language"].as_str()
                .or_else(|| tags["LANGUAGE"].as_str())
                .unwrap_or("?")
                .to_uppercase();
            let title = tags["title"].as_str()
                .or_else(|| tags["TITLE"].as_str())
                .unwrap_or("")
                .to_string();
            let bitrate = s["bit_rate"].as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .map(fmt_bitrate)
                .unwrap_or_default();

            match codec_type {
                "video" if video.is_none() => {
                    let w = s["width"].as_u64().unwrap_or(0);
                    let h = s["height"].as_u64().unwrap_or(0);
                    let resolution = if w > 0 { format!("{}×{}", w, h) } else { String::new() };

                    let framerate = s["r_frame_rate"].as_str()
                        .and_then(|r| {
                            let parts: Vec<u64> = r.split('/').filter_map(|x| x.parse().ok()).collect();
                            if parts.len() == 2 && parts[1] > 0 {
                                Some(format!("{:.2} fps", parts[0] as f64 / parts[1] as f64))
                            } else { None }
                        })
                        .unwrap_or_default();

                    let color = s["pix_fmt"].as_str().unwrap_or("").to_string();

                    video = Some(VideoStream { codec, resolution, framerate, bitrate, color });
                }
                "audio" => {
                    let channels = match s["channels"].as_u64().unwrap_or(0) {
                        1 => "Mono".to_string(),
                        2 => "Stereo".to_string(),
                        6 => "5.1".to_string(),
                        8 => "7.1".to_string(),
                        n => format!("{} ch", n),
                    };
                    audio.push(AudioStream {
                        index: audio.len() + 1,
                        codec,
                        channels,
                        language: lang,
                        bitrate,
                        title,
                    });
                }
                "subtitle" => {
                    subtitles.push(SubStream {
                        index: subtitles.len() + 1,
                        codec,
                        language: lang,
                        title,
                    });
                }
                _ => {}
            }
        }
    }

    VideoInfo { filename, file_size, duration, overall_bitrate, video, audio, subtitles, ffprobe_ok: true }
}

// ─── GET /info/*path ──────────────────────────────────────────────────────────

pub async fn video_info(
    State(state): State<AppState>,
    Extension(auth_user): Extension<AuthUser>,
    Path(rel_path): Path<String>,
) -> Response {
    if rel_path.starts_with("inbox/") || rel_path == "inbox" {
        return (StatusCode::FORBIDDEN, "Kein Zugriff").into_response();
    }

    let abs_path = match safe_path(&state.data_dir, &rel_path) {
        Ok(p) => p,
        Err(_) => return (StatusCode::BAD_REQUEST, "Ungültiger Pfad").into_response(),
    };

    if !abs_path.is_file() {
        return (StatusCode::NOT_FOUND, "Datei nicht gefunden").into_response();
    }

    let filename = abs_path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    if !is_video(&filename) {
        return (StatusCode::BAD_REQUEST, "Keine Videodatei").into_response();
    }

    let info = tokio::task::spawn_blocking(move || parse_info(&abs_path))
        .await
        .unwrap_or_else(|_| VideoInfo {
            filename: filename.clone(),
            file_size: String::new(),
            duration: String::new(),
            overall_bitrate: String::new(),
            video: None, audio: vec![], subtitles: vec![],
            ffprobe_ok: false,
        });

    let tmpl = state.env.get_template("video_info.html").unwrap();
    let ctx = minijinja::context! {
        username => auth_user.username,
        rel_path => rel_path,
        info => info,
    };
    match tmpl.render(ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
