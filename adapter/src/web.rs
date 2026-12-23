//! The download manager API: the browser UI for downloading YouTube audio
//! into the local library. (The SPA itself lives in the repo's `web/` dir
//! and is served by the BRAIN — tessera `hydration: vanilla` — same origin,
//! split at the ingress; this module keeps only the `/dl/*` surface.)
//!
//!   * `/dl/cookies`  — the user's YouTube session (Netscape cookies.txt,
//!     exported from their browser with a cookies extension)
//!   * `/dl/search` + `/dl/playlist` — yt-dlp flat lookups
//!   * `/dl/queue`    — a persistent download queue worked by a single
//!     background task: yt-dlp → MP3 192k → ID3 tags → the collection's
//!     folder layout. When the queue drains, the library is rescanned + the
//!     brain reindexed, so new tracks are playable immediately.
//!
//! Auth: when `server.web_token` (env ARIA_WEB_TOKEN) is set, every `/dl/*`
//! route (except login) requires the matching cookie.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::state::AppState;

const COOKIE_NAME: &str = "ariadltoken";
const YTDLP_TIMEOUT_SECS: u64 = 120;
const MAX_COOKIE_UPLOAD: usize = 1_048_576;

// ---------------------------------------------------------------------------
// auth — the brain's identity (same as the bible app)
//
// The login happens against the BRAIN's `POST /api/auth/login`
// (username/password → JWT, HS256 with MOAIC_JWT_SECRET — ADR 0012/0125
// identity, one credential across all surfaces). This sidecar then VERRIFIES
// that JWT locally (shared secret, no loopback call per request) and gates
// /dl/* on it. Tokens the brain accepts, we accept:
//   * the local HS256 JWT (username/password login)
//   * an OIDC IdP id_token (RS256, ADR 0150) when the IdP is configured
//     (MOAIC_OIDC_PUBLIC_KEY + ARIA_OIDC_ISSUER/ARIA_OIDC_CLIENT_ID)
//   * the legacy single ARIA_WEB_TOKEN (dev fallback only)
// ---------------------------------------------------------------------------

const JWT_SECRET_ENV: &str = "MOAIC_JWT_SECRET";
const OIDC_PEM_ENV: &str = "MOAIC_OIDC_PUBLIC_KEY";
const OIDC_ISSUER_ENV: &str = "ARIA_OIDC_ISSUER";
const OIDC_CLIENT_ID_ENV: &str = "ARIA_OIDC_CLIENT_ID";
/// The identity cookie: the brain reads the same name (mosaic_token), so one
/// login covers both surfaces (the bible app does the same).
const ID_COOKIE: &str = "mosaic_token";

#[derive(Serialize, Clone)]
pub struct WebUser {
    pub sub: String,
    pub role: String,
    pub name: Option<String>,
    pub provider: Option<String>,
    /// The tenant realm value (verified claim — ADR 0151), when the token
    /// carries one. The shared-scope key (the library belongs to it).
    pub tenant: Option<String>,
    /// The user realm value — the personal-scope key (playlists, recent).
    pub user_realm: Option<String>,
}

impl WebUser {
    /// The stable personal-scope key: the user realm, else the subject.
    pub fn user_key(&self) -> String {
        self.user_realm
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.sub.clone())
    }

    fn json(&self) -> Value {
        serde_json::json!({
            "user": self.sub,
            "role": self.role,
            "name": self.name,
            "provider": self.provider,
            "tenant": self.tenant,
            "user_realm": self.user_realm,
        })
    }
}

/// The verified realm claims (ADR 0151: the brain stamps them into the
/// JWT from the user's declared `realm:` — never from the request).
fn realm_claims(claims: &Value) -> (Option<String>, Option<String>) {
    let r = claims.get("realm");
    let pick = |dim: &str| {
        r.and_then(|x| x.get(dim))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|v| !v.is_empty())
    };
    (pick("tenant"), pick("user"))
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
        .next()
}

/// The presented credential: identity cookie (mosaic_token, or the legacy
/// ariadltoken), else the Authorization bearer.
fn presented_token(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, ID_COOKIE)
        .or_else(|| cookie_value(headers, COOKIE_NAME))
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
        })
}

/// Verify a presented credential. None = not authenticated.
fn verify_web_token(tok: &str, legacy_token: Option<&str>) -> Option<WebUser> {
    let t = tok.trim();
    // Legacy single token (dev fallback: only when no JWT secret is set).
    if legacy_token.is_some_and(|w| !w.is_empty() && t == w)
        && std::env::var(JWT_SECRET_ENV)
            .map(|s| s.is_empty())
            .unwrap_or(true)
    {
        return Some(WebUser {
            sub: "token".into(),
            role: "admin".into(),
            name: None,
            provider: Some("token".into()),
            tenant: None,
            user_realm: None,
        });
    }
    // Local brain JWT (HS256, shared secret).
    if let Some(secret) = std::env::var(JWT_SECRET_ENV).ok().filter(|s| !s.is_empty()) {
        use jsonwebtoken::{DecodingKey, Validation};
        let mut v = Validation::new(jsonwebtoken::Algorithm::HS256);
        v.set_issuer(&["mosaic"]);
        v.validate_exp = true;
        if let Ok(d) =
            jsonwebtoken::decode::<Value>(t, &DecodingKey::from_secret(secret.as_bytes()), &v)
        {
            let sub = d.claims.get("sub")?.as_str()?.to_string();
            let (tenant, user_realm) = realm_claims(&d.claims);
            return Some(WebUser {
                role: d
                    .claims
                    .get("role")
                    .and_then(|r| r.as_str())
                    .unwrap_or("user")
                    .to_string(),
                name: d
                    .claims
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(String::from),
                provider: d
                    .claims
                    .get("provider")
                    .and_then(|p| p.as_str())
                    .map(String::from),
                tenant,
                user_realm,
                sub,
            });
        }
    }
    // OIDC IdP id_token (RS256) — the SSO path (ADR 0150).
    if let (Ok(pem), Ok(issuer)) = (std::env::var(OIDC_PEM_ENV), std::env::var(OIDC_ISSUER_ENV)) {
        if !pem.is_empty() && !issuer.is_empty() {
            use jsonwebtoken::{Algorithm, DecodingKey, Validation};
            if let Ok(key) = DecodingKey::from_rsa_pem(pem.as_bytes()) {
                let mut v = Validation::new(Algorithm::RS256);
                v.set_issuer(&[issuer]);
                if let Ok(client_id) = std::env::var(OIDC_CLIENT_ID_ENV) {
                    if !client_id.is_empty() {
                        v.set_audience(&[client_id]);
                    }
                }
                if let Ok(d) = jsonwebtoken::decode::<Value>(t, &key, &v) {
                    let sub = d.claims.get("sub")?.as_str()?.to_string();
                    let (tenant, user_realm) = realm_claims(&d.claims);
                    return Some(WebUser {
                        role: d
                            .claims
                            .get("role")
                            .and_then(|r| r.as_str())
                            .unwrap_or("user")
                            .to_string(),
                        name: d
                            .claims
                            .get("name")
                            .and_then(|n| n.as_str())
                            .map(String::from),
                        provider: d
                            .claims
                            .get("provider")
                            .and_then(|p| p.as_str())
                            .map(String::from)
                            .or_else(|| Some("oidc".into())),
                        tenant,
                        user_realm,
                        sub,
                    });
                }
            }
        }
    }
    None
}

