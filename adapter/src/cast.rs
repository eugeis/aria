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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::AppState;
use crate::web::{authorized, denied};

/// How long to wait for mDNS responders when listing / casting.
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(4);

/// Roles that may control the speakers. `admin`/`super-admin` always can;
/// `caster` is the ADR 0170 capability role an admin grants to a household
/// member (e.g. anna) without making them admin.
const CAST_ROLES: &[&str] = &["admin", "super-admin", "caster"];

/// The brain's runtime IAM store (shared `/data` hostPath). The adapter reads
/// a user's FULL role list from here so `caster` works regardless of role
/// order or group membership — the JWT only carries the primary role.
fn iam_state_path() -> String {
    std::env::var("ARIA_IAM_STATE")
        .or_else(|_| std::env::var("MOAIC_IAM_STATE"))
        .unwrap_or_else(|_| "/data/iam-state.json".into())
}

/// Effective roles for `sub` (direct + via groups) from a parsed IAM state
/// document. Pure over the value so the grant logic is unit-testable.
fn roles_from_iam(sub: &str, v: &Value) -> Vec<String> {
    let groups = v.get("groups").and_then(|g| g.as_object());
    let Some(user) = v.get("users").and_then(|u| u.as_object()).and_then(|m| {
        m.values()
            .find(|u| u.get("username").and_then(|x| x.as_str()) == Some(sub))
    }) else {
        return Vec::new();
    };
    let mut roles: Vec<String> = user
        .get("roles")
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if let Some(gids) = user.get("groups").and_then(|g| g.as_array()) {
        for gid_val in gids {
            let Some(gid) = gid_val.as_str() else {
                continue;
            };
            if let Some(group) = groups.and_then(|m| m.get(gid)) {
                if let Some(gr) = group.get("roles").and_then(|r| r.as_array()) {
                    roles.extend(gr.iter().filter_map(|r| r.as_str().map(String::from)));
                }
            }
        }
    }
    roles
}

/// A user's effective roles from the IAM store at `path`, or None if the file
/// is unreadable / unparseable.
fn effective_roles_at(sub: &str, path: &str) -> Option<Vec<String>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    Some(roles_from_iam(sub, &v))
}

/// A user's effective roles from the configured IAM store.
fn effective_roles(sub: &str) -> Option<Vec<String>> {
    effective_roles_at(sub, &iam_state_path())
}

/// May this caller control the speakers? Fast path on the JWT's primary role;
/// otherwise the full role list from the shared IAM store.
pub(crate) fn user_can_cast(sub: &str, jwt_role: &str) -> bool {
    if CAST_ROLES.contains(&jwt_role) {
        return true;
    }
    effective_roles(sub)
        .map(|roles| roles.iter().any(|r| CAST_ROLES.contains(&r.as_str())))
        .unwrap_or(false)
}

/// The 403 returned when an authenticated caller lacks the cast permission.
fn cast_forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "ok": false, "error": "forbidden: cast control requires the caster role" })),
    )
        .into_response()
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dl/cast/devices", get(handle_devices))
        .route("/dl/cast", post(handle_cast))
        .route("/dl/cast/command", post(handle_cast_command))
        .route("/dl/cast/status", post(handle_cast_status))
}

