//! Google Assistant (Dialogflow conversational action) webhook: POST /google.
//! Verifies the Google OAuth token, classifies the intent, and routes it to
//! the same brain actions as the Alexa skill (audio leaves via Cast).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use aria_google::GoogleIntent;

use crate::router;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/google", post(handle_google_webhook))
}

/// The Dialogflow fulfillment webhook.
async fn handle_google_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    // Google OAuth is mandatory (an open /google would let anyone drive the
    // library). The action's OAuth token arrives as a Bearer and must verify
    // against Google for our client id.
    let client_id = std::env::var("ARIA_GOOGLE_CLIENT_ID")
        .ok()
        .filter(|s| !s.is_empty());
    let Some(client_id) = client_id else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "google action not configured (set ARIA_GOOGLE_CLIENT_ID)" })),
        )
            .into_response();
    };
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(token) = token else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing bearer token" })),
        )
            .into_response();
    };
    if let Err(e) = verify_google_token(token, &client_id).await {
        tracing::warn!(%e, "rejected /google request");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }

    let bytes = axum::body::to_bytes(req.into_body(), 1_048_576)
        .await
        .unwrap_or_default();
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let greq = match serde_json::from_str::<aria_google::GoogleRequest>(&raw) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(%e, "unparseable /google request");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("bad request: {e}") })),
            )
                .into_response();
        }
    };
    // "Hey Google, stop" arrives as action=stop with an empty transcript.
    let intent = if greq.query_result.action == "stop" {
        GoogleIntent::Stop
    } else {
        GoogleIntent::from_request(&greq)
    };
    // Per-conversation device key so Google plays don't collide with the Echo.
    let device = if greq.session_id.is_empty() {
        "google".to_string()
    } else {
        format!("google:{}", greq.session_id)
    };
    let resp = router::handle_google(&state, intent, &device).await;
    Json(resp.to_value()).into_response()
}

/// Verify a Google-issued token via the tokeninfo endpoint: it must be issued
/// by Google and audiened to our OAuth client id.
async fn verify_google_token(token: &str, client_id: &str) -> Result<(), String> {
    let client = reqwest::Client::new();
    let r = client
        .get("https://oauth2.googleapis.com/tokeninfo")
        .query(&[("id_token", token)])
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .map_err(|e| format!("tokeninfo request failed: {e}"))?;
    if !r.status().is_success() {
        return Err("token not valid".into());
    }
    let v: Value = r
        .json()
        .await
        .map_err(|e| format!("bad tokeninfo body: {e}"))?;
    let aud = v.get("aud").and_then(|x| x.as_str()).unwrap_or("");
    let iss = v.get("iss").and_then(|x| x.as_str()).unwrap_or("");
    let iss_ok = matches!(
        iss,
        "accounts.google.com" | "accounts.google.com/oauth2" | "oauth2.googleapis.com"
    );
    if aud != client_id {
        return Err("token audience mismatch".into());
    }
    if !iss_ok {
        return Err("unexpected token issuer".into());
    }
    Ok(())
}