/// The authenticated caller, or None. (No-op open access only when no
/// credential machinery is configured at all: no JWT secret, no web token,
/// no OIDC — i.e. a bare dev run.)
pub fn authorized(cfg: &Config, headers: &HeaderMap) -> Option<WebUser> {
    let legacy = cfg.server.web_token.as_deref();
    let any_auth_configured = std::env::var(JWT_SECRET_ENV)
        .map(|s| !s.is_empty())
        .unwrap_or(false)
        || legacy.is_some_and(|s| !s.is_empty())
        || std::env::var(OIDC_PEM_ENV)
            .map(|s| !s.is_empty())
            .unwrap_or(false)
            && std::env::var(OIDC_ISSUER_ENV)
                .map(|s| !s.is_empty())
                .unwrap_or(false);
    if !any_auth_configured {
        return Some(WebUser {
            sub: "anonymous".into(),
            role: "admin".into(),
            name: None,
            provider: Some("dev-open".into()),
            tenant: None,
            user_realm: None,
        });
    }
    presented_token(headers).and_then(|t| verify_web_token(&t, legacy))
}

async fn handle_me(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match authorized(&state.cfg, &headers) {
        Some(u) => {
            let mut user = u.json();
            user["can_cast"] = serde_json::json!(crate::cast::user_can_cast(&u.sub, &u.role));
            Json(serde_json::json!({ "ok": true, "user": user })).into_response()
        }
        // 401, not 200: the SW data-lane caches only 2xx JSON and replays it
        // stale-while-revalidate (sw.js Lane B). A logged-out /dl/me returned
        // as 200 got cached and was served AFTER a login, so the app showed
        // the sign-in card even though the cookie was already valid. A 401 is
        // never cached, so a fresh (authed) /dl/me always hits the network.
        None => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "ok": false, "auth_required": true })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

/// Exchange a verified brain JWT for the identity cookie. The SPA obtains
/// the token from the BRAIN's /api/auth/login (username/password) — we only
/// re-verify it, so there is exactly one credential system (the app's).
async fn handle_login(State(state): State<Arc<AppState>>, Json(body): Json<LoginBody>) -> Response {
    match verify_web_token(body.token.trim(), state.cfg.server.web_token.as_deref()) {
        Some(u) => {
            let cookie = format!(
                "{ID_COOKIE}={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
                body.token.trim(),
                2 * 24 * 3600
            );
            tracing::info!(user = %u.sub, role = %u.role, "web login");
            (
                StatusCode::OK,
                [(header::SET_COOKIE, cookie)],
                Json(serde_json::json!({ "ok": true, "user": u.json() })),
            )
                .into_response()
        }
        None => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"ok": false, "error": "invalid or expired token"})),
        )
            .into_response(),
    }
}

async fn handle_logout() -> Response {
    let mut cookies = vec![format!(
        "{ID_COOKIE}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
    )];
    cookies.push(format!(
        "{COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
    ));
    (
        StatusCode::OK,
        [
            (header::SET_COOKIE, cookies[0].clone()),
            (header::SET_COOKIE, cookies[1].clone()),
        ],
        Json(serde_json::json!({"ok": true})),
    )
        .into_response()
}

pub fn denied() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"ok": false, "error": "not authorized"})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// YouTube cookies
// ---------------------------------------------------------------------------

fn cookies_path(cfg: &Config) -> PathBuf {
    cfg.data_dir().join("youtube-cookies.txt")
}

fn cookies_file(cfg: &Config) -> Option<PathBuf> {
    let p = cookies_path(cfg);
    p.exists().then_some(p)
}

#[derive(Serialize)]
struct CookiesStatus {
    present: bool,
    updated: Option<String>,
    youtube_lines: usize,
}

pub fn fmt_time(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // UTC "YYYY-MM-DD HH:MM" without pulling in a date crate.
    let (days, rem) = (secs / 86400, secs % 86400);
    let (h, m) = (rem / 3600, (rem % 3600) / 60);
    let (y, mo, d) = civil_from_days(days as i64);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02} UTC")
}

/// Howard Hinnant's days→civil-date algorithm (no chrono dependency).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }), m, d)
}

async fn handle_cookies_get(State(state): State<Arc<AppState>>) -> Json<CookiesStatus> {
    let p = cookies_path(&state.cfg);
    if !p.exists() {
        return Json(CookiesStatus {
            present: false,
            updated: None,
            youtube_lines: 0,
        });
    }
    let (updated, youtube_lines) = match std::fs::metadata(&p).and_then(|m| m.modified()) {
        Ok(t) => (
            Some(fmt_time(t)),
            std::fs::read_to_string(&p)
                .map(|s| {
                    s.lines()
                        .filter(|l| !l.trim_start().starts_with('#') && l.contains("youtube.com"))
                        .count()
                })
                .unwrap_or(0),
        ),
        Err(_) => (None, 0),
    };
    Json(CookiesStatus {
        present: true,
        updated,
        youtube_lines,
    })
}