/// List the Google Cast devices on the LAN (read-only; works even when casting
/// is disabled, so setup can find the speaker's name to pin). Gated to cast
/// principals so non-casters see no speaker targets.
async fn handle_devices(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    if !user_can_cast(&u.sub, &u.role) {
        return cast_forbidden();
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

#[derive(Deserialize, Clone)]
struct RadioCast {
    url: String,
    name: String,
}

#[derive(Deserialize)]
struct CastBody {
    #[serde(default)]
    track_id: Option<u64>,
    device: Option<String>,
    /// Multi-speaker: cast to every listed device (`ip:port` pins) at once.
    /// When present (and non-empty) it takes precedence over `device`.
    #[serde(default)]
    devices: Option<Vec<String>>,
    /// A live stream (radio channel) instead of a library track.
    #[serde(default)]
    radio: Option<RadioCast>,
}

/// Per-device outcome of a multi-speaker cast/command.
#[derive(Serialize, Clone)]
struct DeviceResult {
    device: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    friendly: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Record a cast play in the caller's per-user recent list (user realm) so
/// the prev/next history covers speaker playback, not just in-app streaming.
fn record_cast_play(state: &AppState, u: &crate::web::WebUser, track_id: u64) {
    let lib = state.library.read().unwrap();
    if let Some(tr) = lib.get(track_id) {
        state.recent.record(
            &u.user_key(),
            crate::web::RecentItem {
                title: tr.title.clone(),
                artist: tr.artist.clone(),
                kind: "play".into(),
                track_id: Some(track_id),
                path: None,
                at: crate::web::fmt_time(std::time::SystemTime::now()),
            },
        );
    }
}

/// Cast a library track to a Google Home speaker (cast principals only).
async fn handle_cast(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Json<CastBody>,
) -> Response {
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    if !user_can_cast(&u.sub, &u.role) {
        return cast_forbidden();
    }
    if !state.cfg.cast.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "cast is disabled in config ([cast].enabled)" })),
        )
            .into_response();
    }
    if let Some(radio) = body.radio.clone() {
        if let Some(devices) = body.devices.clone().filter(|d| !d.is_empty()) {
            let mut futs = Vec::with_capacity(devices.len());
            for dev in &devices {
                let dev = dev.clone();
                let st = state.clone();
                let url = radio.url.clone();
                let name = radio.name.clone();
                futs.push(async move {
                    match cast_radio(&st, &url, &name, Some(dev.as_str())).await {
                        Ok(t) => DeviceResult {
                            device: dev,
                            ok: true,
                            friendly: Some(t.friendly),
                            addr: Some(t.addr.to_string()),
                            error: None,
                        },
                        Err(e) => DeviceResult {
                            device: dev,
                            ok: false,
                            friendly: None,
                            addr: None,
                            error: Some(e),
                        },
                    }
                });
            }
            let results = futures_util::future::join_all(futs).await;
            let ok = results.iter().all(|r| r.ok);
            return Json(json!({ "ok": ok, "results": results })).into_response();
        }
        return match cast_radio(&state, &radio.url, &radio.name, body.device.as_deref()).await {
            Ok(t) => Json(json!({
                "ok": true,
                "device": t.friendly,
                "model": t.model,
                "addr": t.addr.to_string(),
            }))
            .into_response(),
            Err(e) => Json(json!({ "ok": false, "error": e })).into_response(),
        };
    }
    let Some(track_id) = body.track_id else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "track_id or radio required" })),
        )
            .into_response();
    };
    // Multi-speaker: cast to every listed device in parallel, report
    // per-device results. The recent record happens once for the play.
    if let Some(devices) = body.devices.clone().filter(|d| !d.is_empty()) {
        let mut futs = Vec::with_capacity(devices.len());
        for dev in &devices {
            let dev = dev.clone();
            let st = state.clone();
            futs.push(async move {
                match cast_track(&st, track_id, Some(dev.as_str())).await {
                    Ok(t) => DeviceResult {
                        device: dev,
                        ok: true,
                        friendly: Some(t.friendly),
                        addr: Some(t.addr.to_string()),
                        error: None,
                    },
                    Err(e) => DeviceResult {
                        device: dev,
                        ok: false,
                        friendly: None,
                        addr: None,
                        error: Some(e),
                    },
                }
            });
        }
        let results = futures_util::future::join_all(futs).await;
        record_cast_play(&state, &u, track_id);
        let ok = results.iter().all(|r| r.ok);
        return Json(json!({ "ok": ok, "results": results })).into_response();
    }
    match cast_track(&state, track_id, body.device.as_deref()).await {
        Ok(t) => {
            record_cast_play(&state, &u, track_id);
            Json(json!({
                "ok": true,
                "device": t.friendly,
                "model": t.model,
                "addr": t.addr.to_string(),
            }))
            .into_response()
        }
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
        let t = lib
            .get(track_id)
            .ok_or_else(|| "track not found".to_string())?;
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
    let pin = device
        .map(str::to_string)
        .or_else(|| state.cfg.cast.device.clone());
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
pub(crate) async fn cast_radio(
    state: &AppState,
    url: &str,
    name: &str,
    device: Option<&str>,
) -> Result<aria_cast::CastTarget, String> {
    if !state.cfg.cast.enabled {
        return Err("cast is disabled in config".to_string());
    }
    let pin = device
        .map(str::to_string)
        .or_else(|| state.cfg.cast.device.clone());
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
    Ok(target)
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

#[derive(Deserialize)]
struct CastCommandBody {
    /// "pause" | "resume" (or "play") | "stop" | "volume".
    cmd: String,
    /// Target speaker (`ip:port` or mDNS name); defaults to the voice pin.
    #[serde(default)]
    device: Option<String>,
    /// Multi-speaker: send the command to every listed device at once.
    /// When present (and non-empty) it takes precedence over `device`.
    #[serde(default)]
    devices: Option<Vec<String>>,
    /// cmd="volume": target level 0.0–1.0 (defaults to 0.5 when omitted).
    #[serde(default)]
    level: Option<f64>,
    /// cmd="volume": mute flag (defaults to false).
    #[serde(default)]
    mute: Option<bool>,
}

/// Body for POST /dl/cast/status: which speaker to query the position of.
#[derive(Deserialize)]
struct CastStatusBody {
    /// Target speaker (`ip:port`); defaults to the first of `devices` or the pin.
    #[serde(default)]
    device: Option<String>,
    /// Multi-speaker cast targets (a group shares one position; the first is read).
    #[serde(default)]
    devices: Option<Vec<String>>,
}

/// Report the cast speaker's position (currentTime / expectedDuration /
/// playerState) so the web player shows the elapsed time while casting — the
/// browser audio is paused during a cast, so it cannot read the speaker itself.
async fn handle_cast_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Json<CastStatusBody>,
) -> Response {
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    if !user_can_cast(&u.sub, &u.role) {
        return cast_forbidden();
    }
    if !state.cfg.cast.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "cast is disabled in config ([cast].enabled)" })),
        )
            .into_response();
    }
    let device = body
        .device
        .clone()
        .or_else(|| body.devices.as_deref().and_then(|d| d.first().cloned()));
    match cast_status_on(&state, device.as_deref()).await {
        Ok(s) => Json(json!({ "ok": true, "status": s })).into_response(),
        Err(e) => Json(json!({ "ok": false, "error": e })).into_response(),
    }
}

