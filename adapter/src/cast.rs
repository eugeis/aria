//! Google Cast (play-on-speaker) — drive a Google Home speaker via the Cast v2
//! protocol. Reuses the /stream/{token} pipeline: issue a token, hand the
//! speaker the stream URL, tell it to load+play. A Google Home speaker has no
//! Alexa-style AudioPlayer, so Cast is its playback path.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use aria_audio::{Format, StreamSource};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::state::AppState;
use crate::web::{denied, authorized};

/// How long to wait for mDNS responders when listing / casting.
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(4);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dl/cast/devices", get(handle_devices))
        .route("/dl/cast", post(handle_cast))
}

/// List the Google Cast devices on the LAN (read-only; works even when casting
/// is disabled, so setup can find the speaker's name to pin).
async fn handle_devices(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if authorized(&state.cfg, &headers).is_none() {
        return denied();
    }
    let mut note: Option<String> = None;
    let mut devs = match aria_cast::discover(DISCOVER_TIMEOUT).await {
        Ok(d) => d,
        Err(e) => {
            note = Some(e.to_string());
            Vec::new()
        }
    };
    for p in state.cfg.cast.pinned.iter() {
        if let Ok(addr) = p.addr.parse::<SocketAddr>() {
            if !devs.iter().any(|d| d.addr == addr) {
                devs.push(aria_cast::CastTarget {
                    name: p.name.clone(),
                    friendly: p.name.clone(),
                    model: "pinned".into(),
                    addr,
                });
            }
        }
    }
    Json(json!({
        "ok": true,
        "devices": devs.iter().map(|d| json!({
            "name": d.name,
            "friendly": d.friendly,
            "model": d.model,
            "addr": d.addr.to_string(),
        })).collect::<Vec<_>>(),
        "note": note,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct CastBody {
    track_id: u64,
    device: Option<String>,
}

/// Cast a library track to a Google Home speaker.
async fn handle_cast(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Json<CastBody>,
) -> Response {
    if authorized(&state.cfg, &headers).is_none() {
        return denied();
    }
    if !state.cfg.cast.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "cast is disabled in config ([cast].enabled)" })),
        )
            .into_response();
    }
    match cast_track(&state, body.track_id, body.device.as_deref()).await {
        Ok(t) => Json(json!({
            "ok": true,
            "device": t.friendly,
            "model": t.model,
            "addr": t.addr.to_string(),
        }))
        .into_response(),
        Err(e) => Json(json!({ "ok": false, "error": e })).into_response(),
    }
}

pub(crate) async fn cast_track(
    state: &AppState,
    track_id: u64,
    device: Option<&str>,
) -> Result<aria_cast::CastTarget, String> {
    let (title, artist, album, path, format, bitrate, playable) = {
        let lib = state.library.read().unwrap();
        let t = lib.get(track_id).ok_or_else(|| "track not found".to_string())?;
        (
            t.title.clone(),
            t.artist.clone(),
            t.album.clone(),
            t.path.clone(),
            t.format,
            t.avg_bitrate_kbps,
            t.playable,
        )
    };
    if !playable {
        return Err("track is not in a cast-playable format".to_string());
    }
    let content_type = match format {
        Format::Mp3 => "audio/mpeg",
        Format::Aac => "audio/aac",
        Format::Flac => "audio/flac",
    };
    let token = state.registry.issue(
        "cast",
        StreamSource::File {
            track_id,
            path,
            format,
            offset_ms: 0,
            avg_bitrate_kbps: bitrate,
            title: title.clone(),
            artist: artist.clone(),
        },
    );
    let url = aria_cast::stream_url(state.cfg.cast_base_url(), &token);
    let pin = device.map(str::to_string).or_else(|| state.cfg.cast.device.clone());
    aria_cast::CastSession::play_on(
        pin.as_deref(),
        DISCOVER_TIMEOUT,
        &url,
        content_type,
        &title,
        &artist,
        &album,
    )
    .await
    .map_err(|e| e.to_string())
}

/// Cast an internet-radio stream directly to the speaker (no library token).
pub(crate) async fn cast_radio(state: &AppState, url: &str, name: &str) -> Result<String, String> {
    if !state.cfg.cast.enabled {
        return Err("cast is disabled in config".to_string());
    }
    let pin = state.cfg.cast.device.clone();
    let target = aria_cast::resolve(pin.as_deref(), DISCOVER_TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    let mut session = aria_cast::CastSession::connect(target.addr)
        .await
        .map_err(|e| e.to_string())?;
    session
        .play_stream(url, "audio/mpeg", name, name)
        .await
        .map_err(|e| e.to_string())?;
    Ok(target.friendly)
}

/// Send a transport command (pause/resume/stop) to the current speaker.
pub(crate) async fn cast_command(state: &AppState, cmd: &str) -> Result<String, String> {
    if !state.cfg.cast.enabled {
        return Err("cast is disabled in config".to_string());
    }
    let pin = state.cfg.cast.device.clone();
    let target = aria_cast::resolve(pin.as_deref(), DISCOVER_TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    let mut session = aria_cast::CastSession::connect(target.addr)
        .await
        .map_err(|e| e.to_string())?;
    let r = match cmd {
        "pause" => session.pause().await,
        "resume" | "play" => session.resume().await,
        "stop" => session.stop().await,
        other => return Err(format!("unknown cast command: {other}")),
    };
    r.map_err(|e| e.to_string())?;
    Ok(target.friendly)
}