async fn handle_cookies_post(
    State(state): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Response {
    if body.len() > MAX_COOKIE_UPLOAD {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"ok": false, "error": "file too large (max 1 MiB)"})),
        )
            .into_response();
    }
    let s = match std::str::from_utf8(&body) {
        Ok(s) => s,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "not UTF-8"})),
            )
                .into_response();
        }
    };
    if !s.lines().any(|l| l.contains("youtube.com")) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "ok": false,
                "error": "no youtube.com cookies in this file — export from a browser where you are logged in to YouTube"
            })),
        )
            .into_response();
    }
    let p = cookies_path(&state.cfg);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&p, s).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": "write failed"})),
        )
            .into_response();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Json(serde_json::json!({"ok": true, "path": p.to_string_lossy().into_owned()})).into_response()
}

async fn handle_cookies_delete(State(state): State<Arc<AppState>>) -> Response {
    let p = cookies_path(&state.cfg);
    let _ = std::fs::remove_file(&p);
    Json(serde_json::json!({"ok": true})).into_response()
}

// ---------------------------------------------------------------------------
// yt-dlp lookup (search + playlist)
// ---------------------------------------------------------------------------

fn ytdlp_bin() -> Result<PathBuf, String> {
    let candidates = std::env::var("ARIA_YTDLP")
        .map(|v| vec![PathBuf::from(v)])
        .unwrap_or_default();
    let fixed = [
        PathBuf::from("/opt/ytbin/yt-dlp"),
        PathBuf::from("/usr/local/bin/yt-dlp"),
    ];
    for c in candidates.iter().chain(fixed.iter()) {
        if c.exists() {
            return Ok(c.clone());
        }
    }
    // Fall back to PATH.
    std::process::Command::new("yt-dlp")
        .arg("--version")
        .output()
        .map(|_| PathBuf::from("yt-dlp"))
        .map_err(|_| {
            "yt-dlp not found (looked at /opt/ytbin, /usr/local/bin, PATH) — install it on the host or set ARIA_YTDLP".into()
        })
}

// The host /opt/ytbin mount is read-only, so the adapter keeps its own
// yt-dlp under {data_dir}/tools/yt-dlp and refreshes it at most once a day:
// YouTube breaks old extractors, and the newest release is the fix.
const YTDLP_LATEST_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp";
const YTDLP_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// True iff `p` exists, its mtime is younger than YTDLP_MAX_AGE, and it
/// actually runs (`--version` exits 0 within 10 s). Any error → false.
async fn ytdlp_fresh_on_disk(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(mtime) else {
        return false;
    };
    if age >= YTDLP_MAX_AGE {
        return false;
    }
    let Ok(out) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(p)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    else {
        return false;
    };
    let Ok(out) = out else {
        return false;
    };
    out.status.success()
}

/// Download the newest yt-dlp release to `dest` (atomically: .tmp → rename).
async fn fetch_latest_ytdlp(dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension("tmp");
    let curl = tokio::time::timeout(
        Duration::from_secs(120),
        tokio::process::Command::new("curl")
            .arg("-fsSL")
            .arg("-o")
            .arg(&tmp)
            .arg(YTDLP_LATEST_URL)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| "yt-dlp download timed out (120 s)".to_string())?
    .map_err(|e| format!("cannot run curl: {e}"))?;
    if !curl.status.success() {
        let err = String::from_utf8_lossy(&curl.stderr);
        let tail: String = err.lines().take(3).collect::<Vec<_>>().join(" | ");
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("curl failed: {tail}"));
    }
    // The download must run before it replaces the working binary.
    let check = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(&tmp)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "yt-dlp --version timed out (10 s)".to_string())?
    .map_err(|e| format!("cannot run downloaded yt-dlp: {e}"))?;
    if !check.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err("downloaded yt-dlp does not run".to_string());
    }
    let _ = std::fs::remove_file(dest);
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot move yt-dlp into place: {e}")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Resolve the yt-dlp binary: cached resolution (24 h TTL) → fresh on-disk
/// copy → fresh download → the host binary (`ytdlp_bin`) as last resort.
/// The result is cached in `state.ytdlp_resolution`. With `force = true` the
/// freshness checks are skipped and the newest release is re-fetched — used
/// after an extraction failure to pick up an upstream fix (a sub-24 h on-disk
/// copy may itself be the broken version).
async fn ytdlp_ensure(state: &AppState, force: bool) -> Result<PathBuf, String> {
    let cache = state.cfg.data_dir().join("tools").join("yt-dlp");
    if !force {
        {
            let cached = state.ytdlp_resolution.lock().await;
            if let Some((p, at)) = cached.as_ref() {
                if SystemTime::now()
                    .duration_since(*at)
                    .map(|age| age < YTDLP_MAX_AGE)
                    .unwrap_or(false)
                {
                    return Ok(p.clone());
                }
            }
        }
        if ytdlp_fresh_on_disk(&cache).await {
            *state.ytdlp_resolution.lock().await = Some((cache.clone(), SystemTime::now()));
            return Ok(cache);
        }
    }
    match fetch_latest_ytdlp(&cache).await {
        Ok(()) => {
            *state.ytdlp_resolution.lock().await = Some((cache.clone(), SystemTime::now()));
            Ok(cache)
        }
        Err(e) => {
            tracing::warn!(%e, "yt-dlp self-update failed, falling back to host binary");
            let bin = ytdlp_bin()?;
            *state.ytdlp_resolution.lock().await = Some((bin.clone(), SystemTime::now()));
            Ok(bin)
        }
    }
}

#[derive(Serialize, Clone)]
pub(crate) struct Hit {
    id: String,
    title: String,
    duration: Option<u32>,
    channel: Option<String>,
    url: String,
    /// View count (present for channel /videos + search flat entries; the
    /// "popular" sort orders by this).
    #[serde(skip_serializing_if = "Option::is_none")]
    view_count: Option<u64>,
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())
}