/// Transport command (pause/resume/stop) to a specific speaker.
async fn handle_cast_command(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Json<CastCommandBody>,
) -> Response {
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    if !user_can_cast(&u.sub, &u.role) {
        return cast_forbidden();
    }
    if !state.cfg.cast.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "cast is disabled in config ([cast].enabled)" })),
        )
            .into_response();
    }
    // Multi-speaker: send the command to every listed device in parallel.
    if let Some(devices) = body.devices.clone().filter(|d| !d.is_empty()) {
        let level = body.level;
        let mute = body.mute.unwrap_or(false);
        let mut futs = Vec::with_capacity(devices.len());
        for dev in &devices {
            let dev = dev.clone();
            let st = state.clone();
            let cmd = body.cmd.clone();
            futs.push(async move {
                match cast_command_on(&st, &cmd, Some(dev.as_str()), level, mute).await {
                    Ok(friendly) => DeviceResult {
                        device: dev,
                        ok: true,
                        friendly: Some(friendly),
                        addr: None,
                        error: None,
                    },
                    Err(e) => DeviceResult {
                        device: dev,
                        ok: false,
                        friendly: None,
                        addr: None,
                        error: Some(e),
                    },
                }
            });
        }
        let results = futures_util::future::join_all(futs).await;
        let ok = results.iter().all(|r| r.ok);
        return Json(json!({ "ok": ok, "results": results })).into_response();
    }
    match cast_command_on(
        &state,
        &body.cmd,
        body.device.as_deref(),
        body.level,
        body.mute.unwrap_or(false),
    )
    .await
    {
        Ok(dev) => Json(json!({ "ok": true, "device": dev })).into_response(),
        Err(e) => Json(json!({ "ok": false, "error": e })).into_response(),
    }
}