pub(crate) fn hits_from_entries(v: &Value) -> Vec<Hit> {
    let entries = match v.get("entries").and_then(|e| e.as_array()) {
        Some(e) => e,
        None => return vec![entry_to_hit(v)],
    };
    entries.iter().filter_map(entry_to_hit_opt).collect()
}

fn entry_to_hit(v: &Value) -> Hit {
    entry_to_hit_opt(v).unwrap_or_else(|| Hit {
        id: String::new(),
        title: "unknown".into(),
        duration: None,
        channel: None,
        url: String::new(),
        view_count: None,
    })
}

fn entry_to_hit_opt(v: &Value) -> Option<Hit> {
    let id = str_of(v, "id")?;
    if id.is_empty() {
        return None;
    }
    let url = str_of(v, "url")
        .filter(|u| u.starts_with("http"))
        .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={id}"));
    let duration = v.get("duration").and_then(|d| d.as_f64()).map(|d| d as u32);
    let channel = str_of(v, "channel").or_else(|| str_of(v, "uploader"));
    let view_count = v.get("view_count").and_then(|c| c.as_u64());
    Some(Hit {
        id,
        title: str_of(v, "title").unwrap_or_default(),
        duration,
        channel,
        url,
        view_count,
    })
}

pub(crate) async fn yt_flat_json(state: &AppState, target: &str) -> Result<Value, String> {
    let bin = ytdlp_ensure(state, false).await?;
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("--no-warnings")
        .arg("--js-runtimes")
        .arg("node")
        .arg("--flat-playlist")
        .arg("-J")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(f) = cookies_file(&state.cfg) {
        cmd.arg("--cookies").arg(f);
    }
    cmd.arg(target);
    let out = tokio::time::timeout(Duration::from_secs(YTDLP_TIMEOUT_SECS), cmd.output())
        .await
        .map_err(|_| "yt-dlp timed out (120 s)".to_string())?
        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err.lines().take(4).collect::<Vec<_>>().join(" | ");
        return Err(format!("yt-dlp failed: {tail}"));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("bad yt-dlp JSON: {e}"))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default = "default_n")]
    n: usize,
}

fn default_n() -> usize {
    10
}