/// Send a transport command to a specific speaker (explicit device, falling
/// back to the configured default pin).
pub(crate) async fn cast_command_on(
    state: &AppState,
    cmd: &str,
    device: Option<&str>,
    level: Option<f64>,
    mute: bool,
) -> Result<String, String> {
    let pin = device
        .map(str::to_string)
        .or_else(|| state.cfg.cast.device.clone());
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
        "volume" => session.set_volume(level.unwrap_or(0.5), mute).await,
        other => return Err(format!("unknown cast command: {other}")),
    };
    r.map_err(|e| e.to_string())?;
    Ok(target.friendly)
}

/// Query a speaker's media position (for the cast progress display).
pub(crate) async fn cast_status_on(
    state: &AppState,
    device: Option<&str>,
) -> Result<Value, String> {
    let pin = device
        .map(str::to_string)
        .or_else(|| state.cfg.cast.device.clone());
    let target = aria_cast::resolve(pin.as_deref(), DISCOVER_TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    let mut session = aria_cast::CastSession::connect(target.addr)
        .await
        .map_err(|e| e.to_string())?;
    let (current, duration, player_state) = session.status().await.map_err(|e| e.to_string())?;
    Ok(json!({
        "device": target.friendly,
        "current_time": current,
        "duration": duration,
        "player_state": player_state,
    }))
}

#[cfg(test)]
mod cast_perm_tests {
    use super::*;
    use serde_json::json;

    fn iam(users: Value, groups: Value) -> Value {
        json!({ "users": users, "groups": groups })
    }

    #[test]
    fn caster_direct_role_grants() {
        let v = iam(
            json!({"usr-anna": {"username": "anna", "roles": ["editor", "caster"], "groups": []}}),
            json!({}),
        );
        assert!(
            roles_from_iam("anna", &v)
                .iter()
                .any(|r| CAST_ROLES.contains(&r.as_str()))
        );
    }

    #[test]
    fn editor_only_denies() {
        let v = iam(
            json!({"usr-anna": {"username": "anna", "roles": ["editor"], "groups": []}}),
            json!({}),
        );
        assert!(
            !roles_from_iam("anna", &v)
                .iter()
                .any(|r| CAST_ROLES.contains(&r.as_str()))
        );
    }

    #[test]
    fn caster_via_group_grants() {
        let v = iam(
            json!({"usr-anna": {"username": "anna", "roles": ["editor"], "groups": ["g-cast"]}}),
            json!({"g-cast": {"roles": ["caster"]}}),
        );
        assert!(
            roles_from_iam("anna", &v)
                .iter()
                .any(|r| CAST_ROLES.contains(&r.as_str()))
        );
    }

    #[test]
    fn admin_role_grants() {
        let v = iam(
            json!({"usr-admin": {"username": "admin", "roles": ["admin"], "groups": []}}),
            json!({}),
        );
        assert!(
            roles_from_iam("admin", &v)
                .iter()
                .any(|r| CAST_ROLES.contains(&r.as_str()))
        );
    }

    #[test]
    fn unknown_user_has_no_roles() {
        let v = iam(
            json!({"usr-anna": {"username": "anna", "roles": ["editor"], "groups": []}}),
            json!({}),
        );
        assert!(roles_from_iam("bob", &v).is_empty());
    }

    #[test]
    fn user_can_cast_fast_path_on_jwt_role() {
        // Fast path short-circuits before touching the IAM store.
        assert!(user_can_cast("admin", "admin"));
        assert!(user_can_cast("admin", "super-admin"));
        assert!(user_can_cast("anna", "caster"));
    }

    #[test]
    fn effective_roles_reads_file_and_grants_secondary_caster() {
        let dir = std::env::temp_dir().join("aria-cast-perm-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("iam-state.json");
        let body = r#"{"users":{"usr-anna":{"username":"anna","roles":["editor","caster"],"groups":[]}},"groups":{}}"#;
        std::fs::write(&path, body).unwrap();
        let roles = effective_roles_at("anna", path.to_str().unwrap()).unwrap();
        assert!(roles.iter().any(|r| CAST_ROLES.contains(&r.as_str())));
        assert!(
            effective_roles_at("ghost", path.to_str().unwrap())
                .unwrap()
                .is_empty()
        );
    }
}