async fn handle_search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> Response {
    if authorized(&state.cfg, &headers).is_none() {
        return denied();
    }
    let query = q.q.trim().to_string();
    if query.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "empty query"})),
        )
            .into_response();
    }
    let n = q.n.clamp(1, 200);
    let target = format!("ytsearch{n}:{query}");
    match yt_flat_json(&state, &target).await {
        Ok(v) => Json(serde_json::json!({
            "ok": true,
            "title": v.get("title").and_then(|t| t.as_str()).unwrap_or(&query),
            "hits": hits_from_entries(&v),
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

/// Sort order for a YouTube channel/playlist import. YouTube removed the
/// `?sort=p` URL param, so ordering is applied here after yt-dlp's flat fetch
/// (a channel's /videos tab is newest-first and each flat entry carries
/// `view_count`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum YtSort {
    Default,
    Latest,
    Popular,
    Oldest,
}

impl YtSort {
    pub(crate) fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "popular" | "best" | "top" => Self::Popular,
            "oldest" => Self::Oldest,
            "latest" | "newest" => Self::Latest,
            _ => Self::Default,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Latest => "latest",
            Self::Popular => "popular",
            Self::Oldest => "oldest",
        }
    }
}

/// Fetch a YouTube playlist/channel flat list, order it (Default/Latest as
/// returned, Oldest reversed, Popular by view_count desc), then keep only
/// videos with at least `min_views` views. Returns (title, channel,
/// total_before_filter, ordered+filtered hits).
pub(crate) async fn yt_playlist_sorted(
    state: &AppState,
    url: &str,
    sort: YtSort,
    min_views: Option<u64>,
) -> Result<(String, Option<String>, usize, Vec<Hit>), String> {
    let v = yt_flat_json(state, url).await?;
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or(url)
        .to_string();
    let channel = v
        .get("channel")
        .or_else(|| v.get("uploader"))
        .and_then(|c| c.as_str())
        .map(|s| s.to_string());
    let mut hits = hits_from_entries(&v);
    let total = hits.len();
    match sort {
        YtSort::Popular => {
            hits.sort_by_key(|a| std::cmp::Reverse(a.view_count.unwrap_or(0)));
        }
        YtSort::Oldest => hits.reverse(),
        YtSort::Default | YtSort::Latest => {}
    }
    if let Some(mv) = min_views {
        if mv > 0 {
            hits.retain(|h| h.view_count.unwrap_or(0) >= mv);
        }
    }
    Ok((title, channel, total, hits))
}

#[derive(Deserialize)]
struct PlaylistQuery {
    url: String,
    #[serde(default)]
    sort: String,
    #[serde(default)]
    min_views: Option<u64>,
}

async fn handle_playlist(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<PlaylistQuery>,
) -> Response {
    if authorized(&state.cfg, &headers).is_none() {
        return denied();
    }
    let url = q.url.trim();
    if !url.starts_with("http") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "URL must start with http(s)"})),
        )
            .into_response();
    }
    let sort = YtSort::parse(&q.sort);
    match yt_playlist_sorted(&state, url, sort, q.min_views).await {
        Ok((title, channel, total, hits)) => Json(serde_json::json!({
            "ok": true,
            "title": title,
            "channel": channel,
            "sort": sort.label(),
            "total": total,
            "min_views": q.min_views,
            "hits": hits,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// the download queue
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DlStatus {
    Queued,
    Downloading {
        progress: f32,
        detail: Option<String>,
    },
    Done {
        path: String,
    },
    Failed {
        error: String,
    },
    Cancelled,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct DlItem {
    pub id: String,
    pub url: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub collection: String,
    pub track: Option<u32>,
    pub status: DlStatus,
    pub added_at: String,
    /// The requesting user (the personal-scope owner); the download still
    /// lands in the SHARED tenant library. Default "admin" for the
    /// pre-multi-user queue files.
    #[serde(default = "default_owner")]
    pub owner: String,
}

fn default_owner() -> String {
    "admin".to_string()
}

pub struct DlQueue {
    items: Mutex<Vec<DlItem>>,
    cancels: Mutex<std::collections::HashSet<String>>,
    file: PathBuf,
    changed: tokio::sync::Notify,
}

fn queue_path(cfg: &Config) -> PathBuf {
    cfg.data_dir().join("dl-queue.json")
}

impl DlQueue {
    pub fn load(cfg: &Config) -> Arc<Self> {
        let file = queue_path(cfg);
        let mut items = std::fs::read_to_string(&file)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<DlItem>>(&raw).ok())
            .unwrap_or_default();
        // A restart interrupts any in-flight download: park it as failed so
        // the user can retry instead of a stuck "downloading" row.
        for it in &mut items {
            if let DlStatus::Downloading { .. } = it.status {
                it.status = DlStatus::Failed {
                    error: "interrupted by adapter restart — re-add or cancel".into(),
                };
            }
        }
        Arc::new(Self {
            items: Mutex::new(items),
            cancels: Mutex::new(Default::default()),
            file,
            changed: tokio::sync::Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<DlItem>> {
        self.items.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn save(&self) {
        let items = self.lock().clone();
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(raw) = serde_json::to_string_pretty(&items) {
            let _ = std::fs::write(&self.file, raw);
        }
    }

    pub fn snapshot(&self) -> Vec<DlItem> {
        self.lock().clone()
    }

    pub fn add(&self, mut new: Vec<DlItem>) {
        {
            let mut items = self.lock();
            items.append(&mut new);
        }
        self.save();
        self.changed.notify_waiters();
    }

    pub fn update(&self, id: &str, status: DlStatus) {
        let mut items = self.lock();
        if let Some(it) = items.iter_mut().find(|i| i.id == id) {
            it.status = status;
        }
        self.save_unlocked(&items);
    }

    fn save_unlocked(&self, items: &[DlItem]) {
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(raw) = serde_json::to_string_pretty(items) {
            let _ = std::fs::write(&self.file, raw);
        }
    }

    pub fn next_queued(&self) -> Option<DlItem> {
        let mut items = self.lock();
        let pos = items.iter().position(|i| i.status == DlStatus::Queued)?;
        items[pos].status = DlStatus::Downloading {
            progress: 0.0,
            detail: Some("starting".into()),
        };
        let it = items[pos].clone();
        self.save_unlocked(&items);
        Some(it)
    }

    pub fn request_cancel(&self, id: &str) -> bool {
        let mut items = self.lock();
        let it = match items.iter_mut().find(|i| i.id == id) {
            Some(i) => i,
            None => return false,
        };
        match &it.status {
            DlStatus::Queued => {
                it.status = DlStatus::Cancelled;
                self.save_unlocked(&items);
                true
            }
            DlStatus::Downloading { .. } => {
                drop(items);
                self.cancels.lock().unwrap().insert(id.to_string());
                true
            }
            _ => false,
        }
    }

    pub fn cancel_requested(&self, id: &str) -> bool {
        self.cancels.lock().unwrap().contains(id)
    }

    pub fn clear_cancel(&self, id: &str) {
        self.cancels.lock().unwrap().remove(id);
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut items = self.lock();
        let pos = match items.iter().position(|i| i.id == id) {
            Some(p) => p,
            None => return false,
        };
        if matches!(items[pos].status, DlStatus::Downloading { .. }) {
            return false;
        }
        items.remove(pos);
        self.save_unlocked(&items);
        true
    }

    /// Remove finished items — the caller's own, or (admin) all of them.
    pub fn clear_finished(&self, owner: &str, all: bool) -> usize {
        let mut items = self.lock();
        let before = items.len();
        items.retain(|i| {
            !(matches!(
                i.status,
                DlStatus::Done { .. } | DlStatus::Failed { .. } | DlStatus::Cancelled
            ) && (all || i.owner == owner))
        });
        let n = before - items.len();
        if n > 0 {
            self.save_unlocked(&items);
        }
        n
    }
}

#[derive(Deserialize)]
struct QueueAddBody {
    items: Vec<QueueAddItem>,
}

#[derive(Deserialize)]
struct QueueAddItem {
    /// Full URL (video or playlist item).
    #[serde(default)]
    url: String,
    /// …or a bare video id.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    album: Option<String>,
    /// Collection name — must match a configured collection.
    collection: String,
    #[serde(default)]
    track: Option<u32>,
}

async fn handle_queue_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if authorized(&state.cfg, &headers).is_none() {
        return denied();
    }
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    let collections: Vec<String> = state
        .cfg
        .collections
        .items
        .iter()
        .map(|i| i.name.clone())
        .collect();
    // Personal scope: a user sees their own queue; admin sees everything
    // (the shared tenant library is still the download TARGET for all).
    let items = if u.role == "admin" {
        state.dl_queue.snapshot()
    } else {
        state
            .dl_queue
            .snapshot()
            .into_iter()
            .filter(|i| i.owner == u.user_key())
            .collect()
    };
    Json(serde_json::json!({
        "ok": true,
        "items": items,
        "collections": collections,
    }))
    .into_response()
}

async fn handle_queue_add(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<QueueAddBody>,
) -> Response {
    let u = match authorized(&state.cfg, &headers) {
        Some(u) => u,
        None => return denied(),
    };
    let known: Vec<String> = state
        .cfg
        .collections
        .items
        .iter()
        .map(|i| i.name.clone())
        .collect();
    let mut out: Vec<DlItem> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (i, item) in body.items.iter().enumerate() {
        let col = match known
            .iter()
            .find(|n| n.eq_ignore_ascii_case(&item.collection))
        {
            Some(c) => c.clone(),
            None => {
                errors.push(format!(
                    "item {}: unknown collection '{}' (available: {})",
                    i + 1,
                    item.collection,
                    known.join(", ")
                ));
                continue;
            }
        };
        let url = if item.url.starts_with("http") {
            item.url.clone()
        } else if let Some(id) = item.id.as_deref().filter(|s| !s.is_empty()) {
            format!("https://www.youtube.com/watch?v={id}")
        } else if item.url.chars().count() <= 11
            && item.url.chars().all(|c| c.is_ascii_alphanumeric())
        {
            format!("https://www.youtube.com/watch?v={}", item.url)
        } else {
            errors.push(format!("item {}: no usable url or id", i + 1));
            continue;
        };
        out.push(DlItem {
            id: format!(
                "{}-{}",
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
                i
            ),
            url,
            title: item.title.clone().unwrap_or_else(|| "unknown title".into()),
            artist: item.artist.clone().unwrap_or_default(),
            album: item.album.clone().unwrap_or_default(),
            collection: col,
            track: item.track,
            status: DlStatus::Queued,
            added_at: fmt_time(SystemTime::now()),
            owner: u.user_key(),
        });
    }
    if out.is_empty() && !errors.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"ok": false, "errors": errors})),
        )
            .into_response();
    }
    state.dl_queue.add(out);
    Json(serde_json::json!({"ok": true, "added": body.items.len().saturating_sub(errors.len()), "errors": errors}))
        .into_response()
}

fn queue_item_op(state: &Arc<AppState>, headers: &HeaderMap, id: &str, op: &str) -> Response {
    let Some(u) = authorized(&state.cfg, headers) else {
        return denied();
    };
    // Owner scope: the item is yours or you are the admin.
    let allowed = state
        .dl_queue
        .snapshot()
        .iter()
        .find(|i| i.id == id)
        .is_some_and(|i| i.owner == u.user_key() || u.role == "admin");
    if !allowed {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false, "error": "not your queue item"})),
        )
            .into_response();
    }
    let ok = match op {
        "cancel" => state.dl_queue.request_cancel(id),
        "remove" => state.dl_queue.remove(id),
        _ => false,
    };
    if ok {
        Json(serde_json::json!({"ok": true})).into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "not found or currently downloading"})),
        )
            .into_response()
    }
}

async fn handle_queue_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    queue_item_op(&state, &headers, &id, "cancel")
}

async fn handle_queue_remove(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    queue_item_op(&state, &headers, &id, "remove")
}

async fn handle_queue_clear_done(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    let n = state
        .dl_queue
        .clear_finished(&u.user_key(), u.role == "admin");
    Json(serde_json::json!({"ok": true, "removed": n})).into_response()
}

// ---------------------------------------------------------------------------
// recent (the per-user personal scope: last played / downloaded)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
pub struct RecentItem {
    pub title: String,
    #[serde(default)]
    pub artist: String,
    /// "play" (a library stream) | "download" (a finished yt-dlp item).
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub track_id: Option<u64>,
    #[serde(default)]
    pub path: Option<String>,
    pub at: String,
}

/// Per-user recent list (the `user` realm scope — the counterweight to the
/// tenant-scoped shared library). Cap 20 per user; a repeated entry moves
/// it to the front.
pub struct RecentStore {
    map: Mutex<std::collections::BTreeMap<String, Vec<RecentItem>>>,
    file: PathBuf,
}

const RECENT_CAP: usize = 20;

impl RecentStore {
    pub fn load(cfg: &Config) -> Arc<Self> {
        let file = cfg.data_dir().join("recent.json");
        let map: std::collections::BTreeMap<String, Vec<RecentItem>> =
            std::fs::read_to_string(&file)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
        Arc::new(Self {
            map: Mutex::new(map),
            file,
        })
    }

    fn lock(&self) -> MutexGuard<'_, std::collections::BTreeMap<String, Vec<RecentItem>>> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn record(&self, user_key: &str, item: RecentItem) {
        let mut m = self.lock();
        let v = m.entry(user_key.to_string()).or_default();
        // A repeat (same kind + title) moves to the front instead of duping.
        v.retain(|e| !(e.kind == item.kind && e.title == item.title));
        v.insert(0, item);
        v.truncate(RECENT_CAP);
        if let Ok(raw) = serde_json::to_string_pretty(&*m) {
            let _ = std::fs::write(&self.file, raw);
        }
    }

    pub fn get(&self, user_key: &str) -> Vec<RecentItem> {
        self.lock().get(user_key).cloned().unwrap_or_default()
    }
}

/// GET /dl/recent — the caller's own recent list (user scope).
async fn handle_recent(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(u) = authorized(&state.cfg, &headers) else {
        return denied();
    };
    Json(serde_json::json!({"ok": true, "items": state.recent.get(&u.user_key())})).into_response()
}

// ---------------------------------------------------------------------------
// the worker: one download at a time, progress on stderr
// ---------------------------------------------------------------------------

fn slug_dir(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c => c,
        })
        .collect();
    let t = cleaned.trim();
    if t.is_empty() {
        "Verschiedenes".to_string()
    } else {
        t.to_string()
    }
}

fn clean_title(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => '-',
            c => c,
        })
        .collect();
    t.trim().trim_end_matches('.').to_string()
}

/// Parse `[download]  43.1% of ~ 5.2MiB at …` from a yt-dlp stderr line.
fn progress_from_line(line: &str) -> Option<(f32, String)> {
    let idx = line.find("[download]")?;
    let rest = &line[idx + "[download]".len()..];
    let pct_end = rest.find('%')?;
    let pct: f32 = rest[..pct_end].trim().parse().ok()?;
    let detail: String = rest[pct_end + 1..].trim_start().chars().take(60).collect();
    Some((pct.clamp(0.0, 100.0), detail))
}

/// Markers that mean the yt-dlp release is too old for this URL (YouTube
/// breaks old extractors) rather than the URL itself being bad — the fix is
/// a newer yt-dlp, so `run_one` re-fetches and retries once.
fn has_extract_failure_marker(s: &str) -> bool {
    const MARKERS: [&str; 8] = [
        "Unsupported URL",
        "Unable to extract",
        "is not a valid URL",
        "Sign in to confirm",
        "You can't sign in",
        "bot detection",
        "HTTP Error 403",
        "403 Forbidden",
    ];
    MARKERS.iter().any(|m| s.contains(m))
}

async fn run_one(state: &AppState, item: &DlItem) {
    let q = &state.dl_queue;
    let mark = |status: DlStatus| q.update(&item.id, status);

    let bin = match ytdlp_ensure(state, false).await {
        Ok(b) => {
            tracing::debug!(bin = %b.display(), "yt-dlp resolved");
            b
        }
        Err(e) => {
            tracing::warn!(%e, "yt-dlp lookup failed");
            return mark(DlStatus::Failed { error: e });
        }
    };
    match download_once(state, item, &bin).await {
        Ok(()) => {}
        Err(tail) => {
            if has_extract_failure_marker(&tail) {
                // Force a re-fetch of the newest release, then retry once.
                *state.ytdlp_resolution.lock().await = None;
                match ytdlp_ensure(state, true).await {
                    Ok(newbin) => {
                        tracing::info!(bin = %newbin.display(), "retrying download with refreshed yt-dlp");
                        if let Err(tail2) = download_once(state, item, &newbin).await {
                            q.update(
                                &item.id,
                                DlStatus::Failed {
                                    error: format!("{tail} | retry: {tail2}"),
                                },
                            );
                        }
                    }
                    Err(e) => q.update(
                        &item.id,
                        DlStatus::Failed {
                            error: format!("{tail} | refresh failed: {e}"),
                        },
                    ),
                }
            } else {
                q.update(&item.id, DlStatus::Failed { error: tail });
            }
        }
    }
}

/// Run one download to completion (yt-dlp → mp3 → tags → finalize).
/// Identical to the old inline body of `run_one` except that a failed
/// yt-dlp exit returns `Err(stderr tail)` instead of marking Failed, so
/// `run_one` can decide whether to retry with a refreshed yt-dlp.
async fn download_once(state: &AppState, item: &DlItem, bin: &Path) -> Result<(), String> {
    let q = &state.dl_queue;
    let mark = |status: DlStatus| q.update(&item.id, status);

    let col_path = match state.cfg.collection_path(&item.collection) {
        Some(p) => p,
        None => {
            mark(DlStatus::Failed {
                error: format!("collection '{}' not in the adapter config", item.collection),
            });
            return Ok(());
        }
    };
    let artist_dir = slug_dir(&item.artist);
    let album_dir = slug_dir(&item.album);
    let out_dir = col_path.join(&artist_dir).join(&album_dir);
    if std::fs::create_dir_all(&out_dir).is_err() {
        mark(DlStatus::Failed {
            error: format!("cannot create {}", out_dir.to_string_lossy()),
        });
        return Ok(());
    }
    let track_prefix = item.track.map(|t| format!("{t:02} - ")).unwrap_or_default();
    let out_tpl = out_dir.join(format!("__dl_{track_prefix}%(title)s.%(ext)s"));

    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("--no-warnings")
        .arg("--js-runtimes")
        .arg("node")
        .arg("-f")
        .arg("bestaudio/best")
        .arg("-x")
        .arg("--audio-format")
        .arg("mp3")
        .arg("--audio-quality")
        .arg("192K")
        .arg("--embed-metadata")
        // The video's thumbnail becomes the track's cover (APIC) — most
        // downloaded content has no better art source (the panflöte
        // library is largely absent from MusicBrainz/iTunes). A failed
        // thumbnail fetch warns, it does not fail the download.
        .arg("--embed-thumbnail")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    if let Some(f) = cookies_file(&state.cfg) {
        cmd.arg("--cookies").arg(f);
    }
    // No --parse-metadata here: its syntax is NAME:<regex-with-named-group>
    // and forcing literal values through it is fiddly (and a wrong value
    // aborts the whole download). `finalize` re-tags the finished MP3 with
    // ffmpeg anyway — the authoritative tags come from the queue entry.
    cmd.arg("-o").arg(out_tpl.to_string_lossy().as_ref());
    cmd.arg("--").arg(&item.url);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            mark(DlStatus::Failed {
                error: format!("spawn: {e}"),
            });
            return Ok(());
        }
    };
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    let stderr = child.stderr.take().expect("piped");
    let mut reader = BufReader::new(stderr);
    let mut last_err: Vec<String> = Vec::new();
    // Bounded raw-stderr tail: the failure detail `run_one` scans for
    // extraction markers (the last 8 KiB covers the final ERROR block).
    let mut err_tail: Vec<u8> = Vec::new();
    let mut line_buf = String::new();
    loop {
        line_buf.clear();
        if reader
            .read_line(&mut line_buf)
            .await
            .map(|n| n == 0)
            .unwrap_or(true)
        {
            break;
        }
        let l = line_buf.trim_end();
        err_tail.extend_from_slice(line_buf.as_bytes());
        if err_tail.len() > 8192 {
            err_tail.drain(0..err_tail.len() - 8192);
        }
        if let Some((pct, detail)) = progress_from_line(l) {
            mark(DlStatus::Downloading {
                progress: pct,
                detail: Some(detail),
            });
        } else if l.contains("[ExtractAudio]") {
            mark(DlStatus::Downloading {
                progress: 100.0,
                detail: Some("extracting audio".into()),
            });
        } else if !l.trim().is_empty() && l.contains("ERROR") {
            last_err.push(l.trim().to_string());
            if last_err.len() > 5 {
                last_err.remove(0);
            }
        }
        if q.cancel_requested(&item.id) {
            let _ = child.start_kill();
            let _ = child.wait().await;
            cleanup_partials(&out_dir);
            q.clear_cancel(item.id.as_str());
            mark(DlStatus::Cancelled);
            return Ok(());
        }
    }
    let status = child.wait().await;
    match status {
        Ok(s) if s.success() => {
            q.clear_cancel(item.id.as_str());
            finalize(&out_dir, &track_prefix, item).await;
            let path = out_dir
                .join(format!("{track_prefix}{}.mp3", clean_title(&item.title)))
                .to_string_lossy()
                .into_owned();
            state.recent.record(
                &item.owner,
                RecentItem {
                    title: item.title.clone(),
                    artist: item.artist.clone(),
                    kind: "download".into(),
                    track_id: None,
                    path: Some(path.clone()),
                    at: fmt_time(SystemTime::now()),
                },
            );
            mark(DlStatus::Done { path });
            Ok(())
        }
        Ok(s) => {
            q.clear_cancel(item.id.as_str());
            cleanup_partials(&out_dir);
            let tail = String::from_utf8_lossy(&err_tail).into_owned();
            Err(if tail.trim().is_empty() {
                if last_err.is_empty() {
                    format!("exit {s}")
                } else {
                    last_err.join(" | ")
                }
            } else {
                tail
            })
        }
        Err(e) => {
            q.clear_cancel(item.id.as_str());
            mark(DlStatus::Failed {
                error: format!("wait: {e}"),
            });
            Ok(())
        }
    }
}

fn cleanup_partials(out_dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(out_dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("__dl_") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Rename the yt-dlp drop file to its final name and force the ID3 tags
/// (yt-dlp's extracted metadata is often empty/wrong for choral content).
async fn finalize(out_dir: &Path, track_prefix: &str, item: &DlItem) {
    let mut dropped: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(out_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("__dl_") && name.ends_with(".mp3") {
                dropped.push(e.path());
            }
        }
    }
    let Some(src) = dropped.into_iter().max_by_key(|p| {
        p.metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }) else {
        return;
    };
    let final_name = format!("{track_prefix}{}.mp3", clean_title(&item.title));
    let dst = out_dir.join(&final_name);
    if std::fs::rename(&src, &dst).is_err() {
        return;
    }
    // Force tags (fast: stream copy).
    let mut ff = tokio::process::Command::new("ffmpeg");
    ff.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(&dst)
        .arg("-map_metadata")
        .arg("-1");
    if !item.artist.is_empty() {
        ff.arg("-metadata").arg(format!("artist={}", item.artist));
    }
    if !item.album.is_empty() {
        ff.arg("-metadata").arg(format!("album={}", item.album));
    }
    ff.arg("-metadata").arg(format!("title={}", item.title));
    if let Some(t) = item.track {
        ff.arg("-metadata").arg(format!("track={t}"));
    }
    ff.arg("-c").arg("copy");
    // The tmp name must END in .mp3 — ffmpeg infers the output format from
    // the extension (".tagged" → "unable to find a suitable output format").
    let tmp = out_dir.join(format!(".tag-{final_name}"));
    ff.arg(&tmp);
    let ok = ff.status().await.map(|s| s.success()).unwrap_or(false);
    if ok {
        let _ = std::fs::rename(&tmp, &dst);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The background worker: drains the queue one item at a time, then — when
/// new files landed — rescans the library and reindexes the brain.
pub fn spawn_worker(state: Arc<AppState>) {
    tokio::spawn(async move {
        let q = state.dl_queue.clone();
        loop {
            q.changed.notified().await;
            let mut done_in_round = 0usize;
            loop {
                let item = q.next_queued();
                let Some(item) = item else { break };
                tracing::debug!(id = %item.id, title = %item.title, "downloading");
                run_one(&state, &item).await;
                let done = q
                    .snapshot()
                    .into_iter()
                    .find(|i| i.id == item.id)
                    .is_some_and(|i| matches!(i.status, DlStatus::Done { .. }));
                if done {
                    done_in_round += 1;
                }
            }
            if done_in_round > 0 {
                tracing::info!(done_in_round, "download queue drained — rescan + reindex");
                let n = rescan_cycle(&state).await;
                if let Some(n) = n {
                    tracing::info!(items = n, "library rescanned after downloads");
                }
            }
        }
    });
}

/// One full rescan → publish → reindex cycle. Returns the item count.
pub async fn rescan_cycle(state: &AppState) -> Option<usize> {
    let scanned = {
        let cfg = state.cfg.clone();
        tokio::task::spawn_blocking(move || crate::scan::scan_library(&cfg))
            .await
            .ok()
            .and_then(|r| r.ok())?
    };
    let (lib, records) = scanned;
    let n = lib.len();
    let cfg = &state.cfg;
    match crate::scan::publish_if_nonempty(cfg, &lib, &records) {
        Ok(Some(true)) => {
            if !cfg.brain.mock {
                match crate::scan::reindex(cfg).await {
                    Ok(()) => {
                        tracing::info!(records = records.len(), "post-download reindex requested")
                    }
                    Err(e) => tracing::warn!(%e, "post-download reindex failed"),
                }
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(%e, "post-download publish failed"),
    }
    *state.library.write().unwrap() = lib;
    Some(n)
}

// ---------------------------------------------------------------------------
// router
// ---------------------------------------------------------------------------

/// The adapter keeps the /dl API + auth exchange only; the SPA itself is
/// served by the BRAIN (tessera `hydration: vanilla`, the repo's web/ dir)
/// — same origin, split at the ingress.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dl/me", get(handle_me))
        .route("/dl/login", post(handle_login))
        .route("/dl/logout", post(handle_logout))
        .route(
            "/dl/cookies",
            get(handle_cookies_get)
                .post(handle_cookies_post)
                .delete(handle_cookies_delete),
        )
        .route("/dl/search", get(handle_search))
        .route("/dl/playlist", get(handle_playlist))
        .route("/dl/queue", get(handle_queue_get).post(handle_queue_add))
        .route("/dl/queue/clear-done", post(handle_queue_clear_done))
        .route("/dl/queue/{id}/cancel", post(handle_queue_cancel))
        .route("/dl/queue/{id}", delete(handle_queue_remove))
        .route("/dl/recent", get(handle_recent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_failure_markers() {
        assert!(has_extract_failure_marker(
            "ERROR: Unsupported URL: http://x"
        ));
        assert!(has_extract_failure_marker("Unable to extract API context"));
        assert!(has_extract_failure_marker("http://x is not a valid URL"));
        assert!(has_extract_failure_marker("Sign in to confirm your age"));
        assert!(has_extract_failure_marker(
            "You can't sign in on this device"
        ));
        assert!(has_extract_failure_marker("possible bot detection"));
        assert!(has_extract_failure_marker("HTTP Error 403: Forbidden"));
        assert!(has_extract_failure_marker("403 Forbidden"));
        // Real yt-dlp errors that are NOT "the release is too old" — these must
        // not trigger a re-fetch + retry.
        assert!(!has_extract_failure_marker(
            "Destination path already exists"
        ));
        assert!(!has_extract_failure_marker(
            "ERROR: unable to download data"
        ));
        assert!(!has_extract_failure_marker(""));
    }
}
